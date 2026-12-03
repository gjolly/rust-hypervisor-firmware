// SPDX-License-Identifier: Apache-2.0

use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr::null_mut,
};

use tempfile::TempDir;

use super::{prepare_boot, Boot};
use crate::{
    block::SectorBuf,
    bootinfo::{EntryType, Info, MemoryEntry},
    efi::EFI_BOOT_PATH,
    ext4, fat,
    layout::MemoryDescriptor,
    part::{self, tests::FakeDisk},
};

const SECTOR_SIZE: u64 = SectorBuf::len() as u64;
const ESP_START: u64 = 2048;
const PARTITION_SECTORS: u64 = 16384;
const XBOOTLDR_START: u64 = ESP_START + PARTITION_SECTORS;
const SETUP_SIZE: usize = 5 * SectorBuf::len();
const KERNEL_SIZE: usize = 12317;
const INITRD_SIZE: usize = 768 * 1024 + 31;
const ESP_EFI: &[u8] = b"ESP EFI executable";
const ENTRY: &[u8] = b"title Ubuntu fixture\nlinux vmlinuz\ninitrd /initrd.img\n";

fn bzimage(byte: u8) -> Vec<u8> {
    let mut image = vec![0; SETUP_SIZE];
    image[0x1fe..0x200].copy_from_slice(&0xaa55u16.to_le_bytes());
    image[0x202..0x206].copy_from_slice(b"HdrS");
    image[0x206..0x208].copy_from_slice(&0x205u16.to_le_bytes());
    image[0x22c..0x230].copy_from_slice(&0x7fff_ffffu32.to_le_bytes());
    image[0x234] = 1; // relocatable_kernel
    image.resize(SETUP_SIZE + KERNEL_SIZE, byte);
    image
}

fn run(command: &mut Command) {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("cannot run {command:?}: {error}"));
    assert!(
        output.status.success(),
        "{command:?} failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn make_partition(
    dir: &Path,
    name: &str,
    files: &[(&str, &[u8])],
    links: &[(&str, &str)],
    ext4: bool,
) -> PathBuf {
    let tree = dir.join(name);
    fs::create_dir(&tree).unwrap();
    for (name, data) in files {
        let path = tree.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
    for (name, target) in links {
        let path = tree.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(target, path).unwrap();
    }
    let image = dir.join(format!("{name}.img"));
    File::create(&image)
        .unwrap()
        .set_len(PARTITION_SECTORS * SECTOR_SIZE)
        .unwrap();
    if ext4 {
        run(Command::new("mkfs.ext4")
            .args(["-q", "-F", "-b", "4096", "-d"])
            .arg(&tree)
            .arg(&image));
    } else {
        run(Command::new("mkfs.vfat").args(["-F", "12"]).arg(&image));
        if !files.is_empty() {
            let paths = fs::read_dir(tree)
                .unwrap()
                .map(|entry| entry.unwrap().path());
            run(Command::new("mcopy")
                .args(["-s", "-i"])
                .arg(&image)
                .args(paths)
                .arg("::"));
        }
    }
    image
}

struct Disk {
    _dir: TempDir,
    path: PathBuf,
}

impl Disk {
    fn new(esp_files: &[(&str, &[u8])], xboot_files: Option<&[(&str, &[u8])]>) -> Self {
        Self::with_xbootldr_links(esp_files, xboot_files, &[])
    }

    fn with_xbootldr_links(
        esp_files: &[(&str, &[u8])],
        xboot_files: Option<&[(&str, &[u8])]>,
        links: &[(&str, &str)],
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        let mut disk = File::create(&path).unwrap();
        disk.set_len((XBOOTLDR_START + PARTITION_SECTORS + 2048) * SECTOR_SIZE)
            .unwrap();

        let mut sfdisk = Command::new("sfdisk")
            .args(["--quiet"])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .expect("sfdisk is required to build the GPT test fixture");
        let mut layout = sfdisk.stdin.take().unwrap();
        writeln!(
            layout,
            "label: gpt\nstart={ESP_START}, size={PARTITION_SECTORS}, type=U"
        )
        .unwrap();
        if xboot_files.is_some() {
            writeln!(
                layout,
                "start={XBOOTLDR_START}, size={PARTITION_SECTORS}, type=bc13c2ff-59e6-4262-a352-b275fd6f7172"
            )
            .unwrap();
        }
        drop(layout);
        assert!(sfdisk.wait().unwrap().success());

        let esp = make_partition(dir.path(), "esp", esp_files, &[], false);
        disk.seek(SeekFrom::Start(ESP_START * SECTOR_SIZE)).unwrap();
        io::copy(&mut File::open(esp).unwrap(), &mut disk).unwrap();
        if let Some(files) = xboot_files {
            let boot = make_partition(dir.path(), "xbootldr", files, links, true);
            disk.seek(SeekFrom::Start(XBOOTLDR_START * SECTOR_SIZE))
                .unwrap();
            io::copy(&mut File::open(boot).unwrap(), &mut disk).unwrap();
        }
        Self { _dir: dir, path }
    }

    fn reader(&self) -> FakeDisk {
        FakeDisk::new(&self.path)
    }

    fn set_ext4_incompat(&self, flag: u32) {
        let mut disk = File::options()
            .read(true)
            .write(true)
            .open(&self.path)
            .unwrap();
        let offset = XBOOTLDR_START * SECTOR_SIZE + 1024 + 0x60;
        disk.seek(SeekFrom::Start(offset)).unwrap();
        let mut flags = [0; 4];
        disk.read_exact(&mut flags).unwrap();
        disk.seek(SeekFrom::Start(offset)).unwrap();
        disk.write_all(&(u32::from_le_bytes(flags) | flag).to_le_bytes())
            .unwrap();
    }
}

struct TestMemory {
    kernel: Vec<u8>,
    map: *mut libc::c_void,
    initrd: u64,
}

impl TestMemory {
    const ALIGNMENT: u64 = 2 * 1024 * 1024;
    const MAP_SIZE: usize = Self::ALIGNMENT as usize + INITRD_SIZE;

    fn new() -> Self {
        // The bzImage loader places the initrd below its 32-bit address limit
        // at a 2 MiB-aligned address. Reserve an anonymous host mapping there.
        let map = unsafe {
            libc::mmap(
                null_mut(),
                Self::MAP_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_32BIT,
                -1,
                0,
            )
        };
        assert_ne!(map, libc::MAP_FAILED);
        Self {
            kernel: vec![0; KERNEL_SIZE],
            map,
            initrd: (map as u64).next_multiple_of(Self::ALIGNMENT),
        }
    }

    fn initrd(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.initrd as *const u8, INITRD_SIZE) }
    }
}

