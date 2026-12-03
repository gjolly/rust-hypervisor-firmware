// SPDX-License-Identifier: Apache-2.0
// Copyright © 2019 Intel Corporation

use core::{mem::size_of, ops::ControlFlow};

use crate::block::{Error as BlockError, SectorBuf, SectorRead};

#[repr(C, packed)]
/// GPT header
struct Header {
    signature: u64,
    _revision: u32,
    _header_size: u32,
    _header_crc: u32,
    _reserved: u32,
    _current_lba: u64,
    _backup_lba: u64,
    first_usable_lba: u64,
    _last_usable_lba: u64,
    _disk_guid: [u8; 16],
    first_part_lba: u64,
    part_count: u32,
    part_entry_size: u32,
    _part_crc: u32,
}

#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct PartitionEntry {
    pub type_guid: [u8; 16],
    pub guid: [u8; 16],
    pub first_lba: u64,
    pub last_lba: u64,
    _flags: u64,
    _partition_name: [u32; 18],
}

impl PartitionEntry {
    pub fn is_efi_partition(&self) -> bool {
        // GUID is C12A7328-F81F-11D2-BA4B-00A0C93EC93B in mixed-endian
        // 0-3, 4-5, 6-7 are LE, 8-19, and 10-15 are BE
        self.type_guid
            == [
                0x28, 0x73, 0x2a, 0xc1, // LE C12A7328
                0x1f, 0xf8, // LE F81F
                0xd2, 0x11, // LE 11D2
                0xba, 0x4b, // BE BA4B
                0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b, // BE 00A0C93EC93B
            ]
    }

    fn is_xbootldr_partition(&self) -> bool {
        // bc13c2ff-59e6-4262-a352-b275fd6f7172 in GPT byte order.
        self.type_guid
            == [
                0xff, 0xc2, 0x13, 0xbc, 0xe6, 0x59, 0x62, 0x42, 0xa3, 0x52, 0xb2, 0x75, 0xfd, 0x6f,
                0x71, 0x72,
            ]
    }
}

#[derive(Debug)]
pub enum Error {
    #[allow(dead_code)]
    Block(BlockError),
    HeaderNotFound,
    ViolatesSpecification,
    NoEFIPartition,
}

fn visit_partitions(
    r: &dyn SectorRead,
    mut visit: impl FnMut(&PartitionEntry) -> ControlFlow<()>,
) -> Result<(), Error> {
    let mut data = SectorBuf::new();
    match r.read(1, data.as_mut_bytes()) {
        Ok(_) => {}
        Err(e) => return Err(Error::Block(e)),
    };

    // Safe as sizeof header is less than 512 bytes (size of data)
    let h = unsafe { &*(data.as_bytes().as_ptr() as *const Header) };

    // GPT magic constant
    if h.signature != 0x5452_4150_2049_4645u64 {
        return Err(Error::HeaderNotFound);
    }

    let first_part_lba = h.first_part_lba;
    let entries_per_sector = (SectorBuf::len() / size_of::<PartitionEntry>()) as u32;
    let mut remaining = h.part_count;
    let sectors = u64::from(remaining.div_ceil(entries_per_sector));
    if h.first_usable_lba < 34
        || h.part_entry_size as usize != size_of::<PartitionEntry>()
        || first_part_lba < 2
        || sectors > h.first_usable_lba.saturating_sub(first_part_lba)
    {
        return Err(Error::ViolatesSpecification);
    }

    for lba in first_part_lba..first_part_lba + sectors {
        match r.read(lba, data.as_mut_bytes()) {
            Ok(_) => {}
            Err(e) => return Err(Error::Block(e)),
        }

        // Each packed entry fits in the sector.
        let count = remaining.min(entries_per_sector);
        let parts = unsafe {
            core::slice::from_raw_parts(
                data.as_bytes().as_ptr().cast::<PartitionEntry>(),
                count as usize,
            )
        };

        for p in parts {
            if p.guid != [0; 16] && visit(p).is_break() {
                return Ok(());
            }
        }
        remaining -= count;
    }

    Ok(())
}

pub fn get_partitions(r: &dyn SectorRead, parts_out: &mut [PartitionEntry]) -> Result<u32, Error> {
    let mut count = 0;
    visit_partitions(r, |part| {
        let Some(slot) = parts_out.get_mut(count) else {
            return ControlFlow::Break(());
        };
        *slot = *part;
        count += 1;
        ControlFlow::Continue(())
    })?;
    Ok(count as u32)
}

pub struct BootPartitions {
    pub esp: (u64, u64),
    #[allow(dead_code)]
    pub xbootldr: Option<(u64, u64)>,
}

pub fn find_boot_partitions(r: &dyn SectorRead, capacity: u64) -> Result<BootPartitions, Error> {
    let mut esp = None;
    let mut xbootldr = None;
    visit_partitions(r, |part| {
        if part.first_lba <= part.last_lba && part.last_lba < capacity {
            let range = (part.first_lba, part.last_lba);
            if part.is_efi_partition() && esp.is_none() {
                esp = Some(range);
            } else if part.is_xbootldr_partition() && xbootldr.is_none() {
                xbootldr = Some(range);
            }
        }
        if esp.is_some() && xbootldr.is_some() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })?;

    Ok(BootPartitions {
        esp: esp.ok_or(Error::NoEFIPartition)?,
        xbootldr,
    })
}

#[cfg(test)]
pub fn find_efi_partition(r: &dyn SectorRead) -> Result<(u64, u64), Error> {
    Ok(find_boot_partitions(r, u64::MAX)?.esp)
}

#[cfg(test)]
pub mod tests {
    use std::cell::RefCell;
    use std::env;
    use std::fs;
    use std::fs::File;
    use std::fs::Metadata;
    use std::io::Read;
    use std::io::Seek;
    use std::io::SeekFrom;
    use std::path::{Path, PathBuf};

    use crate::block;
    use crate::block::{SectorBuf, SectorRead};

    pub struct FakeDisk {
        file: RefCell<File>,
        metadata: Metadata,
    }

    impl FakeDisk {
        pub fn new<P: AsRef<Path>>(path: &P) -> FakeDisk {
            let file = File::open(path).expect("missing disk image");
            let metadata = fs::metadata(path).expect("error getting file metadata");
            FakeDisk {
                file: RefCell::new(file),
                metadata,
            }
        }

        pub fn len(&self) -> u64 {
            self.metadata.len()
        }
    }

    impl SectorRead for FakeDisk {
        fn read(&self, sector: u64, data: &mut [u8]) -> Result<(), block::Error> {
            let mut file = self.file.borrow_mut();
            match file.seek(SeekFrom::Start(sector * SectorBuf::len() as u64)) {
                Ok(_) => {}
                Err(_) => return Err(block::Error::BlockIO),
            }
            match file.read(data) {
                Ok(_) => {}
                Err(_) => return Err(block::Error::BlockIO),
            }
            Ok(())
        }
    }

    pub fn clear_disk_path() -> PathBuf {
        let mut disk_path = dirs::home_dir().unwrap();
        disk_path.push("workloads");
        disk_path.push("clear-28660-kvm.img");

        disk_path
    }

    #[test]
    fn test_find_efi_partition() {
        let d = FakeDisk::new(&clear_disk_path());

        match super::find_efi_partition(&d) {
            Ok((start, end)) => {
                assert_eq!(start, 2048);
                assert_eq!(end, 1_048_575);
            }
            Err(e) => panic!("{e:?}"),
        }
    }
}
