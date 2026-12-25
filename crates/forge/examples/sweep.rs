//! Forges every commit of a range by itself, each with only the earlier ones it does not apply without, and writes down
//! what came of it: how much of what Linux really fixes can be given to a kernel that runs.
//!
//! sweep TREE BUILDER REPOSITORY RANGE OUT JOBS [EVERY FROM]

use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use hotfix_fix::Key;
use hotfix_forge::{Forge, History, Refusal, files_in};
use serde_json::json;

fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let [tree, builder, repository, range, out, jobs, part @ ..] = &args[..] else { bail!("see the source for how to use this") };
    let forge = Forge::open(tree.as_ref(), builder)?;
    let history = History::at(repository.as_ref());
    let mut commits = history.range(range)?;
    if let [every, from] = part {
        commits = commits.into_iter().skip(from.parse()?).step_by(every.parse()?).collect();
    }
    if jobs == "0" {
        return forge.warm();
    }
    std::fs::create_dir_all(out)?;
    let list = Path::new(out).join("outcomes.jsonl");
    let done = std::fs::read_to_string(&list).unwrap_or_default();
    commits.retain(|commit| !done.contains(commit.as_str()));
    let list = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(list)?);
    let (next, begun) = (AtomicUsize::new(0), Instant::now());
    std::thread::scope(|scope| {
        for _ in 0..jobs.parse().unwrap_or(1) {
            scope.spawn(|| {
                while let Some(commit) = commits.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let from = Instant::now();
                    let mut line = match one(&forge, &history, commit, out.as_ref()) {
                        Ok(line) => line,
                        Err(error) => json!({ "commit": commit, "outcome": "ERROR", "why": format!("{error:#}") }),
                    };
                    line["seconds"] = json!(from.elapsed().as_secs_f64());
                    let mut list = list.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let _ = writeln!(list, "{line}");
                }
            });
        }
    });
    eprintln!("{} commits in {:?}", commits.len(), begun.elapsed());
    Ok(())
}

fn one(forge: &Forge, history: &History, commit: &str, out: &Path) -> Result<serde_json::Value> {
    let patch = history.patch(commit)?;
    let title = patch.commit.title.clone();
    let mut line = json!({ "commit": commit, "title": title, "files": files_in(&patch.text) });
    let forged = if forge.concerns(&patch.text) {
        let earlier = history.before(&patch, &forge.kernel.id.release)?;
        forge.forge_after(&title, &patch, &earlier, None)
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
            None => {
                line["outcome"] = json!("ERROR");
                line["why"] = json!(format!("{error:#}"));
            }
        },
    }
    Ok(line)
}