impl Drop for TestMemory {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.map, Self::MAP_SIZE) };
    }
}

struct TestBootInfo {
    kernel: u64,
    initrd: u64,
}

impl Info for TestBootInfo {
    fn name(&self) -> &str {
        "loader disk test"
    }

    fn cmdline(&self) -> &[u8] {
        &[]
    }

    fn num_entries(&self) -> usize {
        1
    }

    fn entry(&self, _: usize) -> MemoryEntry {
        MemoryEntry {
            addr: self.initrd,
            size: INITRD_SIZE as u64,
            entry_type: EntryType::Ram,
        }
    }

    fn kernel_load_addr(&self) -> u64 {
        self.kernel
    }

    fn memory_layout(&self) -> &'static [MemoryDescriptor] {
        &[]
    }
}

fn check_boot(disk: &Disk, expected_linux: Option<(u8, u8)>) {
    let disk = disk.reader();
    let partitions = part::find_boot_partitions(&disk, disk.len() / SECTOR_SIZE).unwrap();
    assert_eq!(partitions.esp, (ESP_START, XBOOTLDR_START - 1));
    let mut esp = fat::Filesystem::new(&disk, partitions.esp.0, partitions.esp.1);
    esp.init().unwrap();

    let mut memory = TestMemory::new();
    let info = TestBootInfo {
        kernel: memory.kernel.as_mut_ptr() as u64,
        initrd: memory.initrd,
    };
    let boot = prepare_boot(&disk, partitions.xbootldr, &esp, &info).unwrap();
    if let Some((kernel, initrd)) = expected_linux {
        assert!(matches!(boot, Boot::Linux(_)));
        assert!(memory.kernel.iter().all(|&byte| byte == kernel));
        assert!(memory.initrd().iter().all(|&byte| byte == initrd));
    } else {
        let Boot::Efi(mut file) = boot else {
            panic!("expected EFI fallback");
        };
        let mut sector = SectorBuf::new();
        let len = fat::Read::read(&mut file, sector.as_mut_bytes()).unwrap() as usize;
        assert_eq!(&sector.as_bytes()[..len], ESP_EFI);
    }
}

#[test]
fn ext4_xbootldr_precedes_fat_esp_without_loader_conf() {
    let disk = Disk::new(
        &[
            ("loader/entries/esp.conf", ENTRY),
            ("vmlinuz", &bzimage(1)),
            ("initrd.img", &vec![2; INITRD_SIZE]),
        ],
        Some(&[
            ("loader/entries/ubuntu.conf", ENTRY),
            ("vmlinuz", &bzimage(3)),
            ("initrd.img", &vec![4; INITRD_SIZE]),
        ]),
    );
    check_boot(&disk, Some((3, 4)));
}

#[test]
fn ext4_kernel_and_initrd_symlinks_resolve_on_xbootldr() {
    let disk = Disk::with_xbootldr_links(
        &[
            ("vmlinuz-version", &bzimage(1)),
            ("initrd.img-version", &vec![2; INITRD_SIZE]),
        ],
        Some(&[
            ("loader/entries/ubuntu.conf", ENTRY),
            ("vmlinuz-version", &bzimage(3)),
            ("initrd.img-version", &vec![4; INITRD_SIZE]),
        ]),
        &[
            ("vmlinuz", "vmlinuz-version"),
            ("initrd.img", "/initrd.img-version"),
        ],
    );
    check_boot(&disk, Some((3, 4)));
}

