//! A fix as a file: what it changes and in which kernel, the code that does it, and who vouches for it.
//!
//! The file is a line of magic, the length of the manifest, the manifest as JSON, the parts the manifest names in
//! their order, and an ed25519 signature over everything before it. A fix is code that a kernel will run, so nothing
//! in one is looked at before its signature is.

mod link;
mod seal;

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

pub use link::{link, undefined};
pub use seal::{Key, Trust};

const MAGIC: &[u8] = b"hotfix 1\n";
const SIGNATURE: usize = 64;

/// The largest file taken for a fix.
pub const MOST: usize = 32 << 20;

/// A kernel, told apart from every other by the id its linker gave it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Kernel {
    pub release: String,
    pub build_id: String,
}

/// A change to Linux that the fix carries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub id: String,
    pub title: String,
    /// It is here because a later one does not apply without it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needed: bool,
}

/// A function of the running kernel that the fix replaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Function {
    pub name: String,
    pub file: String,
    /// Its address as the kernel was linked, before the kernel moved itself at boot.
    pub address: u64,
    pub size: u64,
    pub new_size: u64,
}

/// Something of the kernel that the code refers to: where it was linked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Import {
    pub address: u64,
    /// Whether it moves with the kernel: only an absolute symbol does not.
    #[serde(default = "yes", skip_serializing_if = "Clone::clone")]
    pub moves: bool,
}

fn yes() -> bool {
    true
}

/// A kernel module that is linked, all but for where the kernel is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Module {
    pub part: Part,
    pub imports: BTreeMap<String, Import>,
}

/// A run of bytes after the manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub length: usize,
    pub sha256: String,
}

/// Why a kernel needs nothing done for it to be as the fix would make it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Needless {
    /// It was built of source that has the change.
    HasIt,
    /// The change is to code that was not built into it.
    NotInIt,
}

impl std::fmt::Display for Needless {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::HasIt => "this kernel has the change already",
            Self::NotInIt => "this kernel does not have the code that the change is to",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// The name the kernel knows it by, made of what it was forged from.
    pub id: String,
    /// The name people know it by. The same change forged for two kernels has one name and two ids.
    pub name: String,
    pub kernel: Kernel,
    /// Where the kernel's text begins as it was linked. Where it begins in a running one tells how far that one moved.
    pub text: u64,
    /// How many bytes of it there are.
    pub text_size: u64,
    pub commits: Vec<Commit>,
    /// Set when the file has no code, and is there to say, signed, that this kernel needs none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needless: Option<Needless>,
    pub functions: Vec<Function>,
    pub engine: Module,
    pub code: Module,
    /// A program that ends with 0 where the fix is in force and with 1 where it is not.
    pub probe: Option<Part>,
}

/// A fix whose signature has been checked.
#[derive(Clone, Debug)]
pub struct Fix {
    pub manifest: Manifest,
    pub engine: Vec<u8>,
    pub code: Vec<u8>,
    pub probe: Option<Vec<u8>>,
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex(&sha2::Sha256::digest(bytes))
}

/// The hash of `bytes`, as a [`Part`] gives it.
#[must_use]
pub fn part_of(bytes: &[u8]) -> Part {
    Part {
        length: bytes.len(),
        sha256: sha256(bytes),
    }
}

#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

pub(crate) fn unhex(text: &str) -> Result<Vec<u8>> {
    ensure!(text.len().is_multiple_of(2) && text.is_ascii(), "{text:?} is not hexadecimal");
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).with_context(|| format!("{text:?} is not hexadecimal")))
        .collect()
}

impl Fix {
    /// The fix as a file, signed with `key`.
    ///
    /// # Errors
    ///
    /// When the manifest cannot be written as JSON.
    pub fn seal(&self, key: &Key) -> Result<Vec<u8>> {
        let manifest = serde_json::to_vec(&self.manifest)?;
        let mut file = MAGIC.to_vec();
        file.extend(u32::try_from(manifest.len())?.to_le_bytes());
        file.extend(&manifest);
        file.extend(&self.engine);
        file.extend(&self.code);
        file.extend(self.probe.iter().flatten());
        let signature = key.sign(&file);
        file.extend(signature);
        Ok(file)
    }

