// SPDX-License-Identifier: Apache-2.0
// Copyright © 2019 Intel Corporation

use heapless::String;

use crate::{
    bootfs::{self, Filesystem},
    bootinfo,
    bzimage::{self, Kernel},
    fat,
};

const ENTRY_DIRECTORY: &str = "/loader/entries";
const MAX_CONFIG_SIZE: usize = 4096;
const MAX_NAME_SIZE: usize = 255;

#[allow(dead_code)]
#[derive(Debug)]
pub enum Error {
    File(bootfs::Error),
    BzImage(bzimage::Error),
    UnterminatedString,
    InvalidPattern,
    InvalidConfig,
}

impl From<bootfs::Error> for Error {
    fn from(error: bootfs::Error) -> Self {
        Self::File(error)
    }
}

impl From<bzimage::Error> for Error {
    fn from(error: bzimage::Error) -> Self {
        Self::BzImage(error)
    }
}

fn read_text<'a>(
    fs: Filesystem,
    path: &str,
    buf: &'a mut [u8; MAX_CONFIG_SIZE],
) -> Result<&'a str, Error> {
    let mut file = fs.open(path)?;
    let data = buf
        .get_mut(..file.len() as usize)
        .ok_or(Error::InvalidConfig)?;
    file.read_exact(data)?;
    if data.contains(&0) {
        return Err(Error::InvalidConfig);
    }
    core::str::from_utf8(data).map_err(|_| Error::InvalidConfig)
}

fn settings(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines().filter_map(|line| {
        let (key, value) = line.trim_start().split_once(char::is_whitespace)?;
        Some((key, value.trim()))
    })
}

/// Read the default entry pattern from the ESP.
fn default_entry_pattern(
    esp: Filesystem,
    text: &mut [u8; MAX_CONFIG_SIZE],
) -> Result<[u8; MAX_NAME_SIZE + 1], Error> {
    let mut pattern = [0; MAX_NAME_SIZE + 1];
    let conf = read_text(esp, "/loader/loader.conf", text)?;
    if let Some((_, value)) = settings(conf).filter(|(key, _)| *key == "default").last() {
        if value.len() > MAX_NAME_SIZE {
            return Err(Error::InvalidConfig);
        }
        pattern[..value.len()].copy_from_slice(value.as_bytes());
    }
    Ok(pattern)
}

struct Entry<'a> {
    fs: Filesystem<'a>,
    name: String<MAX_NAME_SIZE>,
}

impl Entry<'_> {
    fn path(&self) -> String<{ ENTRY_DIRECTORY.len() + 1 + MAX_NAME_SIZE }> {
        let mut path = String::new();
        path.push_str(ENTRY_DIRECTORY).unwrap();
        path.push('/').unwrap();
        path.push_str(&self.name).unwrap();
        path
    }

    fn open_artifact(&self, path: &str) -> Result<bootfs::File<'_>, bootfs::Error> {
        if path.is_empty() {
            return Err(bootfs::Error::InvalidPath);
        }
        if fat::is_absolute_path(path) {
            return self.fs.open(path);
        }
        let mut absolute = String::<MAX_CONFIG_SIZE>::new();
        absolute.push('/').unwrap();
        absolute
            .push_str(path)
            .map_err(|_| bootfs::Error::InvalidPath)?;
        self.fs.open(&absolute)
    }
}

fn find_entry<'a>(fs: Filesystem<'a>, pattern: &[u8]) -> Result<Option<Entry<'a>>, Error> {
    let mut selected = None;
    let mut result = Ok(());
    let scan = fs.visit_files(ENTRY_DIRECTORY, |name| {
        if !name.ends_with(".conf") || name.len() > MAX_NAME_SIZE {
            return false;
        }
        let mut terminated = [0; MAX_NAME_SIZE + 1];
        terminated[..name.len()].copy_from_slice(name.as_bytes());
        let matches_default = match compare_entry(&terminated[..=name.len()], pattern) {
            Ok(matches) => matches,
            Err(error) => {
                result = Err(error);
                return true;
            }
        };
        if selected.is_none() || matches_default {
            selected = Some(Entry {
                fs,
                name: String::try_from(name).unwrap(),
            });
        }
        matches_default
    });
    match scan {
        Ok(()) | Err(bootfs::Error::NotFound) => result?,
        Err(error) => return Err(error.into()),
    }
    Ok(selected)
}

/// Attempt to match a file name with a glob-like pattern.
/// An error is returned if either `file_name` or `pattern` are not `\0`
/// terminated.
fn compare_entry(file_name: &[u8], pattern: &[u8]) -> Result<bool, Error> {
    fn compare_entry_inner<I>(
        mut name_iter: core::iter::Peekable<I>,
        pattern: &[u8],
        max_depth: usize,
    ) -> Result<bool, Error>
    where
        I: Iterator<Item = u8> + Clone,
    {
        if max_depth == 0 {
            return Ok(false);
        }
        let mut idx = 0;
        while let Some(p) = pattern.get(idx) {
            idx += 1;
            let f = name_iter.peek().ok_or(Error::UnterminatedString)?;
            match p {
                b'\0' => return Ok(*f == b'\0'),
                b'\\' => {
                    match pattern.get(idx) {
                        // trailing escape
                        Some(b'\0') | None => return Ok(false),
                        // no match
                        Some(p) if p != f => return Ok(false),
                        // continue
                        _ => (),
                    }
                    idx += 1;
                }
                b'?' => {
                    if *f == b'\0' {
                        return Ok(false);
                    }
                }
                b'*' => {
                    while name_iter.peek().is_some() {
                        if compare_entry_inner(
                            name_iter.clone(),
                            pattern.get(idx..).ok_or(Error::InvalidPattern)?,
                            max_depth - 1,
                        )? {
                            return Ok(true);
                        }
                        name_iter.next().ok_or(Error::UnterminatedString)?;
                    }
                    return Ok(*pattern.get(idx).ok_or(Error::UnterminatedString)? == b'\0');
                }
                _ if *p != *f => return Ok(false),
                _ => (),
            }
            name_iter.next().ok_or(Error::UnterminatedString)?;
        }
        Ok(false)
    }
    let name_iter = file_name.iter().copied().peekable();
    compare_entry_inner(name_iter, pattern, 32)
}

