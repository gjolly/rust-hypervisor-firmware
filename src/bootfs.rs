// SPDX-License-Identifier: Apache-2.0

use crate::{block::SectorBuf, fat, fat::Read};

#[derive(Debug)]
#[allow(dead_code)]
pub enum Error {
    Fat(fat::Error),
    NotFound,
    InvalidPath,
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

#[derive(Clone, Copy)]
pub enum Filesystem<'a> {
    Fat(&'a fat::Filesystem<'a>),
}

impl Filesystem<'_> {
    pub fn open(&self, path: &str) -> Result<File<'_>, Error> {
        if !fat::is_absolute_path(path) || path.contains('\0') {
            return Err(Error::InvalidPath);
        }
        match self {
            Self::Fat(fs) => Ok(File::Fat(fs.open(path)?.try_into()?)),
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
        }
    }
}

pub enum File<'a> {
    Fat(fat::File<'a>),
}

impl File<'_> {
    pub fn len(&self) -> u32 {
        match self {
            Self::Fat(file) => file.get_size(),
        }
    }

    pub fn seek(&mut self, offset: u32) -> Result<(), Error> {
        match self {
            Self::Fat(file) => Ok(file.seek(offset)?),
        }
    }

    /// Read from a sector-aligned offset. A partial final sector is allowed
    /// when loading a file whose length is not a multiple of the sector size.
    pub fn read_exact(&mut self, dst: &mut [u8]) -> Result<(), Error> {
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
        }
        Ok(())
    }
}