    /// Opens a file that `trust` vouches for.
    ///
    /// # Errors
    ///
    /// When the file is no fix, nobody trusted signed it, or it is not what its manifest says.
    pub fn open(file: &[u8], trust: &Trust) -> Result<Self> {
        ensure!(file.len() <= MOST, "a fix of {} bytes is more than the {MOST} taken", file.len());
        ensure!(file.starts_with(MAGIC), "this is not a fix");
        let signed = file.len().checked_sub(SIGNATURE).context("the fix is cut short")?;
        let (signed, signature) = file.split_at(signed);
        trust.check(signed, signature)?;

        let mut rest = &signed[MAGIC.len()..];
        let length = u32::from_le_bytes(take(&mut rest, 4)?.try_into()?);
        let manifest: Manifest = serde_json::from_slice(take(&mut rest, usize::try_from(length)?)?)
            .context("the manifest is not understood")?;
        let mut part = |part: &Part| -> Result<Vec<u8>> {
            let bytes = take(&mut rest, part.length)?;
            ensure!(sha256(bytes) == part.sha256, "a part of the fix is not what its manifest says");
            Ok(bytes.to_vec())
        };
        let (engine, code) = (part(&manifest.engine.part)?, part(&manifest.code.part)?);
        let probe = manifest.probe.as_ref().map(&mut part).transpose()?;
        if !rest.is_empty() {
            bail!("the fix has {} bytes its manifest does not name", rest.len());
        }
        ensure!(well_named(&manifest.id), "{:?} cannot be a kernel module's name", manifest.id);
        Ok(Self { manifest, engine, code, probe })
    }
}

fn take<'bytes>(rest: &mut &'bytes [u8], length: usize) -> Result<&'bytes [u8]> {
    let (taken, left) = rest.split_at_checked(length).context("the fix is cut short")?;
    *rest = left;
    Ok(taken)
}

/// Whether the engine can be asked for it by this name.
fn well_named(id: &str) -> bool {
    (1..=48).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix() -> Fix {
        let module = |bytes: &[u8]| Module { part: part_of(bytes), imports: BTreeMap::new() };
        Fix {
            manifest: Manifest {
                id: "hf_1".into(),
                name: "one".into(),
                text: 0xffff_ffff_8100_0000,
                text_size: 0x100_0000,
                needless: None,
                kernel: Kernel { release: "6.18.66".into(), build_id: "ab".into() },
                commits: Vec::new(),
                functions: Vec::new(),
                engine: module(b"engine"),
                code: module(b"code"),
                probe: Some(part_of(b"probe")),
            },
            engine: b"engine".to_vec(),
            code: b"code".to_vec(),
            probe: Some(b"probe".to_vec()),
        }
    }

    #[test]
    fn a_sealed_fix_opens_as_it_was() {
        let key = Key::from_bytes([7; 32]);
        let opened = Fix::open(&fix().seal(&key).unwrap(), &key.trust()).unwrap();
        assert_eq!(opened.manifest, fix().manifest);
        assert_eq!((opened.engine, opened.code, opened.probe), (fix().engine, fix().code, fix().probe));
    }

    #[test]
    fn every_byte_of_the_file_is_vouched_for() {
        let key = Key::from_bytes([7; 32]);
        let file = fix().seal(&key).unwrap();
        for at in 0..file.len() {
            let mut changed = file.clone();
            changed[at] ^= 1;
            assert!(Fix::open(&changed, &key.trust()).is_err(), "byte {at} could be changed");
            assert!(Fix::open(&file[..at], &key.trust()).is_err(), "it could be cut at {at}");
        }
    }

    #[test]
    fn a_stranger_s_fix_is_refused() {
        let file = fix().seal(&Key::from_bytes([8; 32])).unwrap();
        let error = Fix::open(&file, &Key::from_bytes([7; 32]).trust()).unwrap_err();
        assert!(error.to_string().contains("signed"), "{error}");
    }
}
