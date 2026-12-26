use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use hotfix_fix::{Commit, Fix, Manifest, Needless, part_of};
use hotfix_forge::{Forge, History, Patch, Refusal};

use crate::{ForgeArgs, keys};

fn title(text: &str) -> Option<String> {
    let subject = text.lines().find_map(|line| line.strip_prefix("Subject: "))?;
    Some(subject.rsplit_once("] ").map_or(subject, |(_, title)| title).to_owned())
}

fn patch(history: Option<&History>, change: &str) -> Result<Patch> {
    if Path::new(change).is_file() {
        let text = fs::read_to_string(change).with_context(|| change.to_owned())?;
        let title = title(&text).unwrap_or_else(|| change.to_owned());
        return Ok(Patch { commit: Commit { id: part_of(text.as_bytes()).sha256[..12].to_owned(), title, needed: false }, text });
    }
    let Some(history) = history else { bail!("{change} is no file, and there is no --linux to look for a commit in") };
    history.patch(change)
}

pub fn forge(args: &ForgeArgs) -> Result<ExitCode> {
    let key = keys::read()?;
    let begun = Instant::now();
    fs::create_dir_all(&args.out).with_context(|| args.out.display().to_string())?;
    let history = args.linux.as_deref().map(History::at);
    let patches = args.changes.iter().map(|change| patch(history.as_ref(), change)).collect::<Result<Vec<_>>>()?;
    let probe = args.probe.as_ref().map(fs::read).transpose().context("the test cannot be read")?;
    let forge = Forge::open(&args.kernel, &args.builder)?;
    eprintln!("Linux {}, build {}", forge.kernel.id.release, forge.kernel.id.build_id);

    let forged = match (&patches[..], &history) {
        _ if forge.has(&patches)? => forge.nothing_to_do(&args.name, &patches, Needless::HasIt),
        /* One commit out of a history can bring what it needs along. */
        ([one], Some(history)) if !Path::new(&args.changes[0]).is_file() => forge.forge_after(&args.name, one, history, probe),
        _ => forge.forge(&args.name, &patches, probe),
    };
    let fix = match forged {
        Ok(fix) => fix,
        Err(error) => {
            let Some(refusal) = error.downcast_ref::<Refusal>() else { return Err(error) };
            if matches!(refusal, Refusal::NotInThisKernel) && Forge::only_c(&patches) {
                forge.nothing_to_do(&args.name, &patches, Needless::NotInIt)?
            } else {
                eprintln!("refused, {}: {refusal}", refusal.kind());
                return Ok(ExitCode::FAILURE);
            }
        }
    };
    let file = args.out.join(format!("{}-{}.hotfix", args.name, &fix.manifest.kernel.build_id[..12]));
    /* Somebody may be keeping a fleet as this directory says, and is never to find half a file. */
    let half = file.with_extension("half");
    fs::write(&half, fix.seal(&key)?).and_then(|()| fs::rename(&half, &file)).with_context(|| file.display().to_string())?;
    describe(&fix.manifest);
    eprintln!("forged {} in {:.1} s", file.display(), begun.elapsed().as_secs_f64());
    Ok(ExitCode::SUCCESS)
}

fn describe(manifest: &Manifest) {
    tell!("{}  {}  for Linux {}, build {}", manifest.name, manifest.id, manifest.kernel.release, manifest.kernel.build_id);
    for commit in &manifest.commits {
        let needed = if commit.needed { "  (needed for it)" } else { "" };
        tell!("  {}  {}{needed}", &commit.id[..commit.id.len().min(12)], commit.title);
    }
    if let Some(why) = &manifest.needless {
        tell!("  nothing to do: {why}");
    }
    for function in &manifest.functions {
        tell!(
            "  {}  {} at {:#x}, {} bytes, now {}",
            function.file,
            function.name,
            function.address,
            function.size,
            function.new_size
        );
    }
    if manifest.probe.is_some() {
        tell!("  brings its own test");
    }
}

pub fn show(file: &Path) -> Result<ExitCode> {
    let key = keys::read()?;
    let fix = Fix::open(&fs::read(file).with_context(|| file.display().to_string())?, &key.trust())?;
    describe(&fix.manifest);
    Ok(ExitCode::SUCCESS)
}
