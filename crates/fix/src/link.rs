//! The last step of a module's link, done where it will run.
//!
//! A fix uses parts of the kernel that no module may ask for by name. But a symbol that is absolute is taken as it is
//! by the kernel's loader, so each reference is given the address the kernel was linked at, plus how far the kernel
//! moved itself at boot. That is exact, where looking names up is not: hundreds of the kernel's functions share one.

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};

use crate::Import;

const SYMTAB: u32 = 2;
const UNDEFINED: u16 = 0;
const ABSOLUTE: u16 = 0xfff1;
const SECTION: usize = 64;
const SYMBOL: usize = 24;

struct Symbols {
    at: usize,
    count: usize,
    names: usize,
}

fn bytes<const N: usize>(file: &[u8], at: usize) -> Result<[u8; N]> {
    file.get(at..at.checked_add(N).context("the module is cut short")?)
        .and_then(|bytes| bytes.try_into().ok())
        .context("the module is cut short")
}

fn number(file: &[u8], at: usize) -> Result<usize> {
    Ok(usize::try_from(u64::from_le_bytes(bytes(file, at)?))?)
}

fn symbols(file: &[u8]) -> Result<Symbols> {
    ensure!(file.starts_with(b"\x7fELF\x02\x01"), "this is not a 64-bit module");
    let table = number(file, 0x28)?;
    let count = usize::from(u16::from_le_bytes(bytes(file, 0x3c)?));
    let header = |index: usize| table + index * SECTION;
    let at = (0..count)
        .map(header)
        .find(|&at| bytes(file, at + 4).is_ok_and(|kind| u32::from_le_bytes(kind) == SYMTAB))
        .context("the module has no symbols")?;
    let names = usize::try_from(u32::from_le_bytes(bytes(file, at + 0x28)?))?;
    ensure!(names < count, "the module's symbols have no names");
    Ok(Symbols {
        at: number(file, at + 0x18)?,
        count: number(file, at + 0x20)? / SYMBOL,
        names: number(file, header(names) + 0x18)?,
    })
}

fn each_undefined(file: &[u8]) -> Result<Vec<(usize, String)>> {
    let table = symbols(file)?;
    let mut found = Vec::new();
    for at in (1..table.count).map(|index| table.at + index * SYMBOL) {
        if u16::from_le_bytes(bytes(file, at + 6)?) != UNDEFINED {
            continue;
        }
        let name = table.names + usize::try_from(u32::from_le_bytes(bytes(file, at)?))?;
        let name = file.get(name..).context("a symbol's name is outside the module")?;
        let end = name.iter().position(|&byte| byte == 0).context("a symbol's name does not end")?;
        found.push((at, String::from_utf8(name[..end].to_vec())?));
    }
    Ok(found)
}

/// The names a module leaves for the kernel to give.
///
/// # Errors
///
/// When it is no module.
pub fn undefined(module: &[u8]) -> Result<Vec<String>> {
    Ok(each_undefined(module)?.into_iter().map(|(_, name)| name).collect())
}

/// Gives every undefined symbol of `module` that is among `imports` the address it has in a kernel that moved itself by
/// `slide`, and says which are not: those the kernel's loader has to find.
///
/// # Errors
///
/// When it is no module.
pub fn link(module: &mut [u8], imports: &BTreeMap<String, Import>, slide: u64) -> Result<Vec<String>> {
    let mut left = Vec::new();
    for (at, name) in each_undefined(module)? {
        let Some(import) = imports.get(&name) else {
            left.push(name);
            continue;
        };
        let address = if import.moves { import.address.wrapping_add(slide) } else { import.address };
        module[at + 6..at + 8].copy_from_slice(&ABSOLUTE.to_le_bytes());
        module[at + 8..at + 16].copy_from_slice(&address.to_le_bytes());
    }
    Ok(left)
}
