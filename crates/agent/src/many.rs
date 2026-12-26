//! The same done with each of many things.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use rustix::process::setpriority_process;

/// How many things are done at a time.
const AT_ONCE: usize = 16;
/// For how long whatever else the machine runs goes first. One that is busy all the time has to come by its fixes as well.
const STANDS_BACK: Duration = Duration::from_secs(5);

/// The priority that this has among all that the machine runs, as `nice` counts it.
fn nice(is_urgent: bool, since: Duration) -> i32 {
    if is_urgent || since > STANDS_BACK { 0 } else { 19 }
}

/// Does the same with each of `items`, many at a time, and stops at the first that fails. To check and link hundreds of fixes
/// takes a second of all processors, and a database is not to stand still for that. When nobody uses the machine before this
/// is done, it `is_urgent`.
pub fn at_once<Item: Sync, Done: Send>(
    items: &[Item],
    is_urgent: bool,
    work: impl Fn(&Item) -> Result<Done> + Sync,
) -> Result<Vec<Done>> {
    if items.len() < 2 {
        return items.iter().map(work).collect();
    }
    let (next, begun) = (AtomicUsize::new(0), Instant::now());
    let some = || {
        let mut done = Vec::new();
        while let Some((at, item)) = Some(next.fetch_add(1, Ordering::Relaxed)).and_then(|at| Some((at, items.get(at)?))) {
            /* Of this thread, not of the agent. */
            let _ = setpriority_process(None, nice(is_urgent, begun.elapsed()));
            let one = work(item).inspect_err(|_| next.store(items.len(), Ordering::Relaxed))?;
            done.push((at, one));
        }
        anyhow::Ok(done)
    };
    let mut done = std::thread::scope(|scope| {
        let at_work = (0..AT_ONCE.min(items.len())).map(|_| scope.spawn(some)).collect::<Vec<_>>();
        let mut done = anyhow::Ok(Vec::new());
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

#[cfg(test)]
mod tests {
    use rustix::process::getpriority_process;

    use super::*;

    #[test]
    fn many_things_are_done_in_their_order_and_after_all_else() -> Result<()> {
        let own = getpriority_process(None)?;
        let done = at_once(&[1, 2, 3], false, |n| Ok((*n, getpriority_process(None)?)))?;
        assert_eq!(done, [(1, 19), (2, 19), (3, 19)]);
        assert_eq!(at_once(&[1], false, |_| Ok(getpriority_process(None)?))?, [own], "one takes no time");
        assert_eq!(getpriority_process(None)?, own, "and the agent itself is as it was");
        assert_eq!((nice(true, Duration::ZERO), nice(false, STANDS_BACK * 2)), (0, 0), "but not when somebody waits for it");
        let failed: Result<Vec<()>> = at_once(&[1, 2, 3], false, |n| if *n == 2 { bail!("no") } else { Ok(()) });
        assert!(failed.is_err());
        Ok(())
    }
}
