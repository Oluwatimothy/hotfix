//! Changing a whole fleet: a few machines first, then more and more of them, and no more at the first sign of harm.

use std::time::Duration;

use anyhow::Result;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use virtax::{Machine, Phase};

use crate::machine::hurt;
use crate::{Fleet, Go, Seen, Standing, Wanted, agent};

const FIRST: usize = 1;
const GROWS: usize = 4;
/// Machines that are told at the same time.
const AT_ONCE: usize = 64;

/// What came of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rolled {
    pub right: usize,
    pub ready: usize,
    pub not: usize,
    pub hurt: usize,
    pub beyond: usize,
    /// Machines that were left as they were, because of the hurt ones.
    pub spared: usize,
}

impl Rolled {
    pub fn count(&mut self, standing: &Standing) {
        *match standing {
            Standing::Right => &mut self.right,
            Standing::Ready => &mut self.ready,
            Standing::Not(_) => &mut self.not,
            Standing::Hurt(_) => &mut self.hurt,
            Standing::Beyond(_) => &mut self.beyond,
        } += 1;
    }
}

/// How `count` machines are gone through: how many at each step.
fn waves(count: usize) -> Vec<usize> {
    let (mut left, mut wave, mut waves) = (count, FIRST, Vec::new());
    while left > 0 {
        waves.push(wave.min(left));
        left -= wave.min(left);
        wave = wave.saturating_mul(GROWS);
    }
    waves
}

impl Fleet {
    /// Every machine of the cluster.
    ///
    /// # Errors
    ///
    /// When the cluster does not answer.
    pub async fn machines(&self) -> Result<Vec<Machine>> {
        Ok(self.client.machines().list().await?)
    }

    /// Sees to many machines at a time, and says how each stands as soon as it is known.
    pub async fn see_all(&self, machines: Vec<Machine>, wanted: &Wanted, go: Go, says: &mpsc::Sender<Seen>) -> Vec<Seen> {
        let (mut left, mut at_work, mut all) = (machines.into_iter(), JoinSet::new(), Vec::new());
        loop {
            while at_work.len() < AT_ONCE
                && let Some(machine) = left.next()
            {
                let (fleet, wanted) = (self.clone(), wanted.clone());
                at_work.spawn(async move { fleet.see(machine, &wanted, go).await });
            }
            match at_work.join_next().await {
                Some(Ok(seen)) => {
                    let _ = says.send(seen.clone()).await;
                    all.push(seen);
                }
                Some(Err(_)) => {}
                None => return all,
            }
        }
    }

    /// Gets every machine to what is wanted. Machines that run go first, in waves that grow; each is looked at again
    /// once it has run on for `soak`, and the next wave goes only if the kernels of all before it are well. Those that
    /// sleep are told last: they run nothing until they wake. `go` says how far to go with those.
    ///
    /// # Errors
    ///
    /// When the cluster does not answer.
    pub async fn roll(&self, wanted: &Wanted, go: Go, soak: Duration, says: &mpsc::Sender<Seen>) -> Result<Rolled> {
        let (awake, asleep): (Vec<_>, Vec<_>) =
            self.machines().await?.into_iter().partition(|machine| machine.phase == Phase::Running);
        let mut rolled = Rolled::default();
        let mut left = awake.into_iter();
        for wave in waves(left.len()) {
            let mut seen = self.see_all(left.by_ref().take(wave).collect(), wanted, Go::Tell, says).await;
            if seen.iter().any(|seen| seen.told) {
                tokio::time::sleep(soak).await;
                self.look_again(&mut seen, says).await;
            }
            seen.iter().for_each(|seen| rolled.count(&seen.standing));
            if rolled.hurt > 0 {
                rolled.spared = left.len() + asleep.len();
                return Ok(rolled);
            }
        }
        let seen = self.see_all(asleep, wanted, go, says).await;
        seen.iter().for_each(|seen| rolled.count(&seen.standing));
        Ok(rolled)
    }

    /// Whether the machines that were changed are still well.
    async fn look_again(&self, seen: &mut [Seen], says: &mpsc::Sender<Seen>) {
        for seen in seen.iter_mut().filter(|seen| seen.told && seen.standing == Standing::Right) {
            let Some(before) = seen.report.as_ref().map(|report| report.tainted) else { continue };
            let handle = self.client.machine(&seen.machine.id);
            let why = match agent::look(&handle, &self.service).await {
                Ok(report) => hurt(before, report.tainted).map(ToOwned::to_owned),
                /* It may have been put to sleep since, which is no harm. */
                Err(error) => match handle.get().await {
                    Ok(machine) if machine.phase == Phase::Running => Some(format!("it no longer answers: {error:#}")),
                    _ => None,
                },
            };
            if let Some(why) = why {
                seen.standing = Standing::Hurt(why);
                let _ = says.send(seen.clone()).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waves_grow_and_leave_nobody_out() {
        assert_eq!(waves(0), [0usize; 0]);
        assert_eq!(waves(3), [1, 2]);
        assert_eq!(waves(100), [1, 4, 16, 64, 15]);
        assert_eq!(waves(5000).iter().sum::<usize>(), 5000);
    }
}
