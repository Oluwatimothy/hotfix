//! Forges every commit of a range by itself, each with only the earlier ones it does not apply without, and writes down
//! what came of it: how much of what Linux really fixes can be given to a kernel that runs.
//!
//! sweep TREE BUILDER REPOSITORY RANGE OUT JOBS [EVERY FROM | COMMIT,COMMIT...]

use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use hotfix_fix::Key;
use hotfix_forge::{Forge, History, Refusal, TooMuch, files_in};
use serde_json::json;

fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let [tree, builder, repository, range, out, jobs, part @ ..] = &args[..] else { bail!("see the source for how to use this") };
    let mut forge = Forge::open(tree.as_ref(), builder)?;
    let history = History::at(repository.as_ref());
    let mut commits = history.range(range)?;
    if let [every, from] = part {
        commits = commits.into_iter().skip(from.parse()?).step_by(every.parse()?).collect();
    }
    if let [only] = part {
        /* Just these, one after another, however they fare. */
        commits = only.split(',').map(ToOwned::to_owned).collect();
    }
    if jobs == "0" {
        return forge.warm();
    }
    std::fs::create_dir_all(out)?;
    let list = Path::new(out).join("outcomes.jsonl");
    let done = std::fs::read_to_string(&list).unwrap_or_default();
    commits.retain(|commit| !done.contains(commit.as_str()));
    let list = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(list)?);
    /* The few changes that go into nearly every file take nearly all of the time, so they come last, few at a time. */
    let jobs = jobs.parse::<usize>()?;
    for (most, jobs) in [(60, jobs), (600, jobs.div_ceil(2)), (usize::MAX, jobs.div_ceil(3))] {
        forge.most = most;
        let (next, begun, later) = (AtomicUsize::new(0), Instant::now(), Mutex::new(Vec::new()));
        std::thread::scope(|scope| {
            for _ in 0..jobs {
                scope.spawn(|| {
                    while let Some(commit) = commits.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let from = Instant::now();
                        let mut line = match one(&forge, &history, commit, out.as_ref()) {
                            Ok(line) => line,
                            Err(error) if error.is::<TooMuch>() => {
                                later.lock().unwrap_or_else(PoisonError::into_inner).push(commit.clone());
                                continue;
                            }
                            Err(error) => json!({ "commit": commit, "outcome": "ERROR", "why": format!("{error:#}") }),
                        };
                        line["seconds"] = json!(from.elapsed().as_secs_f64());
                        let _ = writeln!(list.lock().unwrap_or_else(PoisonError::into_inner), "{line}");
                    }
                });
            }
        });
        let later = later.into_inner().unwrap_or_else(PoisonError::into_inner);
        eprintln!("{} commits in {:?}, and {} for later", commits.len() - later.len(), begun.elapsed(), later.len());
        commits = later;
    }
    Ok(())
}

fn one(forge: &Forge, history: &History, commit: &str, out: &Path) -> Result<serde_json::Value> {
    let patch = history.patch(commit)?;
    let title = patch.commit.title.clone();
    let mut line = json!({ "commit": commit, "title": title, "files": files_in(&patch.text) });
    let forged = if forge.concerns(&patch.text) {
        forge.forge_after(&title, &patch, history, None)
    } else {
        Err(Refusal::NotInThisKernel.into())
    };
    match forged {
        Ok(fix) => {
            let file = out.join(format!("{}.hotfix", &commit[..12]));
            std::fs::write(&file, fix.seal(&Key::from_bytes([7; 32]))?).context("the fix cannot be written")?;
            line["outcome"] = json!("forged");
            line["id"] = json!(fix.manifest.id);
            line["needs"] = json!(fix.manifest.commits.len() - 1);
            line["functions"] = json!(fix.manifest.functions.iter().map(|function| &function.name).collect::<Vec<_>>());
        }
        Err(error) => match error.downcast_ref::<Refusal>() {
            Some(refusal) => {
                line["outcome"] = json!(refusal.kind());
                line["why"] = json!(refusal.to_string());
            }
            None if error.is::<TooMuch>() => return Err(error),
            None => {
                line["outcome"] = json!("ERROR");
                line["why"] = json!(format!("{error:#}"));
            }
        },
    }
    Ok(line)
}