#[test]
fn broken_and_looping_ext4_symlinks_fall_back_to_efi() {
    let efi = EFI_BOOT_PATH.trim_start_matches('\\').replace('\\', "/");
    for target in ["/missing-kernel", "vmlinuz"] {
        let disk = Disk::with_xbootldr_links(
            &[(&efi, ESP_EFI), ("missing-kernel", &bzimage(5))],
            Some(&[
                ("loader/entries/ubuntu.conf", ENTRY),
                ("initrd.img", &vec![6; INITRD_SIZE]),
            ]),
            &[("vmlinuz", target)],
        );
        check_boot(&disk, None);
    }
}

#[test]
fn ext4_entry_symlinks_are_skipped() {
    let efi = EFI_BOOT_PATH.trim_start_matches('\\').replace('\\', "/");
    let disk = Disk::with_xbootldr_links(
        &[(&efi, ESP_EFI)],
        Some(&[
            ("ubuntu.conf", ENTRY),
            ("vmlinuz", &bzimage(7)),
            ("initrd.img", &vec![8; INITRD_SIZE]),
        ]),
        &[("loader/entries/ubuntu.conf", "/ubuntu.conf")],
    );
    check_boot(&disk, None);
}

#[test]
fn fat_esp_boots_with_a_default_pattern() {
    let disk = Disk::new(
        &[
            ("loader/loader.conf", b"default esp-*\n"),
            ("loader/entries/other.conf", b"linux /missing\n"),
            ("loader/entries/esp-kernel.conf", ENTRY),
            ("vmlinuz", &bzimage(5)),
            ("initrd.img", &vec![6; INITRD_SIZE]),
        ],
        None,
    );
    check_boot(&disk, Some((5, 6)));
}

#[test]
fn esp_default_pattern_can_select_an_esp_entry_over_xbootldr() {
    let disk = Disk::new(
        &[
            ("loader/loader.conf", b"default esp.conf\n"),
            ("loader/entries/esp.conf", ENTRY),
            ("vmlinuz", &bzimage(11)),
            ("initrd.img", &vec![12; INITRD_SIZE]),
        ],
        Some(&[
            ("loader/entries/ubuntu.conf", ENTRY),
            ("vmlinuz", &bzimage(13)),
            ("initrd.img", &vec![14; INITRD_SIZE]),
        ]),
    );
    check_boot(&disk, Some((11, 12)));
}

#[test]
fn missing_artifacts_do_not_resolve_on_the_esp() {
    let efi = EFI_BOOT_PATH.trim_start_matches('\\').replace('\\', "/");
    let kernel = bzimage(7);
    let initrd = vec![8; INITRD_SIZE];
    for local_artifact in [
        ("vmlinuz", kernel.as_slice()),
        ("initrd.img", initrd.as_slice()),
    ] {
        let disk = Disk::new(
            &[
                (&efi, ESP_EFI),
                ("vmlinuz", &kernel),
                ("initrd.img", &initrd),
            ],
            Some(&[("loader/entries/ubuntu.conf", ENTRY), local_artifact]),
        );
        check_boot(&disk, None);
    }
}

#[test]
fn ext4_requiring_recovery_falls_back_to_the_esp_entry() {
    let disk = Disk::new(
        &[
            ("loader/entries/esp.conf", ENTRY),
            ("vmlinuz", &bzimage(9)),
            ("initrd.img", &vec![10; INITRD_SIZE]),
        ],
        Some(&[("loader/entries/ubuntu.conf", ENTRY)]),
    );
    disk.set_ext4_incompat(0x4); // needs journal recovery
    assert!(matches!(
        ext4::Filesystem::probe(
            &disk.reader(),
            (XBOOTLDR_START, XBOOTLDR_START + PARTITION_SECTORS - 1)
        ),
        Err(ext4::Error::NeedsRecovery)
    ));
    check_boot(&disk, Some((9, 10)));
}

#[test]
fn unsupported_ext4_falls_back_to_the_esp_executable() {
    let efi = EFI_BOOT_PATH.trim_start_matches('\\').replace('\\', "/");
    let disk = Disk::new(
        &[(&efi, ESP_EFI)],
        Some(&[("loader/entries/ubuntu.conf", ENTRY)]),
    );
    disk.set_ext4_incompat(0x8000); // inline data
    assert!(matches!(
        ext4::Filesystem::probe(
            &disk.reader(),
            (XBOOTLDR_START, XBOOTLDR_START + PARTITION_SECTORS - 1)
        ),
        Err(ext4::Error::Filesystem(ext4_view::Ext4Error::Incompatible(
            _
        )))
    ));
    check_boot(&disk, None);
}
