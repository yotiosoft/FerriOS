use alloc::vec;

use super::*;
use crate::{
    exec,
    fs::{
        block::BLOCK_SIZE,
        file::{NFILE, slots_in_use},
    },
    memory,
    thread::uprocess::{self, syscalls},
};

const INIT: &[u8] = b"/init";
const CHILD: &[u8] = b"/child";

fn fixture_process() -> ProcessID {
    uprocess::start_process(|_| Ok(())).unwrap()
}

// The library test boot has no scheduler. Install the fixture's CPU identity
// while exercising the same current-process entry points as syscall callers.
fn as_current<T>(pid: ProcessID, run: impl FnOnce() -> T) -> T {
    let tid = PROCESS_TABLE.lock().get(pid).unwrap().info.threads[0];
    let (previous_tid, previous_rsp) = {
        let mut cpu = CPU.lock();
        let previous = (cpu.current_tid, cpu.saved_user_rsp);
        cpu.current_tid = tid;
        previous
    };
    let result = run();
    let mut cpu = CPU.lock();
    cpu.current_tid = previous_tid;
    cpu.saved_user_rsp = previous_rsp;
    result
}

fn discard(pid: ProcessID) {
    let process = {
        let mut table = PROCESS_TABLE.lock();
        table.get_mut(pid).unwrap().info.state = ProcessState::Zombie;
        table.take_zombie(pid).unwrap()
    };
    uprocess::free_process(process).unwrap();
}

fn init_inum() -> u32 {
    namei(root_inodes().unwrap(), INIT).unwrap().inum()
}

fn read_byte(fd: Fd) -> u8 {
    let mut bytes = [0];
    assert_eq!(read(fd, &mut bytes), Ok(1));
    bytes[0]
}

#[test_case]
fn open_dup_close_and_in_flight_read() {
    let pid = fixture_process();
    let inodes = root_inodes().unwrap();
    let inum = init_inum();

    as_current(pid, || {
        let first = open_readonly(INIT).unwrap();
        let independent = open_readonly(INIT).unwrap();
        let duplicate = dup(first).unwrap();
        assert_eq!((first, independent, duplicate), (0, 1, 2));
        assert_eq!(slots_in_use(), 2);
        assert_eq!(inodes.refcnt(inum), 2);

        assert_eq!(read_byte(first), 0x7f);
        assert_eq!(read_byte(duplicate), b'E');
        assert_eq!(read_byte(first), b'L');
        assert_eq!(read_byte(independent), 0x7f);
        let in_flight = acquire(first).unwrap();
        close(first).unwrap();
        close(duplicate).unwrap();
        assert_eq!(read(first, &mut [0]), Err(FdError::BadFd));
        assert_eq!(close(first), Err(FdError::BadFd));
        assert_eq!(dup(usize::MAX), Err(FdError::BadFd));

        let replacement = open_readonly(INIT).unwrap();
        assert_eq!(replacement, first);
        assert_eq!(slots_in_use(), 3);
        let mut byte = [0];
        assert_eq!(in_flight.read(&mut byte), Ok(1));
        assert_eq!(byte[0], b'F');
        assert_eq!(read_byte(replacement), 0x7f);
        drop(in_flight);
        assert_eq!(slots_in_use(), 2);
        assert_eq!(inodes.refcnt(inum), 2);
        close(independent).unwrap();
        close(replacement).unwrap();
    });

    assert_eq!(slots_in_use(), 0);
    assert_eq!(inodes.refcnt(inum), 0);
    discard(pid);
}

#[test_case]
fn descriptor_and_file_table_limits_rollback_independently() {
    let inodes = root_inodes().unwrap();
    let inum = init_inum();
    let pid = fixture_process();
    as_current(pid, || {
        assert_eq!(open_readonly(INIT), Ok(0));
        for fd in 1..NOFILE {
            assert_eq!(dup(0), Ok(fd));
        }
        assert_eq!(dup(0), Err(FdError::FdTableFull));
        assert_eq!(open_readonly(INIT), Err(FdError::FdTableFull));
        assert_eq!(slots_in_use(), 1);
        assert_eq!(inodes.refcnt(inum), 1);
        for fd in 0..NOFILE {
            close(fd).unwrap();
        }
    });
    assert_eq!(slots_in_use(), 0);
    assert_eq!(inodes.refcnt(inum), 0);

    let holders: [ProcessID; NFILE.div_ceil(NOFILE)] = core::array::from_fn(|_| fixture_process());
    for index in 0..NFILE {
        as_current(holders[index / NOFILE], || {
            assert_eq!(open_readonly(INIT), Ok(index % NOFILE));
        });
    }
    as_current(pid, || {
        assert_eq!(open_readonly(INIT), Err(FdError::FileTableFull));
    });
    assert_eq!(slots_in_use(), NFILE);
    assert_eq!(inodes.refcnt(inum), NFILE);

    as_current(holders[0], || close(0).unwrap());
    as_current(pid, || assert_eq!(open_readonly(INIT), Ok(0)));
    for holder in holders {
        discard(holder);
    }
    discard(pid);
    assert_eq!(slots_in_use(), 0);
    assert_eq!(inodes.refcnt(inum), 0);
}

