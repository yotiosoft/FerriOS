//! Read-only directory and absolute path lookup.

use super::{
    FsError,
    block::BlockDevice,
    inode::{InodeCache, InodeRef, LockedInode, NINODE},
    layout::{DIRSIZ, DirEntry, ROOT_INO, T_DIR},
};

const DIRENT_SIZE: usize = core::mem::size_of::<u16>() + DIRSIZ;

pub struct DirLookup<'cache, 'device, D: BlockDevice, const B: usize, const I: usize = NINODE> {
    pub inode: InodeRef<'cache, 'device, D, B, I>,
    pub offset: u32,
}

pub struct ParentLookup<
    'path,
    'cache,
    'device,
    D: BlockDevice,
    const B: usize,
    const I: usize = NINODE,
> {
    pub parent: InodeRef<'cache, 'device, D, B, I>,
    pub name: &'path [u8],
}

/// ディスク上の固定長ファイル名と入力名をバイト列として比較する。
/// ディスク側は最初の NUL までを名前とし、入力が `DIRSIZ` を超える場合は
/// `NameTooLong` を返す。
pub fn name_eq(entry_name: &[u8; DIRSIZ], name: &[u8]) -> Result<bool, FsError> {
    if name.len() > DIRSIZ {
        return Err(FsError::NameTooLong);
    }
    let entry_len = entry_name
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(DIRSIZ);
    Ok(&entry_name[..entry_len] == name)
}

/// `cursor` 以降にある次のパス要素を、元の `path` のスライスとして返す。
/// 連続する `/` と空要素を読み飛ばし、要素が `DIRSIZ` を超えた場合は
/// `NameTooLong` を返す。
pub fn next_component<'path>(
    path: &'path [u8],
    cursor: &mut usize,
) -> Result<Option<&'path [u8]>, FsError> {
    if *cursor > path.len() {
        return Err(FsError::CorruptFilesystem);
    }

    while *cursor < path.len() && path[*cursor] == b'/' {
        *cursor = cursor.checked_add(1).ok_or(FsError::OutOfRange)?;
    }
    if *cursor == path.len() {
        return Ok(None);
    }

    let start = *cursor;
    while *cursor < path.len() && path[*cursor] != b'/' {
        *cursor = cursor.checked_add(1).ok_or(FsError::OutOfRange)?;
    }
    let component = path.get(start..*cursor).ok_or(FsError::CorruptFilesystem)?;
    if component.len() > DIRSIZ {
        return Err(FsError::NameTooLong);
    }
    Ok(Some(component))
}

/// ロック済みディレクトリを先頭から走査して、指定名のエントリを検索する。
/// 未使用エントリは無視し、発見時は未ロックの inode 参照とバイト位置を返す。
/// ディレクトリ形式や inode 番号の破損はエラーとして報告する。
pub fn lookup_dir<'cache, 'device, D: BlockDevice, const B: usize, const I: usize>(
    dir: &LockedInode<'_, 'cache, 'device, D, B, I>,
    name: &[u8],
) -> Result<Option<DirLookup<'cache, 'device, D, B, I>>, FsError> {
    if name.len() > DIRSIZ {
        return Err(FsError::NameTooLong);
    }
    if dir.type_ != T_DIR {
        return Err(FsError::NotDirectory);
    }

    let size = usize::try_from(dir.size).map_err(|_| FsError::CorruptFilesystem)?;
    if size % DIRENT_SIZE != 0 {
        return Err(FsError::MisalignedDirectorySize);
    }

    let mut bytes = [0u8; DIRENT_SIZE];
    let mut offset = 0usize;
    while offset < size {
        let disk_offset = u32::try_from(offset).map_err(|_| FsError::CorruptFilesystem)?;
        if dir.read_at(&mut bytes, disk_offset)? != DIRENT_SIZE {
            return Err(FsError::CorruptDirectoryEntry);
        }

        let inum = u16::from_le_bytes([bytes[0], bytes[1]]);
        if inum != 0 {
            let inum = u32::from(inum);
            dir.validate_inum(inum).map_err(|error| match error {
                FsError::InvalidInode | FsError::InodeOutOfRange => FsError::InvalidInodeNumber,
                other => other,
            })?;
            let entry_name: &[u8; DIRSIZ] = bytes[2..]
                .try_into()
                .map_err(|_| FsError::CorruptDirectoryEntry)?;
            if name_eq(entry_name, name)? {
                let inode = dir.iget(inum)?;
                return Ok(Some(DirLookup {
                    inode,
                    offset: disk_offset,
                }));
            }
        }

        offset = offset
            .checked_add(DIRENT_SIZE)
            .ok_or(FsError::CorruptFilesystem)?;
    }
    Ok(None)
}

