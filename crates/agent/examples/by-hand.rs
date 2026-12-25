//! Loads the fixes in the files given and asks the engine for what is given after `--`, such as `wait=5000 +hf_1`; with
//! nothing after it, for every fix in the files. For trying the engine without virtax.

use std::time::Instant;

use anyhow::{Context, Result};
use hotfix_agent::{engine, kernel};
use hotfix_fix::{Fix, Key};

fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let (files, words) = args.split_at(args.iter().position(|arg| arg == "--").unwrap_or(args.len()));
    let running = kernel::running()?;
    let mut on = Vec::new();
    for file in files {
        let fix = Fix::open(&std::fs::read(file)?, &Key::from_bytes([7; 32]).trust())?;
        anyhow::ensure!(fix.manifest.kernel == running, "{file} is for another kernel than {running:?}");
        let begun = Instant::now();
        let slide = kernel::text()?.wrapping_sub(fix.manifest.text);
        if !engine::there() {
            kernel::load(&fix.manifest.engine, fix.engine, slide).context("the engine")?;
        }
        kernel::load(&fix.manifest.code, fix.code, slide).context("the fix")?;
        println!("loaded {} in {:?}, the kernel moved by {slide:#x}", fix.manifest.id, begun.elapsed());
        on.push(fix.manifest.id);
    }
    let asked = match words {
        [_, words @ ..] => words.join(" "),
        [] => on.iter().map(|id| format!("+{id}")).collect::<Vec<_>>().join(" "),
    };
    if !asked.is_empty() {
        let begun = Instant::now();
        std::fs::write("/proc/hotfix", &asked)?;
        engine::look()?;
        println!("asked {asked:?}, answered in {:?}", begun.elapsed());
    }
    print!("{}", std::fs::read_to_string("/proc/hotfix").unwrap_or_else(|_| "there is no engine\n".to_owned()));
    Ok(())
}
