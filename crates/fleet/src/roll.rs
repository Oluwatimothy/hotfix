//! Changing a whole fleet: a copy of one machine first, then a few machines, then more and more of them, and no more at
//! the first sign of harm.

use std::collections::{BTreeMap, BTreeSet};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::timeout;
use virtax::{Machine, Phase};

use crate::copy::is_copy;
use crate::{Fleet, Go, Rehearsed, Seen, Standing, Wanted};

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
/// And this much longer for each fix, which has to be read, checked and loaded first. That keeps a processor busy.
const TURN_FOR_EACH: Duration = Duration::from_millis(10);
/// What a worker still does about a copy once that is gone keeps its processors busy. The first machines to be changed
/// would stand still for longer because of it.
const CLEARED_WITHIN: Duration = Duration::from_millis(500);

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
        wanted.for_kernel(kernel).next().is_none() || self.lock().contains(&(kernel.to_owned(), wanted.mark(kernel)))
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
    /// How far to go with machines that are not as they are wanted.
    pub go: Go,
    /// How long the machines of one wave run on before the next is told.
    pub soak: Duration,
    /// Which kernels have been through a rehearsal; none when nothing is to be rehearsed.
    pub tried: Option<Tried>,
}

impl Manner {
    /// To go so far, and change nothing.
    #[must_use]
    pub fn only(go: Go) -> Self {
        debug_assert!(go < Go::Tell, "that would change something");
        Self { halt: Halt::default(), go, soak: Duration::ZERO, tried: None }
    }

    /// Whether a machine may be told anything now.
    pub(crate) fn may_tell(&self) -> bool {
        self.go >= Go::Tell && !self.halt.is_called()
    }