/// 絶対パスを `ROOT_INO` から順に解決し、最終 inode を未ロックで返す。
/// 各要素はディスク上のディレクトリエントリとして検索するため、`.` と `..` も
/// 特別扱いせず通常のエントリとして解決する。
pub fn namei<'cache, 'device, D: BlockDevice, const B: usize, const I: usize>(
    cache: &'cache InodeCache<'device, D, B, I>,
    path: &[u8],
) -> Result<InodeRef<'cache, 'device, D, B, I>, FsError> {
    validate_absolute(path)?;
    let mut current = cache.iget(ROOT_INO)?;
    let mut cursor = 0;

    while let Some(component) = next_component(path, &mut cursor)? {
        let next = {
            let directory = current.lock()?;
            lookup_dir(&directory, component)?
                .ok_or(FsError::NotFound)?
                .inode
        };
        current = next;
    }
    Ok(current)
}

/// 絶対パスの最終要素を検索せず、その親ディレクトリと要素名を返す。
/// 末尾の `/` は無視し、返却する親 inode は未ロック状態にする。
/// 最終要素がない場合は `MissingFinalComponent` を返す。
pub fn namei_parent<'path, 'cache, 'device, D: BlockDevice, const B: usize, const I: usize>(
    cache: &'cache InodeCache<'device, D, B, I>,
    path: &'path [u8],
) -> Result<ParentLookup<'path, 'cache, 'device, D, B, I>, FsError> {
    if path.is_empty() {
        return Err(FsError::MissingFinalComponent);
    }
    validate_absolute(path)?;

    let mut current = cache.iget(ROOT_INO)?;
    let mut cursor = 0;
    let mut component = next_component(path, &mut cursor)?.ok_or(FsError::MissingFinalComponent)?;

    loop {
        let mut lookahead = cursor;
        match next_component(path, &mut lookahead)? {
            None => {
                {
                    let parent = current.lock()?;
                    if parent.type_ != T_DIR {
                        return Err(FsError::NotDirectory);
                    }
                }
                return Ok(ParentLookup {
                    parent: current,
                    name: component,
                });
            }
            Some(next_component) => {
                let next = {
                    let directory = current.lock()?;
                    lookup_dir(&directory, component)?
                        .ok_or(FsError::NotFound)?
                        .inode
                };
                current = next;
                component = next_component;
                cursor = lookahead;
            }
        }
    }
}

/// パスが `/` から始まる絶対パスであることを確認する。
/// 相対パスは現在未対応のため `RelativePathUnsupported` を返す。
fn validate_absolute(path: &[u8]) -> Result<(), FsError> {
    if path.first() != Some(&b'/') {
        return Err(FsError::RelativePathUnsupported);
    }
    Ok(())
}

