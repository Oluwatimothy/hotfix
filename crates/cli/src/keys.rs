//! The key that fixes are signed with, in the user's own configuration.

use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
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

pub fn make() -> Result<ExitCode> {
    let file = file()?;
    fs::create_dir_all(file.parent().context("a key is kept in a directory")?)?;
    let mut secret = [0; 32];
    std::io::Read::read_exact(&mut fs::File::open("/dev/urandom")?, &mut secret)?;
    match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file) {
        Ok(mut new) => writeln!(new, "{}", hex(&secret))?,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => bail!("there is a key at {} already", file.display()),
        Err(error) => return Err(error).with_context(|| file.display().to_string()),
    }
    println!("{}", Key::from_bytes(secret).public());
    eprintln!("made the key {}; above is its public half, which is what machines are told to trust", file.display());
    Ok(ExitCode::SUCCESS)
}
