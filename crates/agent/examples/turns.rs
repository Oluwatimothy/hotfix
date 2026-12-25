//! `turns MILLISECONDS FILE…`: what a kernel makes of many fixes. Each is put in, left in for so long, and taken out;
//! then all that change different functions are put in one after the other until they are in together, and in the end
//! they are all taken out in one instant. Run it beside `tests/guest/work.c`. For trying the engine without virtax.

use std::collections::BTreeSet;
use std::process::ExitCode;
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result};
use hotfix_agent::{engine, kernel};
use hotfix_fix::{Fix, Key, Manifest};

const WAIT: Duration = Duration::from_secs(5);

/// The kernel's flags for what should never be: a bad page, a fault survived, a warning, a hung processor.
fn hurt() -> Result<u64> {
    let tainted = std::fs::read_to_string("/proc/sys/kernel/tainted")?.trim().parse::<u64>()?;
    Ok(tainted & (1 << 5 | 1 << 7 | 1 << 9 | 1 << 14))
}

#[derive(Default)]
struct Turns {
    stopped: Vec<Duration>,
    wrong: usize,
}

impl Turns {
    /// Whether the kernel came to run `on` and not `off`.
    fn turn(&mut self, on: &[&str], off: &[&str], what: &str) -> Result<bool> {
        let state = engine::switch(on, off, WAIT)?;
        let last = state.last.unwrap_or_default();
        let is = |id: &&str| state.fixes.iter().find(|fix| fix.id == **id).is_some_and(engine::Fix::in_force);
        let right = last.result == 0 && on.iter().all(is) && !off.iter().any(is);
        if right {
            self.stopped.push(last.stopped);
        } else {
            self.wrong += 1;
            println!("NOT {what}: {} {} {:?}", last.result, last.why, last.inside);
        }
        if hurt()? != 0 {
            println!("the kernel is hurt since {what}");
            anyhow::bail!("stopped there");
        }
        Ok(right)
    }

    fn sum(&mut self, what: &str) {
        self.stopped.sort();
        let at = |part: usize| {
            self.stopped.get((self.stopped.len() * part / 100).min(self.stopped.len().max(1) - 1)).copied().unwrap_or_default()
        };
        println!(
            "{what}: {} moves, stood still p50 {:?}, p99 {:?}, most {:?}; {} not made",
            self.stopped.len(),
            at(50),
            at(99),
            at(100),
            self.wrong
        );
        *self = Self::default();
    }
}

fn main() -> Result<ExitCode> {
    let mut args = std::env::args().skip(1);
    let stays = Duration::from_millis(args.next().context("for how long?")?.parse()?);
    let running = kernel::running()?;
    let mut fixes = Vec::<Manifest>::new();
    for file in args {
        let fix = Fix::open(&std::fs::read(&file)?, &Key::from_bytes([7; 32]).trust()).with_context(|| file.clone())?;
        anyhow::ensure!(fix.manifest.kernel == running, "{file} is for another kernel than {running:?}");
        let slide = kernel::text()?.wrapping_sub(fix.manifest.text);
        if !engine::there() {
            kernel::load(&fix.manifest.engine, fix.engine, slide).context("the engine")?;
        }
        match kernel::load(&fix.manifest.code, fix.code, slide) {
            Ok(()) => fixes.push(fix.manifest),
            Err(error) => println!("NOT loaded {file}: {error:#}"),
        }
    }
    println!("{} fixes loaded", fixes.len());

    let (mut turns, mut wrong) = (Turns::default(), 0);
    for fix in &fixes {
        if turns.turn(&[&fix.id], &[], &format!("{} on", fix.name))? {
            sleep(stays);
            turns.turn(&[], &[&fix.id], &format!("{} off", fix.name))?;
        }
    }
    wrong += turns.wrong;
    turns.sum("one at a time");

    let (mut taken, mut together) = (BTreeSet::new(), Vec::new());
    for fix in &fixes {
        if fix.functions.iter().all(|function| !taken.contains(&function.address)) {
            taken.extend(fix.functions.iter().map(|function| function.address));
            if turns.turn(&[&fix.id], &[], &format!("{} on with {} others", fix.name, together.len()))? {
                together.push(fix.id.as_str());
            }
        }
    }
    wrong += turns.wrong;
    turns.sum("one after the other");
    sleep(Duration::from_secs(2));
    println!("{} fixes of {} functions are in force together", together.len(), taken.len());
    /* A line for the engine holds only so much. */
    for some in together.chunks(100) {
        turns.turn(&[], some, "all off")?;
    }
    wrong += turns.wrong;
    turns.sum("all of them out");
    Ok(if wrong == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}
