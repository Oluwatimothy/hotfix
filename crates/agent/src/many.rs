//! The same done with each of many things.

use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, bail};

/// How many things are done at a time.
const AT_ONCE: usize = 16;

/// Does the same with each of `items`, many at a time, and stops at the first that fails.
pub fn at_once<Item: Sync, Done: Send>(items: &[Item], work: impl Fn(&Item) -> Result<Done> + Sync) -> Result<Vec<Done>> {
    let next = AtomicUsize::new(0);
    let some = || {
        let mut done = Vec::new();
        while let Some((at, item)) = Some(next.fetch_add(1, Ordering::Relaxed)).and_then(|at| Some((at, items.get(at)?))) {
            let one = work(item).inspect_err(|_| next.store(items.len(), Ordering::Relaxed))?;
            done.push((at, one));
        }
        anyhow::Ok(done)
    };
    let mut done = std::thread::scope(|scope| {
        let at_work = (1..AT_ONCE.min(items.len())).map(|_| scope.spawn(some)).collect::<Vec<_>>();
        let mut done = some();
        for one in at_work {
            let one = one.join().unwrap_or_else(|_| bail!("a thread of the agent failed"));
            done = done.and_then(|mut done| {
                done.extend(one?);
                Ok(done)
            });
        }
        done
    })?;
    done.sort_unstable_by_key(|(at, _)| *at);
    Ok(done.into_iter().map(|(_, one)| one).collect())
}
