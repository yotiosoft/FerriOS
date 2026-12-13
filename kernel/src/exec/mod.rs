//! ELF execution from the root filesystem.
//!
//! The executable inode stays locked while it is read; its `read_at` calls take
//! only short-lived buffer-cache guards. No process or thread table lock is held
//! during file I/O or image construction; those locks are acquired only for
//! commit.

use alloc::vec::Vec;
use core::{cmp, fmt, mem::size_of, ptr};

use x86_64::{
    PhysAddr, VirtAddr,
    registers::control,
    structures::paging::{
        FrameAllocator, FrameDeallocator, OffsetPageTable, Page, PageTable, PageTableFlags,
        PhysFrame, Size4KiB,
    },
};

use crate::fs::{
    FsError, bcache,
    block::{BLOCK_SIZE, BlockDevice},
    inode::{InodeCache, LockedInode, NINODE},
    layout::T_FILE,
    namei, read_superblock,
};
use crate::thread::uprocess::{USER_CODE_START, USER_STACK_TOP};
use crate::{cpu, memory, thread};

const ELF_HEADER_SIZE: usize = 64;
const PROGRAM_HEADER_SIZE: usize = 56;
const ELF_CLASS_64: u8 = 2;
const ELF_DATA_LE: u8 = 1;
const ELF_TYPE_EXEC: u16 = 2;
const ELF_MACHINE_X86_64: u16 = 0x3e;
const ELF_PROG_LOAD: u32 = 1;
const ELF_FLAG_EXECUTE: u32 = 1;
const ELF_FLAG_WRITE: u32 = 2;
const MAX_ARGUMENTS: usize = 32;
const MAX_ARGUMENT_LEN: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecError {
    NotFound,
    NotRegularFile,
    Filesystem(FsError),
    InvalidElfMagic,
    UnsupportedElfClass,
    UnsupportedEndian,
    UnsupportedMachine,
    UnsupportedElfType,
    InvalidProgramHeader,
    InvalidSegment,
    SegmentOutOfRange,
    SegmentOverlap,
    EntryPointOutOfRange,
    UnexpectedEof,
    TooManyArguments,
    ArgumentTooLong,
    ArgumentsTooLarge,
    StackOverflow,
    OutOfMemory,
    AddressSpace,
    ArithmeticOverflow,
    ProcessState,
}

impl ExecError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "exec: program not found",
            Self::NotRegularFile => "exec: path is not a regular file",
            Self::Filesystem(_) => "exec: filesystem error",
            Self::InvalidElfMagic => "exec: bad ELF magic",
            Self::UnsupportedElfClass => "exec: unsupported ELF class",
            Self::UnsupportedEndian => "exec: unsupported ELF endianness",
            Self::UnsupportedMachine => "exec: unsupported ELF machine",
            Self::UnsupportedElfType => "exec: unsupported ELF type",
            Self::InvalidProgramHeader => "exec: invalid program header table",
            Self::InvalidSegment => "exec: invalid LOAD segment",
            Self::SegmentOutOfRange => "exec: LOAD segment is out of range",
            Self::SegmentOverlap => "exec: overlapping LOAD segments",
            Self::EntryPointOutOfRange => "exec: entry point is not executable",
            Self::UnexpectedEof => "exec: unexpected end of file",
            Self::TooManyArguments => "exec: too many arguments",
            Self::ArgumentTooLong => "exec: argument is too long",
            Self::ArgumentsTooLarge => "exec: arguments are too large",
            Self::StackOverflow => "exec: user stack overflow",
            Self::OutOfMemory => "exec: out of memory",
            Self::AddressSpace => "exec: address-space operation failed",
            Self::ArithmeticOverflow => "exec: arithmetic overflow",
            Self::ProcessState => "exec: invalid process state",
        }
    }
}

impl fmt::Display for ExecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl From<FsError> for ExecError {
    fn from(error: FsError) -> Self {
        match error {
            FsError::NotFound => Self::NotFound,
            other => Self::Filesystem(other),
        }
    }
}

pub trait ExecutableSource {
    fn len(&self) -> u64;
    fn read_exact_at(&self, offset: u64, destination: &mut [u8]) -> Result<(), ExecError>;
}

pub struct SliceExecutable<'a>(pub &'a [u8]);

