// SPDX-License-Identifier: Apache-2.0

use alloc::boxed::Box;
use core::{fmt, marker::PhantomData};

use ext4_view::{Ext4, Ext4Error, Ext4Read, IncompatibleFeatures};

use crate::block::{self, SectorBuf, SectorRead};

const MAX_BLOCK_GROUPS: u64 = 4096;

#[derive(Debug)]
#[allow(dead_code)]
pub enum Error {
    Read(ReadError),
    Filesystem(Ext4Error),
    NeedsRecovery,
    UnsupportedGeometry,
    Symlink,
}

impl From<Ext4Error> for Error {
    fn from(error: Ext4Error) -> Self {
        Self::Filesystem(error)
    }
}

#[derive(Debug)]
#[allow(dead_code)]
pub enum ReadError {
    OutsidePartition,
    Block(block::Error),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl core::error::Error for ReadError {}

struct PartitionReader {
    device: *const dyn SectorRead,
    start: u64,
    size: u64,
}

impl PartitionReader {
    fn read_bytes(&self, offset: u64, mut dst: &mut [u8]) -> Result<(), ReadError> {
        if dst.len() as u64 > self.size.saturating_sub(offset) || offset > self.size {
            return Err(ReadError::OutsidePartition);
        }

        let sector_size = SectorBuf::len() as u64;
        let mut relative_sector = offset / sector_size;
        let mut skip = (offset % sector_size) as usize;
        let mut buf = SectorBuf::new();
        // The adapter and all the ext4-view handles that can reach it are
        // private to the lifetime-bound Filesystem and File wrappers below.
        let device = unsafe { &*self.device };
        while !dst.is_empty() {
            let sector = self.start + relative_sector;
            if skip == 0 && dst.len() >= SectorBuf::len() {
                let (head, tail) = dst.split_at_mut(SectorBuf::len());
                device.read(sector, head).map_err(ReadError::Block)?;
                dst = tail;
            } else {
                device
                    .read(sector, buf.as_mut_bytes())
                    .map_err(ReadError::Block)?;
                let src = &buf.as_bytes()[skip..];
                let (head, tail) = dst.split_at_mut(src.len().min(dst.len()));
                head.copy_from_slice(&src[..head.len()]);
                dst = tail;
                skip = 0;
            }
            relative_sector += 1;
        }
        Ok(())
    }
}

impl Ext4Read for PartitionReader {
    fn read(
        &mut self,
        start_byte: u64,
        dst: &mut [u8],
    ) -> Result<(), Box<dyn core::error::Error + Send + Sync>> {
        Ok(self.read_bytes(start_byte, dst)?)
    }
}

pub struct Filesystem<'a> {
    inner: Ext4,
    _device: PhantomData<&'a dyn SectorRead>,
}

pub enum Symlinks {
    Reject,
    Follow,
}

impl<'a> Filesystem<'a> {
    pub fn probe(
        device: &'a dyn SectorRead,
        (start, end): (u64, u64),
    ) -> Result<Option<Self>, Error> {
        let size = end
            .checked_sub(start)
            .and_then(|n| n.checked_add(1))
            .and_then(|n| n.checked_mul(SectorBuf::len() as u64))
            .ok_or(Error::Read(ReadError::OutsidePartition))?;
        // Ext4::load requires an owned 'static reader. Erase only the raw
        // pointer's lifetime. Neither Ext4 nor its owning handles escape
        // without a wrapper that borrows the device for at least as long.
        let device = unsafe {
            core::mem::transmute::<*const (dyn SectorRead + 'a), *const dyn SectorRead>(device)
        };
        let reader = PartitionReader {
            device,
            start,
            size,
        };

        let mut sb = [0; 1024];
        reader.read_bytes(1024, &mut sb).map_err(Error::Read)?;
        if sb[0x38..0x3a] != [0x53, 0xef] {
            return Ok(None);
        }
        check_superblock(&sb, size)?;

        Ok(Some(Self {
            inner: Ext4::load(Box::new(reader))?,
            _device: PhantomData,
        }))
    }

    fn check_path(&self, path: &str) -> Result<(), Error> {
        // Check each component before ext4-view can follow a symlink.
        for end in path
            .match_indices('/')
            .skip(1)
            .map(|(i, _)| i)
            .chain(core::iter::once(path.len()))
        {
            if self.inner.symlink_metadata(&path[..end])?.is_symlink() {
                return Err(Error::Symlink);
            }
        }
        Ok(())
    }

    pub fn open(&self, path: &str, symlinks: Symlinks) -> Result<File<'_>, Error> {
        if matches!(symlinks, Symlinks::Reject) {
            self.check_path(path)?;
        }
        Ok(File {
            inner: self.inner.open(path)?,
            _device: PhantomData,
        })
    }