#[derive(Default)]
struct LoaderConfig<'a> {
    linux: &'a str,
    initrd: &'a str,
    options: &'a str,
}

fn parse_entry(text: &str) -> LoaderConfig<'_> {
    let mut config = LoaderConfig::default();
    for (key, value) in settings(text) {
        match key {
            "linux" => config.linux = value,
            "initrd" => config.initrd = value,
            "options" => config.options = value,
            _ => {}
        }
    }
    config
}

fn load_entry(
    entry: &Entry,
    info: &dyn bootinfo::Info,
    text: &mut [u8; MAX_CONFIG_SIZE],
) -> Result<Kernel, Error> {
    let config = parse_entry(read_text(entry.fs, &entry.path(), text)?);
    let mut bzimage = entry.open_artifact(config.linux)?;
    let mut initrd = if config.initrd.is_empty() {
        None
    } else {
        Some(entry.open_artifact(config.initrd)?)
    };

    let mut kernel = Kernel::new(info);
    kernel.load_kernel(info, &mut bzimage)?;
    if let Some(file) = &mut initrd {
        kernel.load_initrd(file)?;
    }
    kernel.set_cmdline(info.cmdline(), config.options.as_bytes())?;
    Ok(kernel)
}

pub fn load_default_entry(
    fs: &fat::Filesystem,
    info: &dyn bootinfo::Info,
) -> Result<Kernel, Error> {
    let fs = Filesystem::Fat(fs);
    let mut text = [0; MAX_CONFIG_SIZE];
    let pattern = default_entry_pattern(fs, &mut text)?;
    let entry = find_entry(fs, &pattern)?.ok_or(bootfs::Error::NotFound)?;
    load_entry(&entry, info, &mut text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::part::tests::*;

    #[test]
    fn test_default_entry() {
        let d = FakeDisk::new(&clear_disk_path());
        let (start, end) = crate::part::find_efi_partition(&d).unwrap();
        let mut fs = crate::fat::Filesystem::new(&d, start, end);
        fs.init().expect("Error initialising filesystem");

        let fs = Filesystem::Fat(&fs);
        let mut text = [0; MAX_CONFIG_SIZE];
        let pattern = default_entry_pattern(fs, &mut text).unwrap();
        let name = crate::common::ascii_strip(&pattern);
        assert_eq!(name, "Clear-linux-kvm-5.0.6-318");

        let entry = find_entry(fs, &pattern).unwrap().unwrap();
        let path = entry.path();
        assert_eq!(path, format!("/loader/entries/{name}.conf").as_str());

        let entry = parse_entry(read_text(fs, &path, &mut text).unwrap());
        assert_eq!(
            entry.linux,
            "/EFI/org.clearlinux/kernel-org.clearlinux.kvm.5.0.6-318"
        );
        assert_eq!(entry.options, "root=PARTUUID=ae06d187-e9fc-4d3b-9e5b-8e6ff28e894f console=tty0 console=ttyS0,115200n8 console=hvc0 quiet init=/usr/lib/systemd/systemd-bootchart initcall_debug tsc=reliable no_timer_check noreplace-smp cryptomgr.notests rootfstype=ext4,btrfs,xfs kvm-intel.nested=1 rw");
    }

    macro_rules! entry_pattern_matches {
        (match $entry:literal with {
            $(
                $( #[$attr:meta] )*
                $id:ident: $pat:literal => $result:literal
            ),* $(,)?
        } ) => {
            mod entry_pattern {
                $(
                    #[test]
                    $( #[$attr] )*
                    fn $id() {
                        assert_eq!(super::super::compare_entry($entry, $pat).unwrap(), $result);
                    }
                )*
            }
        }
    }

    entry_pattern_matches! {
        match b"foobar.conf\0" with {
            empty: b"\0" => false,

            exact: b"foobar.conf\0" => true,
            inexact: b"barfoo.conf\0" => false,

            wildcard: b"*\0" => true,
            leading_wildcard: b"*.conf\0" => true,
            internal_wildcard: b"foo*.conf\0" => true,
            trailing_wildcard: b"foob*\0" => true,
            mismatched_wildcard: b"bar*\0" => false,
            wildcard_backtrack: b"*obar.conf\0" => true,

            single_wildcard: b"fo?bar.conf\0" => true,
            mismatched_single_wildcard: b"foo?bar.conf\0" => false,

            escaped_regular_char: b"foo\\bar.conf\0" => true,
            escaped_special_char: b"foo\\?ar.conf\0" => false,
            trailing_escape: b"foobar.conf\\\0" => false,
        }
    }
}
