//! The key that fixes are signed with, in the user's own configuration.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use hotfix_fix::{Key, hex};

fn file() -> Result<PathBuf> {
    if let Some(file) = std::env::var_os("HOTFIX_KEY") {
        return Ok(file.into());
    }
    let configuration = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let place = configuration.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")));
    Ok(place.context("there is no HOME to keep a key in")?.join("hotfix/key"))
}

pub fn read() -> Result<Key> {
    let file = file()?;
    let text = fs::read_to_string(&file).with_context(|| format!("no key at {}: make one with `hotfix key`", file.display()))?;
    Key::read(&text)
}

/// Prints the public half of the key, which is made first if there is none.
pub fn show() -> Result<ExitCode> {
    let file = file()?;
    if !file.try_exists()? {
        make(&file)?;
        eprintln!("made the key {}; here is its public half, which is what machines are told to trust", file.display());
    }
    println!("{}", read()?.public());
    Ok(ExitCode::SUCCESS)
}

fn make(file: &Path) -> Result<()> {
    fs::create_dir_all(file.parent().context("a key is kept in a directory")?)?;
    let mut secret = [0; 32];
    std::io::Read::read_exact(&mut fs::File::open("/dev/urandom")?, &mut secret)?;
    let mut new = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(file)?;
    Ok(writeln!(new, "{}", hex(&secret))?)
}
