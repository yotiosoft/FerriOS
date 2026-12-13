use abi::{ProcessID, RetValue};

use crate::{
    cpu, memory,
    scheduler::{yield_from_context, yield_from_syscall_context},
    thread::{self, ThreadState},
};

use super::{NPROCESS, PROCESS_TABLE, ProcessState};

const INIT_PID: ProcessID = 0;

pub fn fork() -> Result<ProcessID, &'static str> {
    let (parent_tid, parent_user_rsp) = {
        let cpu = cpu::CPU.lock();
        (
            cpu.current_tid().ok_or("no current thread")?,
            cpu.saved_user_rsp,
        )
    };
    let (parent_pid, parent_tf) = {
        let threads = thread::THREAD_TABLE.lock();
        let current = &threads[parent_tid];
        let tf = current.tf.ok_or("no trapframe")?;
        (current.pid.ok_or("no process")?, unsafe { *tf })
    };

    super::start_process(|child| {
        let (parent, fds) = {
            let processes = PROCESS_TABLE.lock();
            let parent = processes.get(parent_pid).ok_or("process not found")?;
            if parent.info.state != ProcessState::Alive {
                return Err("parent is exiting");
            }
            (parent.info, parent.fds.clone())
        };
        child.fds = fds;
        child.info.ppid = Some(parent_pid);
        child.info.heap_size = parent.heap_size;

        let parent_pml4 = memory::umem::get_process_page_table(parent)?;
        let page_table = {
            let mut allocator = memory::FRAME_ALLOCATOR.lock();
            let allocator = allocator
                .as_mut()
                .ok_or("FRAME_ALLOCATOR not initialized")?;
            memory::umem::copy_uvm(allocator, parent_pml4)?
        };
        child.info.page_table = Some(page_table);

        let mut threads = thread::THREAD_TABLE.lock();
        let child_tid = child.info.threads[0].expect("no child thread");
        let child_thread = &mut threads[child_tid];
        let child_tf = child_thread.tf.expect("no trapframe");
        unsafe {
            *child_tf = parent_tf;
            (*child_tf).rax = 0;
            (*child_tf).rsp = parent_user_rsp;
        }

        // 子は fork の syscall 復帰点から最初にユーザ空間へ入る。
        child_thread.context.rip = super::uthread::fork_return_trampoline as u64;
        child_thread.context.rsp =
            child_thread.kstack - core::mem::size_of::<thread::trapframe::TrapFrame>() as u64;
        child_thread.context.rsp3 = parent_user_rsp;
        child_thread.context.user_rip = parent_tf.rcx;
        child_thread.context.user_rdi = parent_tf.rdi;
        child_thread.context.user_rsi = parent_tf.rsi;

        crate::debug!(
            "[fork] child pid={}, tid={}, user_rip={:#x}, rsp3={:#x}",
            child.info.pid,
            child_tid,
            child_thread.context.user_rip,
            child_thread.context.rsp3,
        );
        Ok(())
    })
}

pub fn getpid() -> Result<ProcessID, &'static str> {
    cpu::CPU.lock().current_pid().ok_or("no process")
}

pub fn exit(ret_value: RetValue) -> Result<(), &'static str> {
    finish_exit(getpid()?, ret_value)?;
    yield_from_syscall_context();
    panic!("exited process resumed");
}

pub(crate) fn exit_from_interrupt() -> ! {
    finish_exit(getpid().expect("no interrupted process"), abi::RET_ERROR)
        .expect("cannot exit interrupted process");
    // Timer entry did not swap GS. The syscall yield would swap it on exit.
    yield_from_context();
    panic!("exited process resumed");
}

pub(super) fn finish_exit(pid: ProcessID, ret_value: RetValue) -> Result<(), &'static str> {
    if pid == INIT_PID {
        return Err("init exiting");
    }

    let (tids, fds) = {
        let mut processes = PROCESS_TABLE.lock();
        let process = processes.get_mut(pid).ok_or("no process")?;
        if process.info.state != ProcessState::Alive {
            return Err("process is exiting");
        }

        process.info.state = ProcessState::Exiting;
        process.info.exit_status = ret_value;
        (
            process.info.threads,
            core::mem::replace(&mut process.fds, super::fd::EMPTY_FDS),
        )
    };
    drop(fds);

    {
        let mut threads = thread::THREAD_TABLE.lock();
        for tid in tids.into_iter().flatten() {
            assert_eq!(threads[tid].pid, Some(pid));
            threads[tid].state = ThreadState::Zombie;
        }
    }

    // Publish the zombie after discarding its descriptors and stopping its threads.
    let mut processes = PROCESS_TABLE.lock();
    processes.get_mut(pid).expect("exiting process").info.state = ProcessState::Zombie;
    Ok(())
}

pub fn wait() -> Result<(ProcessID, RetValue), &'static str> {
    let pid = getpid()?;
    loop {
        let child = {
            let mut processes = PROCESS_TABLE.lock();
            let mut have_children = false;
            let mut zombie = None;
            for i in 0..NPROCESS {
                if processes
                    .get(i)
                    .is_some_and(|child| child.info.ppid == Some(pid))
                {
                    have_children = true;
                    if let Some(child) = processes.take_zombie(i) {
                        zombie = Some(child);
                        break;
                    }
                }
            }
            if !have_children {
                return Err("no child process");
            }
            if zombie.is_none() && processes.get(pid).ok_or("no process")?.info.killed {
                return Err("this process has killed");
            }
            zombie
        };

        if let Some(child) = child {
            let status = (child.info.pid, child.info.exit_status);
            super::free_process(child)?;
            return Ok(status);
        }
        yield_from_syscall_context();
    }
}

pub fn kill(pid: ProcessID) -> Result<(), &'static str> {
    let mut processes = PROCESS_TABLE.lock();
    let process = processes.get_mut(pid).ok_or("no process")?;
    process.info.killed = true;
    Ok(())
}
