use super::*;
use crate::{cpu, memory::umem::grow_process_heap};

pub fn sbrk(n: isize) -> Result<abi::UserAddress, &'static str> {
    let pid = cpu::CPU.lock().current_pid().ok_or("no process")?;
    let mut process_table = thread::uprocess::PROCESS_TABLE.lock();
    let current = process_table.get_mut(pid).ok_or("no process")?;
    let address = current.info.heap_size as u64;
    grow_process_heap(n, &mut current.info)?;
    Ok(address)
}