    pub fn visit_files(
        &self,
        path: &str,
        mut visit: impl FnMut(&str) -> bool,
    ) -> Result<(), Error> {
        self.check_path(path)?;
        for entry in self.inner.read_dir(path)? {
            let entry = entry?;
            if entry.file_type()?.is_regular_file() {
                if let Ok(name) = entry.file_name().as_str() {
                    if visit(name) {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

fn check_superblock(sb: &[u8; 1024], partition_size: u64) -> Result<(), Error> {
    let field = |offset| u32::from_le_bytes(sb[offset..offset + 4].try_into().unwrap());
    let incompatible = IncompatibleFeatures::from_bits_retain(field(0x60));
    let state = u16::from_le_bytes(sb[0x3a..0x3c].try_into().unwrap());
    let orphan_present = field(0x64) & 0x1_0000 != 0;
    if incompatible.contains(IncompatibleFeatures::RECOVERY) || state & 3 != 1 || orphan_present {
        return Err(Error::NeedsRecovery);
    }

    // Bound the block cache and the eagerly allocated group descriptor table
    // before handing the superblock to ext4-view's infallible allocations.
    let log_block_size = field(0x18);
    let blocks = (u64::from(field(0x150)) << 32) | u64::from(field(0x04));
    let blocks_per_group = u64::from(field(0x20));
    if log_block_size > 2
        || blocks > (partition_size >> (10 + log_block_size))
        || blocks.saturating_sub(u64::from(field(0x14))) > blocks_per_group * MAX_BLOCK_GROUPS
    {
        return Err(Error::UnsupportedGeometry);
    }
    Ok(())
}

pub struct File<'a> {
    inner: ext4_view::File,
    _device: PhantomData<&'a dyn SectorRead>,
}

impl File<'_> {
    pub fn len(&self) -> u64 {
        self.inner.metadata().len()
    }

    pub fn seek(&mut self, offset: u32) -> Result<(), Error> {
        Ok(self.inner.seek_to(u64::from(offset))?)
    }

    pub fn read(&mut self, dst: &mut [u8]) -> Result<usize, Error> {
        Ok(self.inner.read_bytes(dst)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_are_bounded_to_the_partition() {
        struct Disk;

        impl SectorRead for Disk {
            fn read(&self, sector: u64, data: &mut [u8]) -> Result<(), block::Error> {
                assert!((5..=6).contains(&sector));
                assert_eq!(data.len(), SectorBuf::len());
                data.fill(sector as u8);
                Ok(())
            }
        }

        let reader = PartitionReader {
            device: &Disk,
            start: 5,
            size: 2 * SectorBuf::len() as u64,
        };
        let mut bytes = [0; 3];
        reader.read_bytes(511, &mut bytes).unwrap();
        assert_eq!(bytes, [5, 6, 6]);
        assert!(matches!(
            reader.read_bytes(1022, &mut bytes),
            Err(ReadError::OutsidePartition)
        ));
        assert!(matches!(
            reader.read_bytes(u64::MAX, &mut bytes),
            Err(ReadError::OutsidePartition)
        ));
    }
}
