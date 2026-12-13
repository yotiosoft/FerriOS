use std::fs;
use std::path::PathBuf;

use ferrios_mkfs::{MkfsBuilder, MkfsConfig};

const FS_BLOCKS: u32 = 1_000;
const FS_INODES: u32 = 200;
const BLOCK_SIZE: u32 = 512;
const DINODE_SIZE: u32 = 64;
const BPB: u32 = BLOCK_SIZE * 8;
const IPB: u32 = BLOCK_SIZE / DINODE_SIZE;

fn main() {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set"));
    let apps_manifest =
        PathBuf::from(std::env::var("USER_APPS_MANIFEST").expect("USER_APPS_MANIFEST not set"));

    let manifest_text = fs::read_to_string(&apps_manifest).expect("failed to read apps manifest");
    let inode_blocks = FS_INODES / IPB + 1;
    let bitmap_blocks = FS_BLOCKS.div_ceil(BPB);
    let mut builder = MkfsBuilder::new(MkfsConfig {
        size: FS_BLOCKS,
        nblocks: FS_BLOCKS - 2 - inode_blocks - bitmap_blocks,
        ninodes: FS_INODES,
        nlog: 0,
    });

    for line in manifest_text.lines().filter(|line| !line.trim().is_empty()) {
        let mut parts = line.splitn(3, '\t');
        let path = parts.next().expect("missing runtime path");
        let _file_stem = parts.next().expect("missing app file stem");
        let elf_src = PathBuf::from(parts.next().expect("missing elf path"));
        println!("cargo:rerun-if-changed={}", elf_src.display());
        let name = path
            .strip_prefix('/')
            .filter(|name| !name.is_empty() && !name.contains('/'))
            .expect("only root-level absolute runtime paths are supported");
        let contents = fs::read(&elf_src).expect("failed to read app ELF");
        builder
            .add_file(name, contents)
            .expect("failed to add app ELF to root filesystem");
    }

    let image = builder
        .build()
        .expect("failed to build root filesystem image");
    fs::write(out_dir.join("rootfs.img"), image).expect("failed to write root filesystem image");

    println!("cargo:rerun-if-env-changed=USER_APPS_MANIFEST");
    println!("cargo:rerun-if-changed={}", apps_manifest.display());
}