impl ExecutableSource for SliceExecutable<'_> {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_exact_at(&self, offset: u64, destination: &mut [u8]) -> Result<(), ExecError> {
        let start = usize::try_from(offset).map_err(|_| ExecError::ArithmeticOverflow)?;
        let end = start
            .checked_add(destination.len())
            .ok_or(ExecError::ArithmeticOverflow)?;
        let source = self.0.get(start..end).ok_or(ExecError::UnexpectedEof)?;
        destination.copy_from_slice(source);
        Ok(())
    }
}

impl<D: BlockDevice, const B: usize, const I: usize> ExecutableSource
    for LockedInode<'_, '_, '_, D, B, I>
{
    fn len(&self) -> u64 {
        u64::from(self.size)
    }

    fn read_exact_at(&self, offset: u64, destination: &mut [u8]) -> Result<(), ExecError> {
        let length = u64::try_from(destination.len()).map_err(|_| ExecError::ArithmeticOverflow)?;
        let end = offset
            .checked_add(length)
            .ok_or(ExecError::ArithmeticOverflow)?;
        if end > self.len() {
            return Err(ExecError::UnexpectedEof);
        }
        let offset = u32::try_from(offset).map_err(|_| ExecError::SegmentOutOfRange)?;
        let read = self.read_at(destination, offset).map_err(ExecError::from)?;
        if read != destination.len() {
            return Err(ExecError::UnexpectedEof);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct ElfHeader {
    entry: u64,
    phoff: u64,
    phnum: u16,
}

#[derive(Clone, Copy)]
struct LoadSegment {
    flags: u32,
    offset: u64,
    vaddr: u64,
    filesz: u64,
    memsz: u64,
}

pub struct ExecImage {
    pub page_table: PhysFrame,
    pub entry: u64,
    pub user_sp: u64,
    pub argc: usize,
    pub argv_user_ptr: u64,
    pub heap_size: usize,
}

/// Resolve `path` through `namei` and construct a complete, uncommitted image.
pub fn load_exec_image(path: &[u8], argv: &[Vec<u8>]) -> Result<ExecImage, ExecError> {
    let buffers = bcache::root_cache().map_err(|error| ExecError::Filesystem(error.into()))?;
    let superblock = read_superblock(buffers)?;
    let inodes = InodeCache::<_, { bcache::NBUF }, NINODE>::new(buffers, superblock);
    let inode_ref = namei(&inodes, path)?;
    let inode = inode_ref.lock()?;
    if inode.type_ != T_FILE {
        return Err(ExecError::NotRegularFile);
    }
    prepare_exec_image(&inode, argv)
}

/// Build first and commit second, leaving the current process untouched on any
/// path/ELF/I/O/allocation failure.
pub fn exec(path: &str, argv: &[Vec<u8>]) -> Result<(), ExecError> {
    let image = load_exec_image(path.as_bytes(), argv)?;
    commit_exec(image)
}

pub fn prepare_exec_image<S: ExecutableSource>(
    source: &S,
    argv: &[Vec<u8>],
) -> Result<ExecImage, ExecError> {
    validate_arguments(argv)?;
    let (elf, segments) = parse_elf(source)?;

    let mut allocator_guard = memory::FRAME_ALLOCATOR.lock();
    let frame_allocator = allocator_guard.as_mut().ok_or(ExecError::OutOfMemory)?;
    let (mut mapper, page_table) =
        memory::umem::new_uvm(frame_allocator).map_err(|_| ExecError::OutOfMemory)?;

    let result = (|| {
        let physical_memory_offset = memory::PHYSICAL_MEMORY_OFFSET
            .lock()
            .ok_or(ExecError::AddressSpace)?;
        let pml4 = unsafe {
            &mut *(memory::va::phys_to_virt(page_table.start_address(), physical_memory_offset)
                .as_mut_ptr::<PageTable>())
        };
        let heap_size = load_elf_segments(source, &segments, pml4, &mut mapper, frame_allocator)?;

        let stack_bytes = (memory::STACK_PAGES as u64)
            .checked_mul(memory::PAGE_SIZE as u64)
            .ok_or(ExecError::ArithmeticOverflow)?;
        let stack_start = USER_STACK_TOP
            .checked_sub(stack_bytes)
            .ok_or(ExecError::StackOverflow)?;
        let guard_start = stack_start
            .checked_sub(memory::PAGE_SIZE as u64)
            .ok_or(ExecError::StackOverflow)?;

        memory::va::map_page(
            &mut mapper,
            frame_allocator,
            Page::containing_address(VirtAddr::new(guard_start)),
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE,
        )
        .map_err(|_| ExecError::OutOfMemory)?;
        memory::va::map_pages(
            &mut mapper,
            frame_allocator,
            Page::containing_address(VirtAddr::new(stack_start)),
            memory::STACK_PAGES as u64,
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE,
        )
        .map_err(|_| ExecError::OutOfMemory)?;

        let (user_sp, argc, argv_user_ptr) =
            setup_user_stack(pml4, frame_allocator, argv, stack_start, USER_STACK_TOP)?;
        Ok(ExecImage {
            page_table,
            entry: elf.entry,
            user_sp,
            argc,
            argv_user_ptr,
            heap_size,
        })
    })();

    if result.is_err() {
        let _ = memory::umem::free_uvm(page_table, frame_allocator);
    }
    result
}

fn parse_elf<S: ExecutableSource>(source: &S) -> Result<(ElfHeader, Vec<LoadSegment>), ExecError> {
    let mut bytes = [0u8; ELF_HEADER_SIZE];
    source.read_exact_at(0, &mut bytes)?;
    if bytes[0..4] != [0x7f, b'E', b'L', b'F'] {
        return Err(ExecError::InvalidElfMagic);
    }
    if bytes[4] != ELF_CLASS_64 {
        return Err(ExecError::UnsupportedElfClass);
    }
    if bytes[5] != ELF_DATA_LE {
        return Err(ExecError::UnsupportedEndian);
    }
    if bytes[6] != 1 || le_u32(&bytes, 20)? != 1 {
        return Err(ExecError::UnsupportedElfType);
    }
    if le_u16(&bytes, 16)? != ELF_TYPE_EXEC {
        return Err(ExecError::UnsupportedElfType);
    }
    if le_u16(&bytes, 18)? != ELF_MACHINE_X86_64 {
        return Err(ExecError::UnsupportedMachine);
    }
    if usize::from(le_u16(&bytes, 52)?) != ELF_HEADER_SIZE
        || usize::from(le_u16(&bytes, 54)?) != PROGRAM_HEADER_SIZE
    {
        return Err(ExecError::InvalidProgramHeader);
    }

    let elf = ElfHeader {
        entry: le_u64(&bytes, 24)?,
        phoff: le_u64(&bytes, 32)?,
        phnum: le_u16(&bytes, 56)?,
    };
    let table_len = u64::from(elf.phnum)
        .checked_mul(PROGRAM_HEADER_SIZE as u64)
        .ok_or(ExecError::ArithmeticOverflow)?;
    let table_end = elf
        .phoff
        .checked_add(table_len)
        .ok_or(ExecError::ArithmeticOverflow)?;
    if table_end > source.len() {
        return Err(ExecError::InvalidProgramHeader);
    }

    let stack_guard = USER_STACK_TOP
        .checked_sub((memory::STACK_PAGES as u64 + 1) * memory::PAGE_SIZE as u64)
        .ok_or(ExecError::ArithmeticOverflow)?;
    let mut segments: Vec<LoadSegment> = Vec::new();
    let mut entry_is_executable = false;
    for index in 0..u64::from(elf.phnum) {
        let offset = elf
            .phoff
            .checked_add(
                index
                    .checked_mul(PROGRAM_HEADER_SIZE as u64)
                    .ok_or(ExecError::ArithmeticOverflow)?,
            )
            .ok_or(ExecError::ArithmeticOverflow)?;
        let mut ph = [0u8; PROGRAM_HEADER_SIZE];
        source.read_exact_at(offset, &mut ph)?;
        if le_u32(&ph, 0)? != ELF_PROG_LOAD {
            continue;
        }
        let segment = LoadSegment {
            flags: le_u32(&ph, 4)?,
            offset: le_u64(&ph, 8)?,
            vaddr: le_u64(&ph, 16)?,
            filesz: le_u64(&ph, 32)?,
            memsz: le_u64(&ph, 40)?,
        };
        validate_segment(source.len(), stack_guard, segment)?;
        let end = segment
            .vaddr
            .checked_add(segment.memsz)
            .ok_or(ExecError::ArithmeticOverflow)?;
        for existing in &segments {
            let existing_end = existing
                .vaddr
                .checked_add(existing.memsz)
                .ok_or(ExecError::ArithmeticOverflow)?;
            if segment.vaddr < existing_end && existing.vaddr < end {
                return Err(ExecError::SegmentOverlap);
            }
        }
        if segment.flags & ELF_FLAG_EXECUTE != 0 && elf.entry >= segment.vaddr && elf.entry < end {
            entry_is_executable = true;
        }
        if segment.memsz != 0 {
            segments.push(segment);
        }
    }
    if !entry_is_executable || elf.entry < USER_CODE_START || elf.entry >= stack_guard {
        return Err(ExecError::EntryPointOutOfRange);
    }
    Ok((elf, segments))
}

fn validate_segment(file_len: u64, user_end: u64, segment: LoadSegment) -> Result<(), ExecError> {
    if segment.filesz > segment.memsz {
        return Err(ExecError::InvalidSegment);
    }
    let file_end = segment
        .offset
        .checked_add(segment.filesz)
        .ok_or(ExecError::ArithmeticOverflow)?;
    if file_end > file_len {
        return Err(ExecError::SegmentOutOfRange);
    }
    let memory_end = segment
        .vaddr
        .checked_add(segment.memsz)
        .ok_or(ExecError::ArithmeticOverflow)?;
    if segment.memsz != 0 && (segment.vaddr < USER_CODE_START || memory_end > user_end) {
        return Err(ExecError::SegmentOutOfRange);
    }
    if segment.offset % memory::PAGE_SIZE as u64 != segment.vaddr % memory::PAGE_SIZE as u64 {
        return Err(ExecError::InvalidSegment);
    }
    Ok(())
}

fn load_elf_segments<S: ExecutableSource>(
    source: &S,
    segments: &[LoadSegment],
    pml4: &mut PageTable,
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut (impl FrameAllocator<Size4KiB> + FrameDeallocator<Size4KiB>),
) -> Result<usize, ExecError> {
    let mut max_end = 0u64;
    for segment in segments {
        let end = segment
            .vaddr
            .checked_add(segment.memsz)
            .ok_or(ExecError::ArithmeticOverflow)?;
        max_end = cmp::max(max_end, end);
        let start_page = Page::containing_address(VirtAddr::new(segment.vaddr));
        let end_page = Page::containing_address(VirtAddr::new(end - 1));
        let mut flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
        if segment.flags & ELF_FLAG_WRITE != 0 {
            flags |= PageTableFlags::WRITABLE;
        }
        for page in Page::range_inclusive(start_page, end_page) {
            ensure_user_page_mapping(pml4, mapper, frame_allocator, page, flags)?;
        }
        zero_user_range(pml4, frame_allocator, segment.vaddr, segment.memsz)?;

        let mut copied = 0u64;
        let mut buffer = [0u8; BLOCK_SIZE];
        while copied < segment.filesz {
            let count = usize::try_from((segment.filesz - copied).min(BLOCK_SIZE as u64))
                .map_err(|_| ExecError::ArithmeticOverflow)?;
            source.read_exact_at(segment.offset + copied, &mut buffer[..count])?;
            copy_to_user_pagetable(
                pml4,
                frame_allocator,
                segment.vaddr + copied,
                &buffer[..count],
            )?;
            copied += count as u64;
        }
    }
    pg_round_up(max_end)
}

fn pg_round_up(value: u64) -> Result<usize, ExecError> {
    let rounded = value
        .checked_add(memory::PAGE_SIZE as u64 - 1)
        .ok_or(ExecError::ArithmeticOverflow)?
        & !(memory::PAGE_SIZE as u64 - 1);
    usize::try_from(rounded).map_err(|_| ExecError::ArithmeticOverflow)
}

fn ensure_user_page_mapping(
    pml4: &mut PageTable,
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    page: Page,
    flags: PageTableFlags,
) -> Result<(), ExecError> {
    let physical_memory_offset = memory::PHYSICAL_MEMORY_OFFSET
        .lock()
        .ok_or(ExecError::AddressSpace)?;
    if let Some(entry) = unsafe {
        memory::va::walk_pagetable(
            pml4,
            page.start_address(),
            false,
            physical_memory_offset,
            frame_allocator,
        )
    } {
        if entry.flags().contains(PageTableFlags::PRESENT) {
            entry.set_flags(entry.flags() | flags);
            return Ok(());
        }
    }
    memory::va::map_page(mapper, frame_allocator, page, flags).map_err(|_| ExecError::OutOfMemory)
}

fn validate_arguments(argv: &[Vec<u8>]) -> Result<(), ExecError> {
    if argv.len() > MAX_ARGUMENTS {
        return Err(ExecError::TooManyArguments);
    }
    let mut total = 0usize;
    for argument in argv {
        if argument.len() > MAX_ARGUMENT_LEN {
            return Err(ExecError::ArgumentTooLong);
        }
        total = total
            .checked_add(argument.len() + 1)
            .ok_or(ExecError::ArithmeticOverflow)?;
    }
    let pointer_bytes = (argv.len() + 1)
        .checked_mul(size_of::<u64>())
        .ok_or(ExecError::ArithmeticOverflow)?;
    total = total
        .checked_add(pointer_bytes + 3 * size_of::<u64>())
        .ok_or(ExecError::ArithmeticOverflow)?;
    if total > memory::STACK_PAGES * memory::PAGE_SIZE {
        return Err(ExecError::ArgumentsTooLarge);
    }
    Ok(())
}

fn setup_user_stack(
    pml4: &mut PageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    argv: &[Vec<u8>],
    stack_start: u64,
    stack_top: u64,
) -> Result<(u64, usize, u64), ExecError> {
    let mut sp = stack_top;
    let mut pointers = Vec::with_capacity(argv.len() + 1);
    for argument in argv {
        let length =
            u64::try_from(argument.len() + 1).map_err(|_| ExecError::ArithmeticOverflow)?;
        sp = sp.checked_sub(length).ok_or(ExecError::StackOverflow)? & !7;
        if sp < stack_start {
            return Err(ExecError::StackOverflow);
        }
        copy_to_user_pagetable(pml4, frame_allocator, sp, argument)?;
        copy_to_user_pagetable(pml4, frame_allocator, sp + argument.len() as u64, &[0])?;
        pointers.push(sp);
    }
    pointers.push(0);

    let pointer_bytes = pointers
        .len()
        .checked_mul(size_of::<u64>())
        .ok_or(ExecError::ArithmeticOverflow)?;
    sp = sp
        .checked_sub(pointer_bytes as u64)
        .ok_or(ExecError::StackOverflow)?
        & !15;
    let argv_user_ptr = sp;
    copy_u64_slice_to_user(pml4, frame_allocator, sp, &pointers)?;
    let initial = [u64::MAX, argv.len() as u64, argv_user_ptr];
    sp = sp
        .checked_sub((initial.len() * size_of::<u64>()) as u64)
        .ok_or(ExecError::StackOverflow)?;
    if sp < stack_start {
        return Err(ExecError::StackOverflow);
    }
    copy_u64_slice_to_user(pml4, frame_allocator, sp, &initial)?;
    Ok((sp, argv.len(), argv_user_ptr))
}

fn copy_u64_slice_to_user(
    pml4: &mut PageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    destination: u64,
    values: &[u64],
) -> Result<(), ExecError> {
    let mut bytes = Vec::with_capacity(values.len() * size_of::<u64>());
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    copy_to_user_pagetable(pml4, frame_allocator, destination, &bytes)
}

fn copy_to_user_pagetable(
    pml4: &mut PageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    destination: u64,
    source: &[u8],
) -> Result<(), ExecError> {
    let physical_memory_offset = memory::PHYSICAL_MEMORY_OFFSET
        .lock()
        .ok_or(ExecError::AddressSpace)?;
    let mut written = 0usize;
    while written < source.len() {
        let address = destination
            .checked_add(written as u64)
            .ok_or(ExecError::ArithmeticOverflow)?;
        let virtual_address = VirtAddr::new(address);
        let page_offset = usize::from(virtual_address.page_offset());
        let count = cmp::min(memory::PAGE_SIZE - page_offset, source.len() - written);
        let entry = unsafe {
            memory::va::walk_pagetable(
                pml4,
                virtual_address,
                false,
                physical_memory_offset,
                frame_allocator,
            )
        }
        .ok_or(ExecError::AddressSpace)?;
        if !entry.flags().contains(PageTableFlags::PRESENT) {
            return Err(ExecError::AddressSpace);
        }
        let page = unsafe {
            memory::va::phys_to_virt(PhysAddr::new(entry.addr().as_u64()), physical_memory_offset)
        };
        unsafe {
            ptr::copy_nonoverlapping(
                source[written..written + count].as_ptr(),
                page.as_mut_ptr::<u8>().add(page_offset),
                count,
            );
        }
        written += count;
    }
    Ok(())
}

fn zero_user_range(
    pml4: &mut PageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    start: u64,
    length: u64,
) -> Result<(), ExecError> {
    let physical_memory_offset = memory::PHYSICAL_MEMORY_OFFSET
        .lock()
        .ok_or(ExecError::AddressSpace)?;
    let mut cleared = 0u64;
    while cleared < length {
        let virtual_address = VirtAddr::new(
            start
                .checked_add(cleared)
                .ok_or(ExecError::ArithmeticOverflow)?,
        );
        let page_offset = usize::from(virtual_address.page_offset());
        let count = cmp::min(
            memory::PAGE_SIZE - page_offset,
            usize::try_from(length - cleared).unwrap_or(usize::MAX),
        );
        let entry = unsafe {
            memory::va::walk_pagetable(
                pml4,
                virtual_address,
                false,
                physical_memory_offset,
                frame_allocator,
            )
        }
        .ok_or(ExecError::AddressSpace)?;
        if !entry.flags().contains(PageTableFlags::PRESENT) {
            return Err(ExecError::AddressSpace);
        }
        let page = unsafe {
            memory::va::phys_to_virt(PhysAddr::new(entry.addr().as_u64()), physical_memory_offset)
        };
        unsafe { ptr::write_bytes(page.as_mut_ptr::<u8>().add(page_offset), 0, count) };
        cleared += count as u64;
    }
    Ok(())
}

/// Commit contains no file I/O or allocation. All fallible table lookups happen
/// before the first mutation; after CR3 switches, the unreachable old image is
/// released exactly once.
fn commit_exec(image: ExecImage) -> Result<(), ExecError> {
    let ids = {
        let cpu = cpu::CPU.lock();
        cpu.current_tid().zip(cpu.current_pid())
    };
    let Some((tid, pid)) = ids else {
        discard_exec_image(image.page_table);
        return Err(ExecError::ProcessState);
    };
    if memory::FRAME_ALLOCATOR.lock().is_none() {
        return Err(ExecError::AddressSpace);
    }

    // Resolve every fallible table lookup before changing either table. The
    // locks are held together only for this short, I/O-free commit section.
    let old_page_table = {
        let mut processes = thread::uprocess::PROCESS_TABLE.lock();
        let mut threads = thread::THREAD_TABLE.lock();
        let target = processes
            .get_mut(pid)
            .and_then(|entry| entry.as_mut())
            .zip(threads.get_mut(tid));
        let Some((process, current)) = target else {
            drop(threads);
            drop(processes);
            discard_exec_image(image.page_table);
            return Err(ExecError::ProcessState);
        };
        let Some(trap_frame) = current.tf else {
            drop(threads);
            drop(processes);
            discard_exec_image(image.page_table);
            return Err(ExecError::ProcessState);
        };

        let old = process.page_table;
        process.page_table = Some(image.page_table);
        process.heap_size = image.heap_size;
        current.context.rsp3 = image.user_sp;
        current.context.user_rip = image.entry;
        current.context.user_rdi = image.argc as u64;
        current.context.user_rsi = image.argv_user_ptr;
        unsafe {
            (*trap_frame).rax = 0;
            (*trap_frame).rdi = image.argc as u64;
            (*trap_frame).rsi = image.argv_user_ptr;
            (*trap_frame).rcx = image.entry;
        }
        old
    };
    cpu::CPU.lock().saved_user_rsp = image.user_sp;
    unsafe { control::Cr3::write(image.page_table, control::Cr3Flags::empty()) };

    if let Some(old_page_table) = old_page_table {
        let mut allocator = memory::FRAME_ALLOCATOR.lock();
        let allocator = allocator.as_mut().ok_or(ExecError::AddressSpace)?;
        memory::umem::free_uvm(old_page_table, allocator).map_err(|_| ExecError::AddressSpace)?;
    }
    Ok(())
}

fn discard_exec_image(page_table: PhysFrame) {
    if let Some(allocator) = memory::FRAME_ALLOCATOR.lock().as_mut() {
        let _ = memory::umem::free_uvm(page_table, allocator);
    }
}

fn le_u16(bytes: &[u8], offset: usize) -> Result<u16, ExecError> {
    let value: [u8; 2] = bytes
        .get(offset..offset + 2)
        .ok_or(ExecError::UnexpectedEof)?
        .try_into()
        .map_err(|_| ExecError::UnexpectedEof)?;
    Ok(u16::from_le_bytes(value))
}

fn le_u32(bytes: &[u8], offset: usize) -> Result<u32, ExecError> {
    let value: [u8; 4] = bytes
        .get(offset..offset + 4)
        .ok_or(ExecError::UnexpectedEof)?
        .try_into()
        .map_err(|_| ExecError::UnexpectedEof)?;
    Ok(u32::from_le_bytes(value))
}

fn le_u64(bytes: &[u8], offset: usize) -> Result<u64, ExecError> {
    let value: [u8; 8] = bytes
        .get(offset..offset + 8)
        .ok_or(ExecError::UnexpectedEof)?
        .try_into()
        .map_err(|_| ExecError::UnexpectedEof)?;
    Ok(u64::from_le_bytes(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_header() -> [u8; ELF_HEADER_SIZE] {
        let mut bytes = [0u8; ELF_HEADER_SIZE];
        bytes[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        bytes[4] = ELF_CLASS_64;
        bytes[5] = ELF_DATA_LE;
        bytes[6] = 1;
        bytes[16..18].copy_from_slice(&ELF_TYPE_EXEC.to_le_bytes());
        bytes[18..20].copy_from_slice(&ELF_MACHINE_X86_64.to_le_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
        bytes[24..32].copy_from_slice(&USER_CODE_START.to_le_bytes());
        bytes[32..40].copy_from_slice(&(ELF_HEADER_SIZE as u64).to_le_bytes());
        bytes[52..54].copy_from_slice(&(ELF_HEADER_SIZE as u16).to_le_bytes());
        bytes[54..56].copy_from_slice(&(PROGRAM_HEADER_SIZE as u16).to_le_bytes());
        bytes
    }

    #[test_case]
    fn slice_source_reads_exact_ranges() {
        let source = SliceExecutable(b"abcdef");
        let mut bytes = [0u8; 3];
        assert_eq!(source.read_exact_at(2, &mut bytes), Ok(()));
        assert_eq!(&bytes, b"cde");
        assert_eq!(
            source.read_exact_at(4, &mut bytes),
            Err(ExecError::UnexpectedEof)
        );
        assert_eq!(
            source.read_exact_at(u64::MAX, &mut bytes),
            Err(ExecError::ArithmeticOverflow)
        );
    }

    #[test_case]
    fn elf_header_rejects_bad_identity_fields() {
        let mut bytes = valid_header();
        bytes[0] = 0;
        assert_eq!(
            parse_elf(&SliceExecutable(&bytes)).map(|_| ()),
            Err(ExecError::InvalidElfMagic)
        );
        let mut bytes = valid_header();
        bytes[5] = 2;
        assert_eq!(
            parse_elf(&SliceExecutable(&bytes)).map(|_| ()),
            Err(ExecError::UnsupportedEndian)
        );
        let mut bytes = valid_header();
        bytes[18..20].copy_from_slice(&0x28u16.to_le_bytes());
        assert_eq!(
            parse_elf(&SliceExecutable(&bytes)).map(|_| ()),
            Err(ExecError::UnsupportedMachine)
        );
    }

    #[test_case]
    fn program_header_table_must_fit_in_source() {
        let mut bytes = valid_header();
        bytes[56..58].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(
            parse_elf(&SliceExecutable(&bytes)).map(|_| ()),
            Err(ExecError::InvalidProgramHeader)
        );
    }

    #[test_case]
    fn page_rounding_checks_overflow() {
        assert_eq!(pg_round_up(memory::PAGE_SIZE as u64), Ok(memory::PAGE_SIZE));
        assert_eq!(pg_round_up(u64::MAX), Err(ExecError::ArithmeticOverflow));
    }
}
