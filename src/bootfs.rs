// SPDX-License-Identifier: Apache-2.0

use ext4_view::Ext4Error;

use crate::{
    block::SectorBuf,
    ext4::{self, Symlinks},
    fat::{self, Read},
};

#[derive(Debug)]
#[allow(dead_code)]
pub enum Error {
    Fat(fat::Error),
    Ext4(ext4::Error),
    NotFound,
    InvalidPath,
    FileTooLarge,
    UnexpectedEof,
}

impl From<fat::Error> for Error {
    fn from(error: fat::Error) -> Self {
        match error {
            fat::Error::NotFound => Self::NotFound,
            _ => Self::Fat(error),
        }
    }
}

impl From<ext4::Error> for Error {
    fn from(error: ext4::Error) -> Self {
        match error {
            ext4::Error::Filesystem(Ext4Error::NotFound) => Self::NotFound,
            _ => Self::Ext4(error),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Filesystem<'a> {
    Fat(&'a fat::Filesystem<'a>),
    Ext4(&'a ext4::Filesystem<'a>),
}

impl Filesystem<'_> {
    pub fn open(&self, path: &str, symlinks: Symlinks) -> Result<File<'_>, Error> {
        if !fat::is_absolute_path(path) || path.contains('\0') {
            return Err(Error::InvalidPath);
        }
        match self {
            Self::Fat(fs) => Ok(File::Fat(fs.open(path)?.try_into()?)),
            Self::Ext4(fs) => {
                let file = fs.open(path, symlinks)?;
                let size = u32::try_from(file.len()).map_err(|_| Error::FileTooLarge)?;
                Ok(File::Ext4(file, size))
            }
        }
    }

    pub fn visit_files(
        &self,
        path: &str,
        mut visit: impl FnMut(&str) -> bool,
    ) -> Result<(), Error> {
        match self {
            Self::Fat(fs) => {
                let mut dir: fat::Directory = fs.open(path)?.try_into()?;
                loop {
                    let entry = match dir.next_entry() {
                        Ok(entry) => entry,
                        Err(fat::Error::EndOfFile) => break,
                        Err(error) => return Err(error.into()),
                    };
                    if entry.is_file() {
                        if let Ok(name) = core::str::from_utf8(entry.long_name()) {
                            if visit(name) {
                                break;
                            }
                        }
                    }
                }
                Ok(())
            }
            Self::Ext4(fs) => Ok(fs.visit_files(path, visit)?),
        }
    }
}

// Keep file handles on the stack while streaming.
#[allow(clippy::large_enum_variant)]
pub enum File<'a> {
    Fat(fat::File<'a>),
    Ext4(ext4::File<'a>, u32),
}

impl File<'_> {
    pub fn len(&self) -> u32 {
        match self {
            Self::Fat(file) => file.get_size(),
            Self::Ext4(_, size) => *size,
        }
    }

    pub fn seek(&mut self, offset: u32) -> Result<(), Error> {
        match self {
            Self::Fat(file) => Ok(file.seek(offset)?),
            Self::Ext4(file, _) => Ok(file.seek(offset)?),
        }
    }

    /// Read from a sector-aligned offset. A partial final sector is allowed
    /// when loading a file whose length is not a multiple of the sector size.
    pub fn read_exact(&mut self, mut dst: &mut [u8]) -> Result<(), Error> {
        match self {
            Self::Fat(file) => {
                let mut chunks = dst.chunks_exact_mut(SectorBuf::len());
                for chunk in chunks.by_ref() {
                    if file.read(chunk)? as usize != chunk.len() {
                        return Err(Error::UnexpectedEof);
                    }
                }
                let tail = chunks.into_remainder();
                if !tail.is_empty() {
                    let mut buf = SectorBuf::new();
                    if (file.read(buf.as_mut_bytes())? as usize) < tail.len() {
                        return Err(Error::UnexpectedEof);
                    }
                    tail.copy_from_slice(&buf.as_bytes()[..tail.len()]);
                }
            }
            Self::Ext4(file, _) => {
                while !dst.is_empty() {
                    let read = file.read(dst)?;
                    if read == 0 {
                        return Err(Error::UnexpectedEof);
                    }
                    dst = &mut dst[read..];
                }
            }
        }
        Ok(())
    }
}
