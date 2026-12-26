//! `turns KEY SECONDS FILE…`: what a kernel makes of many fixes, which KEY has to have signed. Each is put in and taken out
//! again. Then all that change different functions are put in one after the other, until they are in together. Then all of
//! them go out in one instant and in again in another, over and over for so many seconds. It ends at the first sign that
//! the kernel is hurt. `tests/cluster/torture.sh` runs it beside `tests/guest/work.c`, which checks what the kernel answers.

use std::collections::BTreeSet;
use std::process::ExitCode;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use hotfix_agent::{engine, kernel};
use hotfix_fix::{Fix, Manifest, Trust};

/// The longest that the engine looks for an instant at which nobody is in the way.
const WAIT: Duration = Duration::from_secs(5);
/// How long a fix that is tried alone stays in.
const STAYS: Duration = Duration::from_millis(20);
/// Examples of what could not be done that are shown. All are counted.
const SHOWN: usize = 5;

/// The kernel's flags for what should never be: a bad page, a fault survived, a warning, a hung processor.
fn is_hurt() -> Result<bool> {
    let tainted = std::fs::read_to_string("/proc/sys/kernel/tainted")?.trim().parse::<u64>()?;
    Ok(tainted & (1 << 5 | 1 << 7 | 1 << 9 | 1 << 14) != 0)
}

#[derive(Default)]
struct Turns {
    stopped: Vec<Duration>,
    came_by: u64,
    not_made: usize,
    all_not_made: usize,
}

impl Turns {
    /// Whether the kernel came to run `on` and not `off`.
    fn turn(&mut self, on: &[&str], off: &[&str], what: &str) -> Result<bool> {
        let state = engine::switch(on, off, WAIT)?;
        let last = state.last.unwrap_or_default();
        let is = |id: &&str| state.fixes.iter().find(|fix| fix.id == **id).is_some_and(engine::Fix::in_force);
        let is_so = last.result == 0 && on.iter().all(is) && !off.iter().any(is);
        if is_so {
            self.stopped.push(last.stopped);
            self.came_by += u64::from(last.came_by);
        } else {
            self.not_made += 1;
            self.all_not_made += 1;
            if self.not_made <= SHOWN {
                println!("NOT MADE  {what}: {} {} {:?}", last.result, last.why, last.inside);
            }
        }
        ensure!(!is_hurt()?, "the kernel is hurt since {what}");
        Ok(is_so)
    }

    /// Says how the turns since the last sum went.
    fn sum(&mut self, what: &str) {
        self.stopped.sort();
        let at = |part: usize| self.stopped.get(self.stopped.len().saturating_sub(1) * part / 100).copied().unwrap_or_default();
        println!(
            "{what}: {} moves, {} not made; the processors stood still for {:?} (median), {:?} (90 %), {:?} (most); {} interrupts \
             in half-written code",
            self.stopped.len(),
            self.not_made,
            at(50),
            at(90),
            at(100),
            self.came_by
        );
        *self = Self { all_not_made: self.all_not_made, ..Self::default() };
    }
}

fn load(files: impl Iterator<Item = String>, trust: &Trust) -> Result<Vec<Manifest>> {
    let running = kernel::running()?;
    files
        .map(|file| {
            let Fix { manifest, engine, code, .. } = Fix::open(&std::fs::read(&file)?, trust).with_context(|| file.clone())?;
            ensure!(manifest.kernel == running, "{file} is for another kernel than {running:?}");
            let slide = kernel::text()?.wrapping_sub(manifest.text);
            if !engine::there() {
                kernel::load(&manifest.engine, engine, slide).context("the engine")?;
            }
            kernel::load(&manifest.code, code, slide).with_context(|| file.clone())?;
            Ok(manifest)
        })
        .collect()
}

fn main() -> Result<ExitCode> {
    let mut args = std::env::args().skip(1);
    let (Some(key), Some(seconds)) = (args.next(), args.next()) else { bail!("turns KEY SECONDS FILE…") };
    let (trust, long) = (Trust::read([key.as_str()])?, Duration::from_secs(seconds.parse()?));
    let fixes = load(args, &trust)?;
    let mut turns = Turns::default();

    for fix in &fixes {
        if turns.turn(&[&fix.id], &[], &format!("{} in", fix.name))? {
            sleep(STAYS);
            turns.turn(&[], &[&fix.id], &format!("{} out", fix.name))?;
        }
    }
    turns.sum(&format!("each of {} fixes by itself", fixes.len()));

    let (mut taken, mut together) = (BTreeSet::new(), Vec::new());
    for fix in &fixes {
        let its = fix.functions.iter().map(|function| function.address).collect::<BTreeSet<_>>();
        if its.is_disjoint(&taken) && turns.turn(&[&fix.id], &[], &format!("{} in, beside {}", fix.name, together.len()))? {
            taken.extend(its);
            together.push(fix.id.as_str());
        }
    }
    turns.sum(&format!("one after the other until {} with {} functions are in together", together.len(), taken.len()));

    let begun = Instant::now();
    while begun.elapsed() < long {
        turns.turn(&[], &together, "all out")?;
        turns.turn(&together, &[], "all in")?;
    }
    turns.turn(&[], &together, "all out")?;
    turns.sum("all of them in one instant");
    Ok(if turns.all_not_made == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}
