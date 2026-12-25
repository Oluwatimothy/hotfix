//! Changing a whole fleet: a copy of one machine first, then a few machines, then more and more of them, and no more at
//! the first sign of harm.

use std::collections::{BTreeMap, BTreeSet};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::timeout;
use virtax::{Machine, Phase};

use crate::copy::is_copy;
use crate::machine::{KERNEL, hurt};
use crate::{Fleet, Go, Rehearsed, Seen, Standing, Wanted, agent};

const FIRST: usize = 1;
const GROWS: usize = 4;
/// Machines of one kernel that are asked for a copy, before it is given up to have one.
const ASKED_FOR_A_COPY: usize = 3;
/// Machines that are seen to at the same time.
const AT_ONCE: usize = 64;
/// A machine stands still until the last of its processors has stopped, and they stop late where many machines want the
/// processors of one worker. So the machines of a worker are changed in turn. Few take longer than this, and one that
/// does, because a task of it is where the change goes, does not keep the others waiting.
const TURN: Duration = Duration::from_secs(1);

/// What came of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rolled {
    pub right: usize,
    pub ready: usize,
    pub open: usize,
    pub not: usize,
    pub hurt: usize,
    pub beyond: usize,
    /// Machines that were left as they were, because of a hurt one or because the rehearsal did not go well.
    pub spared: usize,
}

impl Rolled {
    pub fn count(&mut self, standing: &Standing) {
        *match standing {
            Standing::Right => &mut self.right,
            Standing::Ready => &mut self.ready,
            Standing::Open(_) => &mut self.open,
            Standing::Not(_) => &mut self.not,
            Standing::Hurt(_) => &mut self.hurt,
            Standing::Beyond(_) => &mut self.beyond,
        } += 1;
    }
}

/// Something to tell whoever waits for a rollout.
#[derive(Clone, Debug)]
pub enum Said {
    Rehearsed(Rehearsed),
    Seen(Box<Seen>),
    /// A machine that was to change, and was left as it was found.
    Spared(Box<Seen>),
}

/// A word that ends a rollout before its next step, whoever gives it. Each clone is the same one.
#[derive(Clone, Debug, Default)]
pub struct Halt(Arc<AtomicBool>);