    /// Whether what is wanted has to be rehearsed on this kernel first.
    pub(crate) fn lacks_rehearsal(&self, kernel: &str, wanted: &Wanted) -> bool {
        self.tried.as_ref().is_some_and(|tried| !tried.has(kernel, wanted))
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

    /// Sees to a machine once it is its turn, if that may change it.
    pub(crate) async fn see_in_turn(&self, machine: Machine, wanted: &Wanted, how: &Manner) -> Seen {
        let turn = self.turn_of(&machine, how).await;
        self.see_for_a_turn(turn, machine, wanted, how).await
    }

    async fn turn_of(&self, machine: &Machine, how: &Manner) -> Option<OwnedSemaphorePermit> {
        if how.go < Go::Tell || machine.phase != Phase::Running {
            return None;
        }
        self.turns.on(machine.on.as_ref()).acquire_owned().await.ok()
    }

    async fn see_for_a_turn(&self, turn: Option<OwnedSemaphorePermit>, machine: Machine, wanted: &Wanted, how: &Manner) -> Seen {
        let long = TURN + TURN_FOR_EACH * u32::try_from(wanted.manifests().count()).unwrap_or(u32::MAX);
        let mut seen = pin!(self.see(machine, wanted, how));
        if let Ok(seen) = timeout(long, &mut seen).await {
            return seen;
        }
        drop(turn);
        seen.await
    }

    /// Sees to many machines at a time, and says how each stands as soon as it is known.
    pub async fn see_all(
        &self,
        machines: Vec<Machine>,
        wanted: &Wanted,
        how: &Manner,
        says: Option<&mpsc::Sender<Said>>,
    ) -> Vec<Seen> {
        let slots = Arc::new(Semaphore::new(AT_ONCE));
        let (mut at_work, mut whose) = (JoinSet::new(), BTreeMap::new());
        for machine in machines {
            let (fleet, wanted, how, slots, its) = (self.clone(), wanted.clone(), how.clone(), slots.clone(), machine.clone());
            let task = at_work.spawn(async move {
                /* The turn first: those that wait for one worker are not to have all the slots. */
                let turn = fleet.turn_of(&machine, &how).await;
                let _slot = slots.acquire().await;
                fleet.see_for_a_turn(turn, machine, &wanted, &how).await
            });
            whose.insert(task.id(), its);
        }
        let mut all = Vec::new();
        while let Some(done) = at_work.join_next_with_id().await {
            let seen = match done {
                Ok((_, seen)) => seen,
                /* A machine that is in no count is one that nobody goes back to. */
                Err(error) => match whose.remove(&error.id()) {
                    Some(machine) => Seen::new(machine, Standing::Not(format!("hotfix itself failed on it: {error}"))),
                    None => continue,
                },
            };
            say(says, Said::Seen(Box::new(seen.clone()))).await;
            all.push(seen);
        }
        all
    }

    /// Looks again at machines that were changed a moment ago, all at a time.
    async fn look_again_at_all(&self, seen: Vec<Seen>, wanted: &Wanted) -> Vec<Seen> {
        let slots = Arc::new(Semaphore::new(AT_ONCE));
        let mut at_work = JoinSet::new();
        for seen in seen {
            let (fleet, wanted, slots) = (self.clone(), wanted.clone(), slots.clone());
            at_work.spawn(async move {
                let _slot = slots.acquire().await;
                fleet.look_again(seen, &wanted).await
            });
        }
        at_work.join_all().await
    }

    /// Gets machines to what is wanted. First every one of them is only asked how it stands. For each kernel among
    /// those that are to change, a copy of one machine goes through it all, and if that does not go well, no machine is
    /// touched. Then those that run, or are woken, are changed in waves that grow. Each is looked at again once it has
    /// run on, and the next wave goes only if the kernels of all before it are well. Those that go on sleeping come last:
    /// they run nothing until they wake.
    ///
    /// # Errors
    ///
    /// When the cluster does not answer, or a copy cannot be made.
    pub async fn roll(&self, machines: Vec<Machine>, wanted: &Wanted, how: &Manner, says: &mpsc::Sender<Said>) -> Result<Rolled> {
        let rolled = self.roll_on(machines, wanted, how, says).await;
        /* What was no good for one is not to come to another later on, as that wakes or as a task of it leaves. */
        if how.halt.is_called() {
            self.withdraw(wanted).await.context("some machines could not be told to stop trying")?;
        }
        rolled
    }

    async fn roll_on(&self, machines: Vec<Machine>, wanted: &Wanted, how: &Manner, says: &mpsc::Sender<Said>) -> Result<Rolled> {
        let mut rolled = Rolled::default();
        let (awake, asleep) = machines.into_iter().partition::<Vec<_>, _>(|machine| machine.phase == Phase::Running);
        let (meet, look) = (Manner::only(Go::Meet), Manner::only(Go::Look));
        let (awake, asleep) = tokio::join!(self.see_all(awake, wanted, &meet, None), self.see_all(asleep, wanted, &look, None));
        let to_change =
            |seen: Vec<Seen>| seen.into_iter().partition::<Vec<_>, _>(|seen| matches!(seen.standing, Standing::Not(_)));
        let ((mut awake, mut done), (mut asleep, also_done)) = (to_change(awake), to_change(asleep));
        done.extend(also_done);
        for seen in &done {
            rolled.count(&seen.standing);
            say(Some(says), Said::Seen(Box::new(seen.clone()))).await;
        }
        if rolled.hurt > 0 {
            how.halt.call();
        }
        if how.go >= Go::Wake {
            awake.extend(asleep.extract_if(.., |seen| seen.machine.phase == Phase::Hibernated));
        }

        /* Which kernel a machine has may come out only now, and a kernel nobody knew of needs a rehearsal of its own. */
        for last in [false, true] {
            if let Some(tried) = &how.tried
                && !how.halt.is_called()
                && !self.rehearse_for(awake.iter().chain(&asleep), &done, wanted, how, tried, says).await?
            {
                how.halt.call();
            }
            let mut left = std::mem::take(&mut awake).into_iter();
            for wave in waves(left.len()) {
                if how.halt.is_called() {
                    break;
                }
                let machines = left.by_ref().take(wave).map(|seen| seen.machine).collect();
                let mut seen = self.see_all(machines, wanted, how, Some(says)).await;
                if seen.iter().any(|seen| seen.told) {
                    tokio::time::sleep(how.soak).await;
                    seen = self.look_again_at_all(seen, wanted).await;
                }
                for seen in seen {
                    if seen.untried && !last {
                        awake.push(seen);
                        continue;
                    }
                    if matches!(seen.standing, Standing::Hurt(_)) {
                        how.halt.call();
                        say(Some(says), Said::Seen(Box::new(seen.clone()))).await;
                    }
                    rolled.count(&seen.standing);
                }
            }
            awake.extend(left);
            if awake.is_empty() || how.halt.is_called() {
                break;
            }
        }
        if how.halt.is_called() {
            for seen in awake.into_iter().chain(asleep) {
                rolled.spared += 1;
                say(Some(says), Said::Spared(Box::new(seen))).await;
            }
            return Ok(rolled);
        }
        let asleep = asleep.into_iter().map(|seen| seen.machine).collect();
        let seen = self.see_all(asleep, wanted, how, Some(says)).await;
        seen.iter().for_each(|seen| rolled.count(&seen.standing));
        Ok(rolled)
    }

    /// Rehearses on a copy of one machine of each kernel that has not been tried yet, all at once. Whether all went well.
    /// To be copied holds a machine that runs still for a tenth of a second or so, a hundred times what the change itself
    /// does, and one that sleeps for nothing. So one that sleeps goes first, and then the one with the least memory.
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
            let goes = seen.kernel().map_or(how.go == Go::Wake, |kernel| !tried.has(kernel, wanted));
            if goes {
                of_each.entry(seen.kernel()).or_default();
            }
        }
        for seen in to_change.chain(others) {
            let machine = &seen.machine;
            let has_memory = matches!(machine.phase, Phase::Running | Phase::Hibernated) && machine.phase == machine.wanted;
            if has_memory && let Some(machines) = of_each.get_mut(&seen.kernel()) {
                machines.push(machine.clone());
            }
        }
        of_each.retain(|_, machines| !machines.is_empty());
        for machines in of_each.values_mut() {
            machines.sort_by_key(|machine| (machine.phase == Phase::Running, machine.shape.memory));
        }
        let mut at_work = JoinSet::new();
        for machines in of_each.into_values() {
            let (fleet, wanted, soak) = (self.clone(), wanted.clone(), how.soak);
            at_work.spawn(async move { fleet.rehearse_on_one_of(&machines, &wanted, soak).await });
        }
        let (mut well, mut failed, any) = (true, None, !at_work.is_empty());
        /* Whatever comes of one, the others are waited for: each has a copy to take away. */
        while let Some(done) = at_work.join_next().await {
            let rehearsed = match done.map_err(Into::into).and_then(|done| done) {
                Ok(rehearsed) => rehearsed,
                Err(error) => {
                    failed.get_or_insert(error);
                    continue;
                }
            };
            if rehearsed.went_well() {
                tried.add(&rehearsed.kernel, wanted);
            } else {
                well = false;
            }
            say(Some(says), Said::Rehearsed(rehearsed)).await;
        }
        if any && well {
            tokio::time::sleep(CLEARED_WITHIN).await;
        }
        match failed {
            /* That one went badly is the more important of the two. */
            Some(error) if well => Err(error),
            _ => Ok(well),
        }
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
}

/// Whoever is no longer there to be told does not hold anything up.
async fn say(says: Option<&mpsc::Sender<Said>>, what: Said) {
    if let Some(says) = says {
        let _ = says.send(what).await;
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
