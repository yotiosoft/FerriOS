//! System-wide table of open files. Each live entry owns one inode reference.
//!
//! The process table may acquire the file table's reference-count lock. Release
//! both management locks before dropping a FileRef or entering the I/O lock
//! chain: open-file entry (offset), inode, then buffer cache.

use spin::Mutex;

use super::{FsError, RootInodeRef};

pub const NFILE: usize = 64;

struct OpenFile {
    inode: RootInodeRef,
    offset: u32,
}

// None is free. Some(0) is being closed and cannot be reused yet.
static REFS: Mutex<[Option<usize>; NFILE]> = Mutex::new([None; NFILE]);
static FILES: [Mutex<Option<OpenFile>>; NFILE] = [const { Mutex::new(None) }; NFILE];

/// An owning reference to one open file, shared by dup, fork and active reads.
pub(crate) struct FileRef(usize);

impl FileRef {
    pub(crate) fn allocate(inode: RootInodeRef) -> Option<Self> {
        let index = {
            let mut refs = REFS.lock();
            let index = refs.iter().position(Option::is_none)?;
            refs[index] = Some(1);
            index
        };
        *FILES[index].lock() = Some(OpenFile { inode, offset: 0 });
        Some(Self(index))
    }

    pub(crate) fn read(&self, dst: &mut [u8]) -> Result<usize, FsError> {
        if dst.is_empty() {
            return Ok(0);
        }
        let mut entry = FILES[self.0].lock();
        let file = entry.as_mut().expect("live file reference");
        let count = file.inode.lock()?.read_at(dst, file.offset)?;
        // read_at bounds the result by the remaining bytes in the u32-sized inode.
        file.offset += count as u32;
        Ok(count)
    }
}

impl Clone for FileRef {
    fn clone(&self) -> Self {
        let mut refs = REFS.lock();
        let count = refs[self.0].as_mut().expect("live file reference");
        *count = count.checked_add(1).expect("file reference count overflow");
        Self(self.0)
    }
}

impl Drop for FileRef {
    fn drop(&mut self) {
        {
            let mut refs = REFS.lock();
            let count = refs[self.0].as_mut().expect("live file reference");
            *count -= 1;
            if *count != 0 {
                return;
            }
        }

        let closed = FILES[self.0].lock().take().expect("live file reference");
        REFS.lock()[self.0] = None;
        drop(closed);
    }
}

#[cfg(test)]
pub(crate) fn slots_in_use() -> usize {
    REFS.lock().iter().flatten().count()
}