#[test_case]
fn open_reports_path_and_inode_type_errors() {
    let pid = fixture_process();
    let inodes = root_inodes().unwrap();
    let child = namei(inodes, CHILD).unwrap();
    let inum = child.inum();

    as_current(pid, || {
        assert_eq!(open_readonly(b"/"), Err(FdError::IsDirectory));
        assert_eq!(
            open_readonly(b"init"),
            Err(FsError::RelativePathUnsupported.into())
        );
        assert_eq!(open_readonly(b"/missing"), Err(FsError::NotFound.into()));
        child.lock().unwrap().type_ = T_DEV;
        assert_eq!(open_readonly(CHILD), Err(FdError::IsDevice));
        child.lock().unwrap().type_ = T_FILE;
        assert_eq!(open_readonly(CHILD), Ok(0));
        close(0).unwrap();
    });

    assert_eq!(slots_in_use(), 0);
    assert_eq!(inodes.refcnt(inum), 1);
    drop(child);
    assert_eq!(inodes.refcnt(inum), 0);
    discard(pid);
}

#[test_case]
fn reads_preserve_offset_on_empty_eof_and_partial_error() {
    let pid = fixture_process();
    let inode = namei(root_inodes().unwrap(), INIT).unwrap();

    as_current(pid, || {
        let fd = open_readonly(INIT).unwrap();
        assert_eq!(read(fd, &mut []), Ok(0));
        assert_eq!(read_byte(fd), 0x7f);

        let address = {
            let mut locked = inode.lock().unwrap();
            core::mem::replace(&mut locked.addrs[1], u32::MAX)
        };
        let mut corrupt_read = [0; BLOCK_SIZE];
        let result = read(fd, &mut corrupt_read);
        inode.lock().unwrap().addrs[1] = address;
        assert!(matches!(result, Err(FdError::Filesystem(_))));
        assert_eq!(read_byte(fd), b'E');

        let size = inode.lock().unwrap().size as usize;
        let mut rest = vec![0; size];
        assert_eq!(read(fd, &mut rest), Ok(size - 2));
        assert_eq!(&rest[..2], b"LF");
        assert_eq!(read(fd, &mut [0]), Ok(0));
        assert_eq!(read(fd, &mut [0]), Ok(0));
        // Expose one additional byte to verify that EOF kept the exact offset.
        inode.lock().unwrap().size += 1;
        let result = read(fd, &mut [0]);
        inode.lock().unwrap().size -= 1;
        assert_eq!(result, Ok(1));
        close(fd).unwrap();
    });

    discard(pid);
}

#[test_case]
fn fork_exec_exit_and_pid_reuse() {
    uprocess::create_user_process_from_path("/init").unwrap();
    let parent = 0;
    let inodes = root_inodes().unwrap();
    let inum = init_inum();

    as_current(parent, || {
        assert_eq!(open_readonly(CHILD), Ok(0));
        let fd = open_readonly(INIT).unwrap();
        assert_eq!(fd, 1);
        close(0).unwrap();
        assert_eq!(read_byte(fd), 0x7f);
        let parent_page_table = {
            let mut table = PROCESS_TABLE.lock();
            table.get_mut(parent).unwrap().info.page_table.take()
        };
        // fork has already acquired the inherited refs when page-table lookup fails.
        assert_eq!(syscalls::fork(), Err("no page table"));
        assert!(PROCESS_TABLE.lock().get(1).is_none());
        PROCESS_TABLE
            .lock()
            .get_mut(parent)
            .unwrap()
            .info
            .page_table = parent_page_table;

        let child = syscalls::fork().unwrap();
        assert_eq!(child, 1);
        assert_eq!(slots_in_use(), 1);
        assert_eq!(inodes.refcnt(inum), 1);
        as_current(child, || {
            assert_eq!(read(0, &mut [0]), Err(FdError::BadFd));
            assert_eq!(read_byte(fd), b'E');
        });
        assert_eq!(read_byte(fd), b'L');
        as_current(child, || {
            assert_eq!(exec::exec("/missing", &[]), Err(exec::ExecError::NotFound));
            assert_eq!(read_byte(fd), b'F');
            exec::exec("/child", &[]).unwrap();
            // The test continues on its original kernel stack and page table.
            unsafe { memory::kmem::switch_to_kernel_page_table() };
            assert_eq!(read_byte(fd), 2);
        });

        close(fd).unwrap();
        as_current(child, || assert_eq!(read_byte(fd), 1));
        syscalls::kill(child).unwrap();
        assert!(PROCESS_TABLE.lock().get(child).unwrap().info.killed);
        syscalls::finish_exit(child, abi::RET_ERROR).unwrap();
        assert_eq!(slots_in_use(), 0);
        assert_eq!(inodes.refcnt(inum), 0);
        assert_eq!(syscalls::wait(), Ok((child, abi::RET_ERROR)));

        let reused = syscalls::fork().unwrap();
        assert_eq!(reused, child);
        as_current(reused, || {
            assert_eq!(read(fd, &mut [0]), Err(FdError::BadFd));
            assert_eq!(open_readonly(CHILD), Ok(0));
        });
        syscalls::finish_exit(reused, abi::RET_SUCCESS).unwrap();
        assert_eq!(slots_in_use(), 0);
        assert_eq!(syscalls::wait(), Ok((reused, abi::RET_SUCCESS)));
    });
    discard(parent);
}
