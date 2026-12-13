//! Kernel descriptor operations on the current process. Paths and read buffers
//! are kernel slices so syscall wrappers can handle user-memory copies separately.
//! Call from process context with the current process running in the kernel.

use abi::ProcessID;

use crate::{
    cpu::CPU,
    fs::{
        FsError,
        file::FileRef,
        layout::{T_DEV, T_DIR, T_FILE},
        namei, root_inodes,
    },
};

use super::{PROCESS_TABLE, Process, ProcessState, ProcessTable};

pub const NOFILE: usize = 16;
pub type Fd = usize;
pub(super) type FdTable = [Option<FileRef>; NOFILE];
pub(super) const EMPTY_FDS: FdTable = [const { None }; NOFILE];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdError {
    NoProcess,
    BadFd,
    FdTableFull,
    FileTableFull,
    IsDirectory,
    IsDevice,
    InvalidFileType(u16),
    Filesystem(FsError),
}

impl From<FsError> for FdError {
    fn from(error: FsError) -> Self {
        Self::Filesystem(error)
    }
}

fn current_pid() -> Result<ProcessID, FdError> {
    CPU.lock().current_pid().ok_or(FdError::NoProcess)
}

fn live_process(table: &mut ProcessTable, pid: ProcessID) -> Result<&mut Process, FdError> {
    table
        .get_mut(pid)
        .filter(|process| process.info.state == ProcessState::Alive)
        .ok_or(FdError::NoProcess)
}

fn vacant_fd(fds: &FdTable) -> Result<Fd, FdError> {
    fds.iter()
        .position(Option::is_none)
        .ok_or(FdError::FdTableFull)
}

fn lookup(fds: &FdTable, fd: Fd) -> Result<&FileRef, FdError> {
    fds.get(fd).and_then(Option::as_ref).ok_or(FdError::BadFd)
}

/// Open an absolute path to a regular file, with its own offset starting at zero.
pub fn open_readonly(path: &[u8]) -> Result<Fd, FdError> {
    let pid = current_pid()?;
    let inode = namei(root_inodes()?, path)?;
    match inode.lock()?.type_ {
        T_FILE => {}
        T_DIR => return Err(FdError::IsDirectory),
        T_DEV => return Err(FdError::IsDevice),
        other => return Err(FdError::InvalidFileType(other)),
    }

    let file = FileRef::allocate(inode).ok_or(FdError::FileTableFull)?;
    // The guard drops before `file` if installing the descriptor fails.
    let mut processes = PROCESS_TABLE.lock();
    let fds = &mut live_process(&mut processes, pid)?.fds;
    let fd = vacant_fd(fds)?;
    fds[fd] = Some(file);
    Ok(fd)
}

fn acquire(fd: Fd) -> Result<FileRef, FdError> {
    let pid = current_pid()?;
    let mut processes = PROCESS_TABLE.lock();
    let process = live_process(&mut processes, pid)?;
    Ok(lookup(&process.fds, fd)?.clone())
}

/// Read at the shared offset. On error the offset is preserved, and `dst` may
/// have been partially overwritten by the filesystem.
pub fn read(fd: Fd, dst: &mut [u8]) -> Result<usize, FdError> {
    let file = acquire(fd)?;
    Ok(file.read(dst)?)
}

/// Install a new descriptor for the same open file and shared offset.
pub fn dup(fd: Fd) -> Result<Fd, FdError> {
    let pid = current_pid()?;
    let mut processes = PROCESS_TABLE.lock();
    let fds = &mut live_process(&mut processes, pid)?.fds;
    let file = lookup(fds, fd)?;
    let new_fd = vacant_fd(fds)?;
    fds[new_fd] = Some(file.clone());
    Ok(new_fd)
}

/// Remove a descriptor. Any active read keeps its own reference to the file.
pub fn close(fd: Fd) -> Result<(), FdError> {
    let pid = current_pid()?;
    let file = {
        let mut processes = PROCESS_TABLE.lock();
        let fds = &mut live_process(&mut processes, pid)?.fds;
        fds.get_mut(fd)
            .and_then(Option::take)
            .ok_or(FdError::BadFd)?
    };
    drop(file);
    Ok(())
}

#[cfg(test)]
mod tests;