impl Halt {
    pub fn call(&self) {
        self.0.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn is_called(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl PartialEq for Halt {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Which kernels have been seen to do well with which fixes, on a copy of a machine.
#[derive(Clone, Debug, Default)]
pub struct Tried(Arc<Mutex<BTreeSet<(String, String)>>>);

impl Tried {
    #[must_use]
    pub fn has(&self, kernel: &str, wanted: &Wanted) -> bool {
        /* To take fixes away again is part of every rehearsal. */
        wanted.for_kernel(Some(kernel)).next().is_none() || self.lock().contains(&(kernel.to_owned(), wanted.mark(kernel)))
    }

    fn add(&self, kernel: &str, wanted: &Wanted) {
        self.lock().insert((kernel.to_owned(), wanted.mark(kernel)));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeSet<(String, String)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// How a rollout is to go.
#[derive(Clone, Debug)]
pub struct Manner {
    /// Called at the first sign of harm, and heeded before each step.
    pub halt: Halt,
    /// How far to go with machines that sleep.
    pub go: Go,
    /// How long the machines of one wave run on before the next is told.
    pub soak: Duration,
    /// What needs no rehearsal any more; none when nothing is to be rehearsed.
    pub tried: Option<Tried>,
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

/// The kernel a machine was found to have, or said to have before it slept.
pub(crate) fn kernel(seen: &Seen) -> Option<&str> {
    let asked = seen.report.as_ref().map(|report| &report.build_id);
    asked.or_else(|| seen.machine.labels.get(KERNEL)).map(String::as_str)
}

impl Fleet {
    /// Every machine of the cluster, but for the copies that a rehearsal has running.
    ///
    /// # Errors
    ///
    /// When the cluster does not answer.
    pub async fn machines(&self) -> Result<Vec<Machine>> {
        let mut machines = self.client.machines().list().await?;
        machines.retain(|machine| !is_copy(machine));
        Ok(machines)
    }

    /// Sees to many machines at a time, and says how each stands as soon as it is known.
    pub async fn see_all(&self, machines: Vec<Machine>, wanted: &Wanted, go: Go, says: Option<&mpsc::Sender<Said>>) -> Vec<Seen> {
        let (slots, mut turns) = (Arc::new(Semaphore::new(AT_ONCE)), BTreeMap::<_, Arc<Semaphore>>::new());
        let mut at_work = JoinSet::new();
        for machine in machines {
            let changes = go >= Go::Tell && machine.phase == Phase::Running;
            let turn = changes.then(|| turns.entry(machine.on.clone()).or_insert_with(|| Arc::new(Semaphore::new(1))).clone());
            let (fleet, wanted, slots) = (self.clone(), wanted.clone(), slots.clone());
            at_work.spawn(async move {
                let turn = match &turn {
                    Some(turn) => turn.acquire().await.ok(),
                    None => None,
                };
                let _slot = slots.acquire().await;
                let mut seen = pin!(fleet.see(machine, &wanted, go));
                if let Ok(seen) = timeout(TURN, &mut seen).await {
                    return seen;
                }
                drop(turn);
                seen.await
            });
        }
        let mut all = Vec::new();
        while let Some(seen) = at_work.join_next().await {
            let Ok(seen) = seen else { continue };
            if let Some(says) = says {
                let _ = says.send(Said::Seen(Box::new(seen.clone()))).await;
            }
            all.push(seen);
        }
        all
    }

    /// Gets machines to what is wanted. First every one of them is only asked how it stands. For each kernel among
    /// those that are to change, a copy of one machine goes through it all, and if that does not go well, no machine is
    /// touched. Then those that run are changed in waves that grow; each is looked at again once it has run on, and the
    /// next wave goes only if the kernels of all before it are well. Those that sleep come last: they run nothing until
    /// they wake.
    ///
    /// # Errors
    ///
    /// When the cluster does not answer, or a copy cannot be made.
    pub async fn roll(&self, machines: Vec<Machine>, wanted: &Wanted, how: &Manner, says: &mpsc::Sender<Said>) -> Result<Rolled> {
        let mut rolled = Rolled::default();
        let (awake, asleep) = machines.into_iter().partition::<Vec<_>, _>(|machine| machine.phase == Phase::Running);
        let (awake, asleep) =
            tokio::join!(self.see_all(awake, wanted, Go::Meet, None), self.see_all(asleep, wanted, Go::Look, None));
        let to_change =
            |seen: Vec<Seen>| seen.into_iter().partition::<Vec<_>, _>(|seen| matches!(seen.standing, Standing::Not(_)));
        let ((mut awake, mut done), (mut asleep, also_done)) = (to_change(awake), to_change(asleep));
        done.extend(also_done);
        for seen in &done {
            rolled.count(&seen.standing);
            let _ = says.send(Said::Seen(Box::new(seen.clone()))).await;
        }

        if let Some(tried) = &how.tried
            && rolled.hurt == 0
        {
            if !self.rehearse_for(awake.iter().chain(&asleep), &done, wanted, how, tried, says).await? {
                how.halt.call();
            }
            /* What could not be rehearsed is not done. */
            let untried = |seen: &mut Seen| kernel(seen).is_some_and(|kernel| !tried.has(kernel, wanted));
            let waits = if how.halt.is_called() {
                Vec::new()
            } else {
                awake.extract_if(.., untried).chain(asleep.extract_if(.., untried)).collect::<Vec<_>>()
            };
            for mut seen in waits {
                seen.standing = Standing::Not("no machine with its kernel can be copied now, to rehearse on".into());
                rolled.count(&seen.standing);
                let _ = says.send(Said::Seen(Box::new(seen))).await;
            }
        }

        let mut left = awake.into_iter();
        for wave in waves(left.len()) {
            if rolled.hurt > 0 {
                how.halt.call();
            }
            if how.halt.is_called() {
                break;
            }
            let machines = left.by_ref().take(wave).map(|seen| seen.machine).collect();
            let mut seen = self.see_all(machines, wanted, how.go, Some(says)).await;
            if left.len() > 0 && seen.iter().any(|seen| seen.told) {
                tokio::time::sleep(how.soak).await;
                self.look_again(&mut seen).await;
                for hurt in seen.iter().filter(|seen| matches!(seen.standing, Standing::Hurt(_))) {
                    let _ = says.send(Said::Seen(Box::new(hurt.clone()))).await;
                }
            }
            seen.iter().for_each(|seen| rolled.count(&seen.standing));
        }
        if rolled.hurt > 0 {
            how.halt.call();
        }
        if how.halt.is_called() {
            for seen in left.chain(asleep) {
                rolled.spared += 1;
                let _ = says.send(Said::Spared(Box::new(seen))).await;
            }
            return Ok(rolled);
        }
        let asleep = asleep.into_iter().map(|seen| seen.machine).collect();
        let seen = self.see_all(asleep, wanted, how.go, Some(says)).await;
        seen.iter().for_each(|seen| rolled.count(&seen.standing));
        Ok(rolled)
    }

    /// Rehearses on a copy of one machine of each kernel that has not been tried yet, all at once. Whether all went well.
    /// The copy is of one that is to change if that can be, and else of any with that kernel.
    async fn rehearse_for<'seen>(
        &self,
        to_change: impl Iterator<Item = &'seen Seen> + Clone,
        others: &'seen [Seen],
        wanted: &Wanted,
        how: &Manner,
        tried: &Tried,
        says: &mpsc::Sender<Said>,
    ) -> Result<bool> {
        let mut of_each = BTreeMap::<_, Vec<_>>::new();
        for seen in to_change.clone() {
            /* One that never answered may have any kernel. The copy tells, and waking such machines goes by the copy of one. */
            let goes = kernel(seen).map_or(how.go == Go::Wake, |kernel| !tried.has(kernel, wanted));
            if goes {
                of_each.entry(kernel(seen)).or_default();
            }
        }
        for seen in to_change.chain(others) {
            let machine = &seen.machine;
            let has_memory = matches!(machine.phase, Phase::Running | Phase::Hibernated) && machine.phase == machine.wanted;
            if has_memory && let Some(machines) = of_each.get_mut(&kernel(seen)) {
                machines.push(machine.clone());
            }
        }
        of_each.retain(|_, machines| !machines.is_empty());
        let mut at_work = JoinSet::new();
        for machines in of_each.into_values() {
            let (fleet, wanted, soak) = (self.clone(), wanted.clone(), how.soak);
            at_work.spawn(async move { fleet.rehearse_on_one_of(&machines, &wanted, soak).await });
        }
        let mut well = true;
        while let Some(done) = at_work.join_next().await {
            let rehearsed = done??;
            if rehearsed.went_well() {
                tried.add(&rehearsed.kernel, wanted);
            } else {
                well = false;
            }
            let _ = says.send(Said::Rehearsed(rehearsed)).await;
        }
        Ok(well)
    }

    /// Any machine of a kernel will do. One may be on its way to sleep or gone by now, and then another is asked.
    async fn rehearse_on_one_of(&self, machines: &[Machine], wanted: &Wanted, soak: Duration) -> Result<Rehearsed> {
        let mut machines = machines.iter().take(ASKED_FOR_A_COPY).peekable();
        while let Some(machine) = machines.next() {
            match self.rehearse(machine, wanted, soak).await {
                Err(_) if machines.peek().is_some() => {}
                done => return done,
            }
        }
        bail!("there is no machine to rehearse on")
    }

    /// Whether the machines that were changed are still well.
    pub(crate) async fn look_again(&self, seen: &mut [Seen]) {
        for seen in seen.iter_mut().filter(|seen| seen.told && seen.standing.is_well()) {
            let Some(before) = seen.report.as_ref().map(|report| report.tainted) else { continue };
            let handle = self.client.machine(&seen.machine.id);
            let why = match agent::look(&handle, &self.service, agent::STILL_THERE_WITHIN).await {
                Ok(report) => hurt(before, report.tainted).map(|what| format!("{what} since the change")),
                /* It may have been put to sleep since, which is no harm. */
                Err(error) => match handle.get().await {
                    Ok(machine) if machine.phase == Phase::Running => Some(format!("it no longer answers: {error:#}")),
                    _ => None,
                },
            };
            if let Some(why) = why {
                seen.standing = Standing::Hurt(why);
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

    #[test]
    fn a_halt_is_one_word_and_not_that_of_another() {
        let (halt, other) = (Halt::default(), Halt::default());
        halt.clone().call();
        assert!(halt.is_called() && !other.is_called());
        assert!(halt == halt.clone() && halt != other);
    }

    #[test]
    fn a_rehearsal_is_for_one_kernel_and_one_set_of_fixes() {
        let (tried, nothing) = (Tried::default(), Wanted::default());
        assert!(tried.has("aa", &nothing), "to have nothing of ours needs no rehearsal");
        tried.add("aa", &nothing);
        assert!(tried.has("aa", &nothing));
    }
}