const _: () = assert!(core::mem::size_of::<DirEntry>() == DIRENT_SIZE);

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use spin::Mutex;

    use super::*;
    use crate::fs::{
        bcache::BufferCache,
        block::{BLOCK_SIZE, BlockError},
        layout::{DiskInode, NDIRECT, SuperBlock, T_FILE, inode_block, inode_index_in_block},
    };

    const BLOCKS: usize = 16;
    const BUFFERS: usize = 8;

    struct TestDevice {
        blocks: Mutex<[[u8; BLOCK_SIZE]; BLOCKS]>,
        reads: AtomicUsize,
    }

    impl TestDevice {
        fn new() -> Self {
            Self {
                blocks: Mutex::new([[0; BLOCK_SIZE]; BLOCKS]),
                reads: AtomicUsize::new(0),
            }
        }

        fn put_inode(&self, inum: u32, inode: DiskInode) {
            let start = inode_index_in_block(inum) * DiskInode::ENCODED_SIZE;
            let end = start + DiskInode::ENCODED_SIZE;
            assert!(
                inode.encode_into(&mut self.blocks.lock()[inode_block(inum) as usize][start..end])
            );
        }

        fn put_block(&self, block_no: u32, bytes: &[u8]) {
            let mut blocks = self.blocks.lock();
            blocks[block_no as usize][..bytes.len()].copy_from_slice(bytes);
        }
    }

    impl BlockDevice for TestDevice {
        fn num_blocks(&self) -> u64 {
            BLOCKS as u64
        }

        fn read_block(&self, block_no: u64, dst: &mut [u8; BLOCK_SIZE]) -> Result<(), BlockError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let blocks = self.blocks.lock();
            dst.copy_from_slice(
                blocks
                    .get(block_no as usize)
                    .ok_or(BlockError::OutOfRange)?,
            );
            Ok(())
        }

        fn write_block(&self, block_no: u64, src: &[u8; BLOCK_SIZE]) -> Result<(), BlockError> {
            let mut blocks = self.blocks.lock();
            blocks
                .get_mut(block_no as usize)
                .ok_or(BlockError::OutOfRange)?
                .copy_from_slice(src);
            Ok(())
        }
    }

    fn superblock() -> SuperBlock {
        SuperBlock {
            size: BLOCKS as u32,
            nblocks: 8,
            ninodes: 8,
            nlog: 0,
        }
    }

    fn inode(type_: u16, size: usize, block: u32) -> DiskInode {
        let mut addrs = [0; NDIRECT + 3];
        addrs[0] = block;
        DiskInode {
            type_,
            major: 0,
            minor: 0,
            nlink: 1,
            size: size as u32,
            addrs,
        }
    }

    fn put_entry(bytes: &mut [u8], index: usize, inum: u16, name: &[u8]) {
        assert!(name.len() <= DIRSIZ);
        let start = index * DIRENT_SIZE;
        bytes[start..start + 2].copy_from_slice(&inum.to_le_bytes());
        bytes[start + 2..start + 2 + name.len()].copy_from_slice(name);
    }

    fn populated_device() -> TestDevice {
        let device = TestDevice::new();
        let mut root = [0u8; DIRENT_SIZE * 5];
        put_entry(&mut root, 0, 1, b".");
        put_entry(&mut root, 1, 1, b"..");
        put_entry(&mut root, 2, 2, b"file");
        put_entry(&mut root, 3, 0, b"unused");
        put_entry(&mut root, 4, 3, b"dir");
        let mut dir = [0u8; DIRENT_SIZE * 3];
        put_entry(&mut dir, 0, 3, b".");
        put_entry(&mut dir, 1, 1, b"..");
        put_entry(&mut dir, 2, 4, b"inner");

        device.put_block(10, &root);
        device.put_block(11, &dir);
        device.put_inode(1, inode(T_DIR, root.len(), 10));
        device.put_inode(2, inode(T_FILE, 0, 0));
        device.put_inode(3, inode(T_DIR, dir.len(), 11));
        device.put_inode(4, inode(T_FILE, 0, 0));
        device
    }

    fn collect_components<'a>(path: &'a [u8], out: &mut [&'a [u8]]) -> Result<usize, FsError> {
        let mut cursor = 0;
        let mut count = 0;
        while let Some(component) = next_component(path, &mut cursor)? {
            out[count] = component;
            count += 1;
        }
        Ok(count)
    }

    #[test_case]
    fn fixed_width_names_compare_as_bytes() {
        let mut nul_terminated = [0u8; DIRSIZ];
        nul_terminated[..4].copy_from_slice(b"init");
        let exact = *b"abcdefghijklmn";

        assert_eq!(name_eq(&nul_terminated, b"init"), Ok(true));
        assert_eq!(name_eq(&nul_terminated, b"ini"), Ok(false));
        assert_eq!(name_eq(&exact, b"abcdefghijklmn"), Ok(true));
        assert_eq!(name_eq(&exact, b"abcdefghijklm"), Ok(false));
        assert_eq!(
            name_eq(&exact, b"abcdefghijklmno"),
            Err(FsError::NameTooLong)
        );
    }

    #[test_case]
    fn parser_normalizes_slashes_without_utf8_conversion() {
        let mut components = [&b""[..]; 3];
        assert_eq!(collect_components(b"/", &mut components), Ok(0));
        assert_eq!(collect_components(b"", &mut components), Ok(0));
        assert_eq!(collect_components(b"/etc/init", &mut components), Ok(2));
        assert_eq!(&components[..2], &[&b"etc"[..], &b"init"[..]]);
        assert_eq!(collect_components(b"///etc//init/", &mut components), Ok(2));
        assert_eq!(&components[..2], &[&b"etc"[..], &b"init"[..]]);
        assert_eq!(collect_components(b"relative/path", &mut components), Ok(2));
        assert_eq!(collect_components(b"/\xff", &mut components), Ok(1));
        assert_eq!(components[0], b"\xff");
        assert_eq!(
            collect_components(b"/abcdefghijklmno", &mut components),
            Err(FsError::NameTooLong)
        );
    }

    #[test_case]
    fn directory_lookup_finds_entries_and_rejects_invalid_inputs() {
        let device = populated_device();
        let buffers = BufferCache::<_, BUFFERS>::new(device);
        let cache = InodeCache::<_, BUFFERS, 8>::new(&buffers, superblock());
        let root_ref = cache.iget(ROOT_INO).expect("root");
        let root = root_ref.lock().expect("lock root");

        let found = lookup_dir(&root, b"file")
            .expect("lookup")
            .expect("file exists");
        assert_eq!(found.inode.inum(), 2);
        assert_eq!(found.offset, (DIRENT_SIZE * 2) as u32);
        assert!(
            lookup_dir(&root, b"unused")
                .expect("unused lookup")
                .is_none()
        );
        assert!(
            lookup_dir(&root, b"missing")
                .expect("missing lookup")
                .is_none()
        );
        drop(root);

        let file_ref = cache.iget(2).expect("file");
        let file = file_ref.lock().expect("lock file");
        assert!(matches!(
            lookup_dir(&file, b"x"),
            Err(FsError::NotDirectory)
        ));
    }

    #[test_case]
    fn directory_lookup_detects_misalignment_and_bad_inode_numbers() {
        let device = populated_device();
        device.put_inode(5, inode(T_DIR, 1, 12));
        let mut invalid = [0u8; DIRENT_SIZE];
        put_entry(&mut invalid, 0, 8, b"bad");
        device.put_block(13, &invalid);
        device.put_inode(6, inode(T_DIR, DIRENT_SIZE, 13));
        let buffers = BufferCache::<_, BUFFERS>::new(device);
        let cache = InodeCache::<_, BUFFERS, 8>::new(&buffers, superblock());

        let malformed_ref = cache.iget(5).expect("malformed");
        let malformed = malformed_ref.lock().expect("lock malformed");
        assert!(matches!(
            lookup_dir(&malformed, b"anything"),
            Err(FsError::MisalignedDirectorySize)
        ));
        drop(malformed);

        let invalid_ref = cache.iget(6).expect("invalid directory");
        let invalid = invalid_ref.lock().expect("lock invalid directory");
        assert!(matches!(
            lookup_dir(&invalid, b"other"),
            Err(FsError::InvalidInodeNumber)
        ));
    }

    #[test_case]
    fn namei_resolves_absolute_paths_dot_and_dotdot() {
        let device = populated_device();
        let buffers = BufferCache::<_, BUFFERS>::new(device);
        let cache = InodeCache::<_, BUFFERS, 8>::new(&buffers, superblock());

        assert_eq!(namei(&cache, b"/").expect("root").inum(), 1);
        assert_eq!(namei(&cache, b"/file").expect("file").inum(), 2);
        assert_eq!(namei(&cache, b"///dir//inner/").expect("inner").inum(), 4);
        assert_eq!(namei(&cache, b"/./file").expect("dot").inum(), 2);
        assert_eq!(namei(&cache, b"/dir/..").expect("dotdot").inum(), 1);
        assert!(matches!(namei(&cache, b"/missing"), Err(FsError::NotFound)));
        assert!(matches!(
            namei(&cache, b"/file/child"),
            Err(FsError::NotDirectory)
        ));
        assert!(matches!(
            namei(&cache, b"relative/path"),
            Err(FsError::RelativePathUnsupported)
        ));
    }

    #[test_case]
    fn namei_parent_returns_unlocked_parent_and_final_slice() {
        let device = populated_device();
        let buffers = BufferCache::<_, BUFFERS>::new(device);
        let cache = InodeCache::<_, BUFFERS, 8>::new(&buffers, superblock());

        let root_parent = namei_parent(&cache, b"/new").expect("root parent");
        assert_eq!(root_parent.parent.inum(), 1);
        assert_eq!(root_parent.name, b"new");

        let nested = namei_parent(&cache, b"///dir//new/").expect("nested parent");
        assert_eq!(nested.parent.inum(), 3);
        assert_eq!(nested.name, b"new");
        assert!(nested.parent.lock().is_ok());

        assert!(matches!(
            namei_parent(&cache, b"/"),
            Err(FsError::MissingFinalComponent)
        ));
        assert!(matches!(
            namei_parent(&cache, b""),
            Err(FsError::MissingFinalComponent)
        ));
        assert!(matches!(
            namei_parent(&cache, b"relative"),
            Err(FsError::RelativePathUnsupported)
        ));
        assert!(matches!(
            namei_parent(&cache, b"/missing/child"),
            Err(FsError::NotFound)
        ));
        assert!(matches!(
            namei_parent(&cache, b"/file/child"),
            Err(FsError::NotDirectory)
        ));
    }

    #[test_case]
    fn failed_traversals_release_inode_cache_references() {
        let device = populated_device();
        let buffers = BufferCache::<_, BUFFERS>::new(device);
        let cache = InodeCache::<_, BUFFERS, 2>::new(&buffers, superblock());

        for _ in 0..4 {
            assert!(matches!(
                namei(&cache, b"/dir/missing"),
                Err(FsError::NotFound)
            ));
        }
        let first = cache.iget(1).expect("first slot remains available");
        let second = cache.iget(2).expect("second slot remains available");
        assert!(matches!(cache.iget(3), Err(FsError::NoFreeInode)));
        drop((first, second));
    }
}
