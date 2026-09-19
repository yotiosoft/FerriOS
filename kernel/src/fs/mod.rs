pub mod bcache;
pub mod block;
pub mod dir;
pub mod inode;
pub mod layout;
pub mod superblock;

pub use dir::{DirLookup, ParentLookup, lookup_dir, name_eq, namei, namei_parent, next_component};
pub use superblock::{FileSystem, FsError, read_superblock, validate_superblock};

pub fn init() -> Result<(), bcache::BufferError> {
    bcache::init()
}
