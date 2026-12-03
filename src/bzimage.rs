// SPDX-License-Identifier: Apache-2.0
// Copyright © 2019 Intel Corporation

use crate::{
    block::SectorBuf,
    boot::{Header, Params},
    bootfs::{self, File},
    bootinfo::{EntryType, Info},
    mem::MemoryRegion,
};

#[derive(Debug)]
pub enum Error {
    #[allow(dead_code)]
    File(bootfs::Error),
    NoInitrdMemory,
    MagicMissing,
    NotRelocatable,
    InvalidKernelSize,
    CommandLineTooLong,
}

impl From<bootfs::Error> for Error {
    fn from(e: bootfs::Error) -> Error {
        Error::File(e)
    }
}

#[repr(transparent)]
pub struct Kernel(Params);

impl Kernel {
    pub fn new(info: &dyn Info) -> Self {
        let mut kernel = Self(Params::default());
        kernel.0.acpi_rsdp_addr = info.rsdp_addr().unwrap_or_default();
        kernel.0.set_entries(info);
        kernel
    }

    pub fn load_kernel(&mut self, info: &dyn Info, f: &mut File) -> Result<(), Error> {
        self.0.hdr = Header::from_file(f)?;

        if self.0.hdr.boot_flag != 0xAA55 || self.0.hdr.header != *b"HdrS" {
            return Err(Error::MagicMissing);
        }
        // Check relocatable
        if self.0.hdr.version < 0x205 || self.0.hdr.relocatable_kernel == 0 {
            return Err(Error::NotRelocatable);
        }

        // Skip over the setup sectors
        let setup_sects = match self.0.hdr.setup_sects {
            0 => 4,
            n => n as u32,
        };
        let setup_bytes = (setup_sects + 1) * SectorBuf::len() as u32;
        let remaining_bytes = f
            .len()
            .checked_sub(setup_bytes)
            .filter(|&size| size != 0)
            .ok_or(Error::InvalidKernelSize)?;

        let mut region = MemoryRegion::new(info.kernel_load_addr(), remaining_bytes as u64);
        f.seek(setup_bytes)?;
        f.read_exact(region.as_bytes())?;

        // Fill out "write/modify" fields
        self.0.hdr.type_of_loader = 0xff; // Unknown Loader
        self.0.hdr.code32_start = info.kernel_load_addr() as u32; // Where we load the kernel
        self.0.hdr.cmd_line_ptr = CMDLINE_START as u32; // Where we load the cmdline
        Ok(())
    }

    // Compute the load address for the initial ramdisk
    fn initrd_addr(&self, size: u64) -> Option<u64> {
        let initrd_addr_max = match self.0.hdr.initrd_addr_max {
            0 => 0x37FF_FFFF,
            a => a as u64,
        };

        // Limit to 4GiB identity mapped area
        let initrd_addr_max = u64::min(initrd_addr_max, (4 << 30) - 1);

        let max_start = (initrd_addr_max + 1).checked_sub(size)?;

        // Align address to 2MiB boundary as we use 2 MiB pages
        let max_start = max_start & !((2 << 20) - 1);

        let mut current_addr = None;
        for i in 0..self.0.num_entries() {
            let entry = self.0.entry(i);
            if entry.entry_type != EntryType::Ram {
                continue;
            }

            // Disregard regions beyond the max
            if entry.addr > max_start {
                continue;
            }

            // Disregard regions that are too small
            if size > entry.size {
                continue;
            }

            // Place at the top of the region
            let potential_addr = entry.addr + entry.size - size;

            // Align address to 2MiB boundary as we use 2 MiB pages
            let potential_addr = potential_addr & !((2 << 20) - 1);

            // But clamp to the maximum start
            let potential_addr = u64::min(potential_addr, max_start);

            // Use the higest address we can find
            if let Some(current_addr) = current_addr {
                if current_addr >= potential_addr {
                    continue;
                }
            }
            current_addr = Some(potential_addr)
        }
        current_addr
    }

    pub fn load_initrd(&mut self, f: &mut File) -> Result<(), Error> {
        let size = u64::from(f.len());
        let addr = match self.initrd_addr(size) {
            Some(addr) => addr,
            None => return Err(Error::NoInitrdMemory),
        };

        let mut region = MemoryRegion::new(addr, size);
        f.seek(0)?;
        f.read_exact(region.as_bytes())?;

        // initrd pointer/size
        self.0.hdr.ramdisk_image = addr as u32;
        self.0.hdr.ramdisk_size = size as u32;
        Ok(())
    }

    pub fn set_cmdline(&mut self, firmware: &[u8], entry: &[u8]) -> Result<(), Error> {
        let sources = [firmware, entry];
        let len = sources
            .iter()
            .filter(|source| !source.is_empty())
            .map(|source| source.len() + 1)
            .sum::<usize>();
        if len == 0 {
            self.0.hdr.cmd_line_ptr = 0;
            return Ok(());
        }
        if len >= self.0.hdr.cmdline_size as usize || len >= CMDLINE_MAX_LEN as usize {
            return Err(Error::CommandLineTooLong);
        }
        let mut region = MemoryRegion::new(CMDLINE_START, len as u64 + 1);
        let bytes = region.as_bytes();
        let mut end = 0;
        for source in sources.into_iter().filter(|source| !source.is_empty()) {
            bytes[end] = b' ';
            end += 1;
            bytes[end..end + source.len()].copy_from_slice(source);
            end += source.len();
        }
        bytes[end] = 0;
        Ok(())
    }

    pub fn boot(&mut self) {
        // 0x200 is the startup_64 offset
        let jump_address = self.0.hdr.code32_start as u64 + 0x200;
        // Rely on x86 C calling convention where second argument is put into %rsi register
        let ptr = jump_address as *const ();
        let code: extern "C" fn(usize, usize) = unsafe { core::mem::transmute(ptr) };
        (code)(0 /* dummy value */, &mut self.0 as *mut _ as usize);
    }
}

// This is the highest region at which we can load the kernel command line.
const CMDLINE_START: u64 = 0x4b000;
const CMDLINE_MAX_LEN: u64 = 0x10000;
