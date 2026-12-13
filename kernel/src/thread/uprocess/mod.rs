use abi::ProcessID;
use lazy_static::lazy_static;
use spin::Mutex;
use x86_64::{registers::control::Cr3, structures::paging::PhysFrame};

use crate::{exec, memory};

use super::{THREAD_TABLE, ThreadState};

pub mod fd;
pub mod syscalls;
mod uthread;

/// ユーザコード
pub const USER_CODE_START: u64 = 0x0000_1000_0000_0000;

/// ユーザスタック
pub const USER_STACK_TOP: u64 = 0x0000_2000_0000_0000;

/// 最大プロセス数
pub const NPROCESS: usize = 16;

/// 1プロセスあたりの最大スレッド数
pub const NTHREAD_PER_PROCESS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    Alive,
    Exiting,
    Zombie,
}

/// A copy of the process metadata. Taking a snapshot acquires no file references.
#[derive(Debug, Clone, Copy)]
pub struct ProcessSnapshot {
    pub pid: ProcessID,
    pub ppid: Option<ProcessID>,
    pub state: ProcessState,
    pub threads: [Option<usize>; NTHREAD_PER_PROCESS],
    pub nthread: usize,
    pub page_table: Option<PhysFrame>,
    pub exit_status: abi::RetValue,
    pub killed: bool,
    pub heap_size: usize,
}

pub(crate) struct Process {
    pub(crate) info: ProcessSnapshot,
    fds: fd::FdTable,
}

enum ProcessSlot {
    Free,
    Reserved,
    Occupied(Process),
}

pub(crate) struct ProcessTable {
    slots: [ProcessSlot; NPROCESS],
}

impl ProcessTable {
    pub(crate) fn get(&self, pid: ProcessID) -> Option<&Process> {
        match self.slots.get(pid)? {
            ProcessSlot::Occupied(process) => Some(process),
            _ => None,
        }
    }

    pub(crate) fn get_mut(&mut self, pid: ProcessID) -> Option<&mut Process> {
        match self.slots.get_mut(pid)? {
            ProcessSlot::Occupied(process) => Some(process),
            _ => None,
        }
    }

    fn reserve(&mut self) -> Result<ProcessID, &'static str> {
        let pid = self
            .slots
            .iter()
            .position(|slot| matches!(slot, ProcessSlot::Free))
            .ok_or("Process table is full")?;
        self.slots[pid] = ProcessSlot::Reserved;
        Ok(pid)
    }

    fn publish(&mut self, process: Process) {
        let pid = process.info.pid;
        assert!(matches!(self.slots[pid], ProcessSlot::Reserved));
        self.slots[pid] = ProcessSlot::Occupied(process);
    }

    fn take_zombie(&mut self, pid: ProcessID) -> Option<Process> {
        if self.get(pid)?.info.state != ProcessState::Zombie {
            return None;
        }
        // Keep the PID reserved until wait finishes reclaiming the process.
        match core::mem::replace(&mut self.slots[pid], ProcessSlot::Reserved) {
            ProcessSlot::Occupied(process) => Some(process),
            _ => unreachable!(),
        }
    }

    fn release(&mut self, pid: ProcessID) {
        assert!(matches!(self.slots[pid], ProcessSlot::Reserved));
        self.slots[pid] = ProcessSlot::Free;
    }
}

lazy_static! {
    pub(crate) static ref PROCESS_TABLE: Mutex<ProcessTable> = Mutex::new(ProcessTable {
        slots: [const { ProcessSlot::Free }; NPROCESS],
    });
}

/// 実行する ELF ファイルを指定してユーザプロセスを生成
pub fn create_user_process_from_path(path: &str) -> Result<(), &'static str> {
    start_process(|process| {
        let prepared =
            exec::load_exec_image(path.as_bytes(), &[]).map_err(exec::ExecError::as_str)?;
        process.info.page_table = Some(prepared.page_table);
        process.info.heap_size = prepared.heap_size;

        let mut threads = THREAD_TABLE.lock();
        let tid = process.info.threads[0].expect("no first thread");
        let thread = &mut threads[tid];
        thread.context.rsp3 = prepared.user_sp;
        thread.context.user_rip = prepared.entry;
        thread.context.user_rdi = prepared.argc as u64;
        thread.context.user_rsi = prepared.argv_user_ptr;

        let tf = thread.tf.expect("no trapframe");
        unsafe {
            (*tf).rdi = prepared.argc as u64;
            (*tf).rsi = prepared.argv_user_ptr;
            (*tf).rcx = prepared.entry;
        }
        Ok(())
    })?;
    Ok(())
}

/// Prepare a private process with an embryo thread before publishing it.
fn start_process(
    prepare: impl FnOnce(&mut Process) -> Result<(), &'static str>,
) -> Result<ProcessID, &'static str> {
    let mut process = alloc_proc()?;
    if let Err(error) = prepare(&mut process) {
        free_process(process)?;
        return Err(error);
    }

    let info = process.info;
    PROCESS_TABLE.lock().publish(process);
    let mut threads = THREAD_TABLE.lock();
    for tid in info.threads.into_iter().flatten() {
        threads[tid].state = ThreadState::Runnable;
    }
    Ok(info.pid)
}

fn alloc_proc() -> Result<Process, &'static str> {
    let pid = PROCESS_TABLE.lock().reserve()?;
    let mut first_thread = match uthread::create_user_thread() {
        Ok(thread) => thread,
        Err(error) => {
            PROCESS_TABLE.lock().release(pid);
            return Err(error);
        }
    };
    first_thread.pid = Some(pid);
    THREAD_TABLE.lock()[first_thread.tid] = first_thread;

    let mut threads = [None; NTHREAD_PER_PROCESS];
    threads[0] = Some(first_thread.tid);
    Ok(Process {
        info: ProcessSnapshot {
            pid,
            ppid: None,
            state: ProcessState::Alive,
            threads,
            nthread: 1,
            page_table: None,
            exit_status: abi::RET_SUCCESS,
            killed: false,
            heap_size: 0,
        },
        fds: fd::EMPTY_FDS,
    })
}

/// Reclaim an unpublished process or a zombie removed by wait.
fn free_process(process: Process) -> Result<(), &'static str> {
    let Process { info, fds } = process;
    drop(fds);

    if let Some(page_table) = info.page_table {
        if Cr3::read().0 == page_table {
            return Err("cannot free cr3 active page table");
        }
        let mut allocator = memory::FRAME_ALLOCATOR.lock();
        let allocator = allocator
            .as_mut()
            .ok_or("FRAME_ALLOCATOR not initialized")?;
        memory::umem::free_uvm(page_table, allocator)?;
    }

    {
        let mut threads = THREAD_TABLE.lock();
        for tid in info.threads.into_iter().flatten() {
            let thread = &mut threads[tid];
            assert_eq!(thread.pid, Some(info.pid));
            if thread.kstack != 0 {
                let layout = alloc::alloc::Layout::from_size_align(memory::STACK_SIZE, 16)
                    .expect("invalid kernel stack layout");
                let base = (thread.kstack - memory::STACK_SIZE as u64) as *mut u8;
                unsafe { alloc::alloc::dealloc(base, layout) };
            }
            // The trap frame resides on the freed kernel stack.
            *thread = super::Thread::new();
        }
    }

    PROCESS_TABLE.lock().release(info.pid);
    Ok(())
}
