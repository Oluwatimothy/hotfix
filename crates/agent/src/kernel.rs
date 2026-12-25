//! The kernel this runs on: which one it is, where it is, and the modules it is given.

use std::fs;
use std::io::{BufRead, BufReader};

use anyhow::{Context, Result, bail, ensure};
use hotfix_fix::{Kernel, Module, hex, link};
use rustix::io::Errno;

use crate::proto::Health;

const GNU: &[u8] = b"GNU\0";
const BUILD_ID: u32 = 3;
/// What `tainted` flags of things that should never be: a bad page, a fault, a warning, a processor that hung.
const WRONG: u64 = 1 << 5 | 1 << 7 | 1 << 9 | 1 << 14;

/// The kernel that runs.
///
/// # Errors
///
/// When it does not say which one it is.
pub fn running() -> Result<Kernel> {
    let notes = fs::read("/sys/kernel/notes").context("the kernel does not show its notes")?;
    let release = fs::read_to_string("/proc/sys/kernel/osrelease")?.trim().to_owned();
    Ok(Kernel { release, build_id: build_id(&notes).context("the kernel has no build id")? })
}

fn build_id(mut notes: &[u8]) -> Option<String> {
    loop {
        let word = |at: usize| Some(u32::from_le_bytes(notes.get(at..at + 4)?.try_into().ok()?));
        let (name, length, kind) = (usize::try_from(word(0)?).ok()?, usize::try_from(word(4)?).ok()?, word(8)?);
        let from = 12 + name.next_multiple_of(4);
        if kind == BUILD_ID && notes.get(12..12 + name)? == GNU {
            return Some(hex(notes.get(from..from + length)?));
        }
        notes = notes.get(from + length.next_multiple_of(4)..)?;
    }
}

/// How often something has gone wrong in the kernel since it started. What it does not count is taken for never.
#[must_use]
pub fn health() -> Health {
    let number = |file: &str| fs::read_to_string(file).ok().and_then(|text| text.trim().parse::<u64>().ok()).unwrap_or(0);
    Health {
        warnings: number("/sys/kernel/warn_count"),
        faults: number("/sys/kernel/oops_count"),
        stalls: number("/sys/kernel/rcu_stall_count"),
        flags: number("/proc/sys/kernel/tainted") & WRONG,
    }
}

/// What went wrong between two looks, if anything did.
#[must_use]
pub fn harm(before: &Health, now: &Health) -> Option<&'static str> {
    if now.faults > before.faults {
        Some("the kernel had a fault")
    } else if now.stalls > before.stalls {
        Some("a processor hung in the kernel")
    } else if now.warnings > before.warnings || now.flags & !before.flags != 0 {
        Some("the kernel warned of something that should never be")
    } else {
        None
    }
}

/// Where the kernel's text begins.
///
/// # Errors
///
/// When the kernel does not tell, as it does only the machine's root.
pub fn text() -> Result<u64> {
    /* It is among the first of some 200,000, each of which the kernel writes out only as it is read. */
    for line in BufReader::new(fs::File::open("/proc/kallsyms")?).lines() {
        if let Some((address, "T _text")) = line?.split_once(' ') {
            let address = u64::from_str_radix(address, 16)?;
            ensure!(address != 0, "the kernel does not show where it is");
            return Ok(address);
        }
    }
    bail!("the kernel does not say where it is")
}

/// Links `code` to where the running kernel is, and has the kernel load it. One that is loaded already is fine.
///
/// # Errors
///
/// When the kernel does not take it.
pub fn load(module: &Module, mut code: Vec<u8>, slide: u64) -> Result<()> {
    link(&mut code, &module.imports, slide)?;
    match rustix::system::init_module(&code, c"") {
        Ok(()) | Err(Errno::EXIST) => Ok(()),
        Err(error) => bail!("the kernel does not take a module: {error}{}", last_words()),
    }
}

/// What the kernel wrote to its log last, which is where it says why.
fn last_words() -> String {
    let Ok(log) = fs::File::open("/dev/kmsg") else { return String::new() };
    let flags = rustix::fs::fcntl_getfl(&log).unwrap_or(rustix::fs::OFlags::empty());
    if rustix::fs::fcntl_setfl(&log, flags | rustix::fs::OFlags::NONBLOCK).is_err() {
        return String::new();
    }
    let (mut last, mut record) = (String::new(), [0; 8192]);
    loop {
        match rustix::io::read(&log, &mut record) {
            Ok(length) => {
                let text = String::from_utf8_lossy(&record[..length]);
                let said = text.split_once(';').map_or("", |(_, said)| said).lines().next().unwrap_or_default();
                last = format!(" ({said})");
            }
            Err(Errno::PIPE | Errno::INTR) => {}
            Err(_) => return last,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_wrong_before_is_no_harm() {
        let before = Health { warnings: 1, flags: 1 << 9, ..Health::default() };
        assert_eq!(harm(&before, &before), None);
        assert!(harm(&before, &Health { warnings: 2, ..before }).is_some(), "it had warned before, and does again");
        assert!(harm(&before, &Health { flags: 1 << 9 | 1 << 5, ..before }).is_some());
        assert_eq!(harm(&before, &Health { faults: 1, warnings: 2, ..before }), Some("the kernel had a fault"));
    }

    #[test]
    fn finds_the_build_id_among_other_notes() {
        let note = |name: &[u8], kind: u32, what: &[u8]| {
            let mut note = Vec::new();
            note.extend(u32::try_from(name.len()).unwrap_or_default().to_le_bytes());
            note.extend(u32::try_from(what.len()).unwrap_or_default().to_le_bytes());
            note.extend(kind.to_le_bytes());
            for part in [name, what] {
                note.extend(part);
                note.resize(note.len().next_multiple_of(4), 0);
            }
            note
        };
        let notes = [note(b"Xen\0", 3, b"abc"), note(GNU, 1, b"abcd"), note(GNU, 3, &[0x56, 0xa9, 0x08])].concat();
        assert_eq!(build_id(&notes).as_deref(), Some("56a908"));
        assert_eq!(build_id(&notes[..notes.len() - 8]), None);
        assert_eq!(build_id(&[]), None);
    }
}
