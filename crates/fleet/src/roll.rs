//! Changing a whole fleet: a copy of one machine first, then a few machines, then more and more of them, and no more at
//! the first sign of harm.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Result, anyhow};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};
use virtax::{Machine, MachineId, Phase};

use crate::copy::is_copy;
use crate::{AT_ONCE, Fleet, Go, Rehearsed, Seen, Standing, Wanted, each, within};

const FIRST: usize = 1;
const GROWS: usize = 4;
/// Waves of one kernel in a row that nobody came out of with what is wanted, before the others are left alone.
const IN_VAIN: usize = 3;
/// How often one machine may come back from a wave without having been told anything, for its kernel was another than was
/// thought.
const RETURNS: usize = 5;
/// Machines of one kernel that are asked for a copy, before it is given up to have one. One that takes this long is
/// waiting for something that the next would wait for as well.
const ASKED_FOR_A_COPY: usize = 3;
const ASKS_ANOTHER_WITHIN: Duration = Duration::from_secs(10);
/// To be copied holds a machine still for a moment, so one kernel that no copy can be had of is not tried all the time.
const COPIES_AGAIN: Duration = Duration::from_secs(300);
/// The longest that a cluster takes to say which machines it has.
const LISTED_WITHIN: Duration = Duration::from_secs(60);
/// A machine stands still until the last of its processors has stopped, and they stop late where many machines want the
/// processors of one worker. So the machines of a worker are changed in turn. Few take longer than this, and one that
/// does, because a task of it is where the change goes, does not keep the others waiting.
const TURN: Duration = Duration::from_secs(1);
/// And this much longer for each fix, which has to be read, checked and loaded first. That keeps a processor busy.
const TURN_FOR_EACH: Duration = Duration::from_millis(10);
/// What a worker still does about a copy once that is gone keeps its processors busy. The first machines to be changed
/// would stand still for longer because of it.
const CLEARED_WITHIN: Duration = Duration::from_millis(500);
const OTHERS_FIRST: &str = "a few others with its kernel go first";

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
    /// A machine that is to change, as it was found.
    Found(Box<Seen>),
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

/// Which kernels have been seen to do well with which fixes, on a copy of a machine or on one that has them.
#[derive(Clone, Debug, Default)]
pub struct Tried(Arc<Mutex<Trials>>);

#[derive(Debug, Default)]
struct Trials {
    well: BTreeSet<(String, String)>,
    /// Those that no copy could be made of: when that was, and why.
    failed: BTreeMap<(String, String), (Instant, String)>,
}

impl Tried {
    #[must_use]
    pub fn has(&self, kernel: &str, wanted: &Wanted) -> bool {
        /* To take fixes away again is part of every rehearsal. */
        wanted.asks_nothing_of(kernel) || self.lock().well.contains(&(kernel.to_owned(), wanted.mark(kernel)))
    }

    fn add(&self, kernel: &str, wanted: &Wanted) {
        self.lock().well.insert((kernel.to_owned(), wanted.mark(kernel)));
    }

    fn failed(&self, kernel: &str, wanted: &Wanted, why: &str) {
        self.lock().failed.insert((kernel.to_owned(), wanted.mark(kernel)), (Instant::now(), why.to_owned()));
    }

    /// Why no copy could be made a while ago, if it is too soon to try that again.
    fn just_failed(&self, kernel: &str, wanted: &Wanted) -> Option<String> {
        let trials = self.lock();
        let (when, why) = trials.failed.get(&(kernel.to_owned(), wanted.mark(kernel)))?;
        (when.elapsed() < COPIES_AGAIN).then(|| why.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Trials> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// How many more machines of each kernel may be told what is wanted. Each clone is the same one. Whatever it is that
/// sees to a machine, a fix gets to it only with this.
#[derive(Clone, Debug, Default)]
pub struct Leave(Arc<Mutex<BTreeMap<String, usize>>>);

impl Leave {
    const FOR_ALL: usize = usize::MAX;

    fn give(&self, kernel: &str, count: usize) {
        self.lock().insert(kernel.to_owned(), count);
    }

    fn is_there(&self, kernel: &str) -> bool {
        self.lock().get(kernel).is_some_and(|&left| left > 0)
    }

    fn is_for_all(&self, kernel: &str) -> bool {
        self.lock().get(kernel) == Some(&Self::FOR_ALL)
    }

    /// Whether one more machine may be told. That is one less from here on.
    fn take(&self, kernel: &str) -> bool {
        match self.lock().get_mut(kernel) {
            None | Some(0) => return false,
            Some(&mut Self::FOR_ALL) => {}
            Some(left) => *left -= 1,
        }
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, usize>> {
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
    /// Which machines may be told; none when that is for nobody else to say. A rollout has its own for each wave, and
    /// gives leave here for the kernels that it has been through.
    pub leave: Option<Leave>,
}

impl Manner {
    /// To go so far, and change nothing.
    #[must_use]
    pub fn only(go: Go) -> Self {
        debug_assert!(go < Go::Tell, "that would change something");
        Self { halt: Halt::default(), go, soak: Duration::ZERO, tried: None, leave: None }
    }

    /// Why no machine with this kernel may be told now, if that is so.
    pub(crate) fn holds_back(&self, kernel: &str, wanted: &Wanted) -> Option<&'static str> {
        if self.halt.is_called() {
            Some("nothing more is changed")
        } else if self.tried.as_ref().is_some_and(|tried| !tried.has(kernel, wanted)) {
            Some("its kernel has not been through a rehearsal of this")
        } else if self.leave.as_ref().is_some_and(|leave| !wanted.asks_nothing_of(kernel) && !leave.is_there(kernel)) {
            Some(OTHERS_FIRST)
        } else {
            None
        }
    }

    /// The same when one is about to be told, which counts.
    pub(crate) fn takes_leave(&self, kernel: &str, wanted: &Wanted) -> Option<&'static str> {
        self.holds_back(kernel, wanted).or_else(|| {
            /* Others may take the last of it at the same time. */
            let may = self.leave.as_ref().is_none_or(|leave| wanted.asks_nothing_of(kernel) || leave.take(kernel));
            (!may).then_some(OTHERS_FIRST)
        })
    }
}

impl Fleet {
    /// Every machine of the cluster, but for the copies that a rehearsal has running.
    ///
    /// # Errors
    ///
    /// When the cluster does not answer.
    pub async fn machines(&self) -> Result<Vec<Machine>> {
        let list = async { self.client.machines().list().await };
        let mut machines = within(LISTED_WITHIN, "the machines cannot be listed", list).await?;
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
            if matches!(seen.standing, Standing::Hurt(_)) && how.go >= Go::Tell {
                how.halt.call();
            }
            /* One that was held back is not done with yet. */
            if !seen.held {
                say(says, Said::Seen(Box::new(seen.clone()))).await;
            }
            all.push(seen);
        }
        all
    }

    /// Gets machines to what is wanted. First every one of them is only asked how it stands. For each kernel among
    /// those that are to change, a copy of one machine goes through it all, and if that does not go well, no machine is
    /// touched. Then those that run, or are woken, are changed in waves. Each kernel has its own, as it has its own
    /// fixes, and they grow only as machines come out of them that have what is wanted and are well. After each wave
    /// all that were changed so far are looked at again. Those that go on sleeping come last: they run nothing until
    /// they wake.
    pub async fn roll(&self, machines: Vec<Machine>, wanted: &Wanted, how: &Manner, says: &mpsc::Sender<Said>) -> Rolled {
        let mut rollout = self.roll_on(machines, wanted, how, says).await;
        /* What was no good for one is not to come to another later on, as that wakes or as a task of it leaves. */
        if rollout.is_over(how) {
            match self.withdraw(wanted).await {
                Ok(machines) => rollout.go_without(&machines),
                Err(error) => eprintln!("machines may still find their orders as they wake: {error:#}"),
            }
        }
        rollout.end(how, says).await
    }

    async fn roll_on(&self, machines: Vec<Machine>, wanted: &Wanted, how: &Manner, says: &mpsc::Sender<Said>) -> Rollout {
        let mut found = self.see_all(machines, wanted, &Manner::only(Go::Meet), None).await;
        /* Those that were told before and could not be changed so far come last, or they would keep the others from it. */
        found.sort_by_key(|seen| seen.is_trying(wanted));
        let mut rollout = Rollout::default();
        for seen in found {
            let is_to_change = seen.is_to_change(how.go);
            let said = if is_to_change { Said::Found } else { Said::Seen };
            say(Some(says), said(Box::new(seen.clone()))).await;
            if !is_to_change {
                rollout.is_done(seen);
            } else {
                rollout.is_left(seen, how.go);
            }
        }
        loop {
            self.go_in_waves(&mut rollout, wanted, how, says).await;
            if rollout.is_over(how) || !self.lay_ready(&mut rollout, wanted, how, says).await {
                return rollout;
            }
        }
    }

    /// Changes machines for as long as there are any that may be.
    async fn go_in_waves(&self, rollout: &mut Rollout, wanted: &Wanted, how: &Manner, says: &mpsc::Sender<Said>) {
        while !rollout.is_over(how) {
            if !self.rehearse_what_lacks_it(rollout, wanted, how, says).await {
                return how.halt.call();
            }
            let (wave, leave) = rollout.next_wave(how.leave.as_ref());
            if wave.is_empty() {
                if self.ask_once_more(rollout, wanted, how, says).await {
                    continue;
                }
                return;
            }
            /* Some may have gone to sleep since they were found. */
            let wave = self.as_they_are_now(wave).await.into_iter();
            let (wave, asleep) = wave.partition::<Vec<_>, _>(|seen| goes_in_waves(seen, how.go));
            rollout.asleep.extend(asleep);
            let machines = wave.into_iter().map(|seen| seen.machine).collect();
            let wave = self.see_all(machines, wanted, &Manner { leave: Some(leave), ..how.clone() }, Some(says)).await;
            let told =
                wave.iter().filter(|seen| seen.told.is_some()).map(|seen| seen.machine.id.clone()).collect::<BTreeSet<_>>();
            for seen in wave {
                if !rollout.goes_again(&seen, how.go) {
                    if seen.held {
                        say(Some(says), Said::Seen(Box::new(seen.clone()))).await;
                    }
                    rollout.is_done(seen);
                }
            }
            if told.is_empty() {
                continue;
            }
            if !how.halt.is_called() {
                tokio::time::sleep(how.soak).await;
            }
            self.look_back(rollout, wanted, says).await;
            rollout.came_out(&told);
        }
    }

    /// Asks those that run and did not answer once more, all at a time and only now, for nobody else to wait for them.
    /// Whether there are any to be changed among them.
    async fn ask_once_more(&self, rollout: &mut Rollout, wanted: &Wanted, how: &Manner, says: &mpsc::Sender<Said>) -> bool {
        let silent = self.as_they_are_now(std::mem::take(&mut rollout.silent)).await;
        let machines = silent.into_iter().map(|seen| seen.machine).collect();
        let mut any = false;
        for seen in self.see_all(machines, wanted, &Manner::only(Go::Meet), None).await {
            if !seen.is_to_change(how.go) || (seen.machine.phase == Phase::Running && seen.report.is_none()) {
                say(Some(says), Said::Seen(Box::new(seen.clone()))).await;
                rollout.is_done(seen);
            } else {
                any = true;
                rollout.is_left(seen, how.go);
            }
        }
        any
    }

    /// Looks again at every machine that has been changed so far, and not only at the last: harm may take its time.
    async fn look_back(&self, rollout: &mut Rollout, wanted: &Wanted, says: &mpsc::Sender<Said>) {
        let changed = rollout.done.extract_if(.., |_, seen| seen.told.is_some()).map(|(_, seen)| seen).collect::<Vec<_>>();
        let looked_at = each(changed, |before| {
            let (fleet, wanted) = (self.clone(), wanted.clone());
            async move { (before.standing.clone(), fleet.look_again(before, &wanted).await) }
        });
        for (before, seen) in looked_at.await {
            let Some(seen) = seen else { continue };
            if seen.standing != before {
                say(Some(says), Said::Seen(Box::new(seen.clone()))).await;
            }
            rollout.is_done(seen);
        }
    }

    /// Has those that go on sleeping find their orders as they wake. Whether some have woken since they were found, and are
    /// to go in waves like the others that run.
    async fn lay_ready(&self, rollout: &mut Rollout, wanted: &Wanted, how: &Manner, says: &mpsc::Sender<Said>) -> bool {
        let leave = Leave::default();
        for kernel in wanted.kernels().into_iter().filter(|kernel| rollout.held_back(kernel).is_none()) {
            leave.give(kernel, Leave::FOR_ALL);
        }
        let asleep = self.as_they_are_now(std::mem::take(&mut rollout.asleep)).await;
        let (mut awake, asleep) = asleep.into_iter().partition::<Vec<_>, _>(|seen| goes_in_waves(seen, how.go));
        let machines = asleep.into_iter().map(|seen| seen.machine).collect();
        for mut seen in self.see_all(machines, wanted, &Manner { leave: Some(leave), ..how.clone() }, Some(says)).await {
            if !seen.held {
                rollout.is_done(seen);
            } else if how.halt.is_called() {
                rollout.asleep.push(seen);
            } else if goes_in_waves(&seen, how.go) {
                awake.push(seen);
            } else {
                if let Some(why) = seen.kernel().and_then(|kernel| rollout.held_back(kernel)) {
                    seen.standing = Standing::Not(why.to_owned());
                }
                say(Some(says), Said::Seen(Box::new(seen.clone()))).await;
                rollout.is_done(seen);
            }
        }
        let any = !awake.is_empty();
        awake.into_iter().for_each(|seen| rollout.is_left(seen, how.go));
        any
    }

    /// The same machines as virtax has them by now, without those that are gone.
    async fn as_they_are_now(&self, machines: Vec<Seen>) -> Vec<Seen> {
        let now = each(machines, |mut seen| {
            let fleet = self.clone();
            async move {
                match fleet.now(&seen.machine.id).await {
                    Ok(now) => seen.machine = now?,
                    Err(error) => eprintln!("{} cannot be looked at: {error:#}", seen.machine.id),
                }
                Some(seen)
            }
        });
        now.await.into_iter().flatten().collect()
    }

    /// Rehearses for every kernel that has machines to change and has not been tried yet, all at once. Whether nothing went
    /// badly. A kernel that no copy can be had of keeps only its own machines waiting: that is no verdict on the fixes.
    async fn rehearse_what_lacks_it(
        &self,
        rollout: &mut Rollout,
        wanted: &Wanted,
        how: &Manner,
        says: &mpsc::Sender<Said>,
    ) -> bool {
        let Some(tried) = &how.tried else { return true };
        let (mut at_work, mut has_one) = (JoinSet::new(), BTreeSet::new());
        for (kernel, machines) in rollout.to_rehearse_on(wanted, tried) {
            if !machines.is_empty() {
                has_one.insert(kernel.clone());
            }
            if let Some(why) = tried.just_failed(&kernel, wanted) {
                rollout.of(Some(&kernel)).stuck = Some(why);
                continue;
            }
            let (fleet, wanted, soak) = (self.clone(), wanted.clone(), how.soak);
            at_work.spawn(async move {
                let rehearsed = fleet.rehearse_on_one_of(&kernel, &machines, &wanted, soak).await;
                (kernel, rehearsed)
            });
        }
        let (mut well, mut any) = (true, false);
        /* Whatever comes of one, the others are waited for: each has a copy to take away. */
        while let Some(done) = at_work.join_next().await {
            match done {
                Ok((kernel, Ok(rehearsed))) => {
                    any = true;
                    well &= rehearsed.went_well();
                    if rehearsed.went_well() {
                        tried.add(&kernel, wanted);
                    }
                    say(Some(says), Said::Rehearsed(rehearsed)).await;
                }
                Ok((kernel, Err(error))) => {
                    let why = format!("its kernel cannot be rehearsed on: {error:#}");
                    /* Where there was none to copy, there may be one at any moment. */
                    if has_one.contains(&kernel) {
                        tried.failed(&kernel, wanted, &why);
                    }
                    rollout.of(Some(&kernel)).stuck = Some(why);
                }
                Err(error) => {
                    eprintln!("hotfix itself failed at a rehearsal: {error}");
                    well = false;
                }
            }
        }
        if any && well {
            tokio::time::sleep(CLEARED_WITHIN).await;
        }
        well
    }

    /// Any machine with this kernel will do. One may be on its way to sleep or gone by now, or have started anew with
    /// another kernel while nobody looked, and then the next is asked.
    async fn rehearse_on_one_of(&self, kernel: &str, machines: &[Machine], wanted: &Wanted, soak: Duration) -> Result<Rehearsed> {
        let begun = Instant::now();
        let mut why = anyhow!("no machine that has it is awake or asleep, for a copy to be made of");
        for machine in machines.iter().take(ASKED_FOR_A_COPY) {
            match self.rehearse(machine, wanted, soak).await {
                Ok(rehearsed) if rehearsed.kernel == kernel || !rehearsed.went_well() => return Ok(rehearsed),
                Ok(_) => why = anyhow!("a copy of {} has another one", machine.id),
                Err(error) => why = error,
            }
            if begun.elapsed() > ASKS_ANOTHER_WITHIN {
                break;
            }
        }
        Err(why)
    }
}

/// Whether a machine is one of those that change as they run, a few at first and then more.
fn goes_in_waves(seen: &Seen, go: Go) -> bool {
    seen.machine.phase == Phase::Running || (go >= Go::Wake && seen.machine.phase == Phase::Hibernated)
}

/// The machines of one kernel that a rollout has to change.
#[derive(Debug, Default)]
struct OfOneKernel {
    left: VecDeque<Seen>,
    /// How many have what is wanted by now, and are well.
    well: usize,
    /// How many waves in a row did not add to them, though machines were told.
    in_vain: usize,
    /// Why no more of them are told.
    stuck: Option<String>,
}

impl OfOneKernel {
    /// How many go next: 1, then 4, 16 and so on, for as long as all before them have it and are well.
    fn next(&self) -> usize {
        if self.stuck.is_some() { 0 } else { self.well.saturating_mul(GROWS - 1).saturating_add(FIRST) }
    }

    /// Takes note of a wave: how many have it by now, and whether any of the last could not be changed.
    fn came_out(&mut self, well: usize, any_not: bool) {
        self.in_vain = if well <= self.well && any_not { self.in_vain + 1 } else { 0 };
        self.well = well;
        if self.in_vain >= IN_VAIN {
            self.stuck = Some("the last ones with its kernel that were told could not be changed".into());
        }
    }

    /// Why others with this kernel do not get it either, if that is so.
    fn held_back(&self) -> Option<&str> {
        let none = (self.well == 0 && self.in_vain > 0).then_some("nobody with its kernel that was told could be changed yet");
        self.stuck.as_deref().or(none)
    }
}

/// How far a rollout has got.
#[derive(Debug, Default)]
struct Rollout {
    /// The machines that are to be changed next, by their kernels. Nobody knows the kernel of one that slept before it was
    /// ever asked.
    kernels: BTreeMap<Option<String>, OfOneKernel>,
    /// Those that run and do not answer. Nobody knows what they have, whatever it was when they did.
    silent: Vec<Seen>,
    /// Those that sleep and go on doing so, and those that are stopped.
    asleep: Vec<Seen>,
    done: BTreeMap<MachineId, Seen>,
    /// How often each came back from a wave without having been told anything.
    returned: BTreeMap<MachineId, usize>,
}

impl Rollout {
    fn of(&mut self, kernel: Option<&str>) -> &mut OfOneKernel {
        self.kernels.entry(kernel.map(ToOwned::to_owned)).or_default()
    }

    /// It is to be changed, with those that are like it.
    fn is_left(&mut self, seen: Seen, go: Go) {
        if !goes_in_waves(&seen, go) {
            self.asleep.push(seen);
        } else if seen.machine.phase == Phase::Running && seen.report.is_none() {
            self.silent.push(seen);
        } else {
            self.of(seen.kernel()).left.push_back(seen);
        }
    }

    fn is_done(&mut self, seen: Seen) {
        self.done.insert(seen.machine.id.clone(), seen);
    }

    fn is_any_hurt(&self) -> bool {
        self.done.values().any(|seen| matches!(seen.standing, Standing::Hurt(_)))
    }

    /// Whether nothing more is to be changed. The first machine that was hurt sees to that, however it was found.
    fn is_over(&self, how: &Manner) -> bool {
        if self.is_any_hurt() {
            how.halt.call();
        }
        how.halt.is_called()
    }

    /// The order that lay ready for these has been taken away again, and they are as they were.
    fn go_without(&mut self, machines: &BTreeSet<MachineId>) {
        let is_ready =
            |seen: &Seen| seen.machine.phase != Phase::Running && matches!(seen.standing, Standing::Ready | Standing::Open(_));
        for (_, mut seen) in self.done.extract_if(.., |id, seen| machines.contains(id) && is_ready(seen)) {
            seen.standing = Standing::Not("its order was taken away again".into());
            self.asleep.push(seen);
        }
    }

    /// Why those that sleep with this kernel do not get their orders, if that is so. Where none runs with it, the
    /// rehearsal alone has to do.
    fn held_back(&self, kernel: &str) -> Option<&str> {
        self.kernels.get(&Some(kernel.to_owned()))?.held_back()
    }

    /// The kernels that lack a rehearsal and have a machine waiting for it, with the machines that a copy can be made of.
    /// To be copied holds a machine that runs still for a tenth of a second or so, a hundred times what the change itself
    /// does, and one that sleeps for nothing. So one that sleeps goes first, and then the one with the least memory.
    fn to_rehearse_on(&self, wanted: &Wanted, tried: &Tried) -> BTreeMap<String, Vec<Machine>> {
        let waiting = self.kernels.values().flat_map(|of| &of.left).chain(&self.asleep);
        let lacking = waiting.clone().filter_map(Seen::kernel).filter(|kernel| {
            let is_stuck = self.kernels.get(&Some((*kernel).to_owned())).is_some_and(|of| of.stuck.is_some());
            !is_stuck && !tried.has(kernel, wanted)
        });
        let mut of_each = lacking.map(|kernel| (kernel.to_owned(), Vec::new())).collect::<BTreeMap<_, _>>();
        for seen in waiting.chain(self.done.values()) {
            let machine = &seen.machine;
            let has_memory = matches!(machine.phase, Phase::Running | Phase::Hibernated) && machine.phase == machine.wanted;
            if has_memory && let Some(machines) = seen.kernel().and_then(|kernel| of_each.get_mut(kernel)) {
                machines.push(machine.clone());
            }
        }
        for machines in of_each.values_mut() {
            machines.sort_by_key(|machine| (machine.phase == Phase::Running, machine.shape.memory));
        }
        of_each
    }

    /// The machines that go next, and how many of each kernel may be told among them. `through` has the kernels that a
    /// rollout of the same has been through before, and those need no waves any more.
    fn next_wave(&mut self, through: Option<&Leave>) -> (Vec<Seen>, Leave) {
        let (mut wave, leave, mut spare) = (Vec::new(), Leave::default(), 0);
        for (kernel, of) in &mut self.kernels {
            let Some(kernel) = kernel else { continue };
            let is_through = of.stuck.is_none() && through.is_some_and(|leave| leave.is_for_all(kernel));
            let next = if is_through { Leave::FOR_ALL } else { of.next() };
            let goes = next.min(of.left.len());
            leave.give(kernel, next);
            wave.extend(of.left.drain(..goes));
            spare = spare.max(next - goes);
        }
        /* Those that nobody knows the kernel of come last. They have to wake to be asked, and are told if there is leave left
         * for the kernel that they turn out to have. */
        if let Some(unknown) = self.kernels.get_mut(&None).filter(|_| wave.is_empty()) {
            wave.extend(unknown.left.drain(..spare.max(FIRST).min(unknown.left.len())));
        }
        (wave, leave)
    }

    /// Whether a machine that comes out of a wave is to go in another. One that was held back does, with those that have
    /// the kernel that it turned out to have.
    fn goes_again(&mut self, seen: &Seen, go: Go) -> bool {
        if !seen.held {
            return false;
        }
        let returned = self.returned.entry(seen.machine.id.clone()).or_default();
        *returned += 1;
        let again = *returned <= RETURNS;
        if again {
            self.is_left(seen.clone(), go);
        }
        again
    }

    /// Counts, for each kernel, what came of a wave that `told` was in.
    fn came_out(&mut self, told: &BTreeSet<MachineId>) {
        for (kernel, of) in &mut self.kernels {
            let its = self.done.values().filter(|seen| seen.told.is_some() && seen.kernel() == kernel.as_deref());
            let any_not = its.clone().any(|seen| matches!(seen.standing, Standing::Not(_)) && told.contains(&seen.machine.id));
            of.came_out(its.filter(|seen| seen.standing.is_well()).count(), any_not);
        }
    }

    /// What came of it all. The kernels that it has been through are free for machines that are still to come.
    async fn end(mut self, how: &Manner, says: &mpsc::Sender<Said>) -> Rolled {
        let (halted, mut spared) = (how.halt.is_called(), std::mem::take(&mut self.asleep));
        spared.append(&mut self.silent);
        for (kernel, of) in std::mem::take(&mut self.kernels) {
            if halted {
                spared.extend(of.left);
                continue;
            }
            if let (Some(kernel), Some(leave)) = (&kernel, &how.leave)
                && of.well > 0
                && of.stuck.is_none()
            {
                leave.give(kernel, Leave::FOR_ALL);
            }
            /* There are some left only of a kernel that is stuck. */
            let why = of.stuck.unwrap_or_default();
            for mut seen in of.left {
                seen.standing = Standing::Not(why.clone());
                say(Some(says), Said::Seen(Box::new(seen.clone()))).await;
                self.is_done(seen);
            }
        }
        let mut rolled = Rolled { spared: spared.len(), ..Rolled::default() };
        for seen in spared {
            say(Some(says), Said::Spared(Box::new(seen))).await;
        }
        self.done.values().for_each(|seen| rolled.count(&seen.standing));
        rolled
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
    fn waves_grow_only_as_machines_come_out_of_them_well() {
        let mut of = OfOneKernel::default();
        let mut waves = Vec::new();
        while of.well < 100 {
            let goes = of.next().min(100 - of.well);
            waves.push(goes);
            of.came_out(of.well + goes, false);
        }
        assert_eq!(waves, [1, 4, 16, 64, 15]);

        let mut of = OfOneKernel::default();
        of.came_out(0, true);
        assert_eq!((of.next(), of.held_back().is_some()), (1, true), "one that could not be changed proves nothing");
        of.came_out(1, false);
        assert_eq!((of.next(), of.held_back()), (4, None));
        for _ in 0..IN_VAIN {
            assert_eq!(of.next(), 4);
            of.came_out(1, true);
        }
        assert!(of.next() == 0 && of.held_back().is_some(), "that goes on for so long only");
    }

    #[test]
    fn leave_is_for_so_many_of_one_kernel() {
        let (leave, wanted) = (Leave::default(), Wanted::of_ids(&[("hf_1", "aa"), ("hf_2", "bb")]));
        let how = Manner { leave: Some(leave.clone()), ..Manner::only(Go::Meet) };
        assert!(how.takes_leave("aa", &wanted).is_some(), "nobody has given any");
        leave.give("aa", 2);
        assert!(how.holds_back("aa", &wanted).is_none() && how.holds_back("aa", &wanted).is_none(), "to ask takes none");
        assert_eq!([(); 3].map(|()| how.takes_leave("aa", &wanted).is_none()), [true, true, false]);
        assert!(how.takes_leave("bb", &wanted).is_some());
        assert!(how.takes_leave("cc", &wanted).is_none(), "nothing is wanted of that one, and to have nothing needs no leave");
        leave.give("bb", Leave::FOR_ALL);
        assert!((0..9).all(|_| how.takes_leave("bb", &wanted).is_none()) && leave.is_for_all("bb"));
        how.halt.call();
        assert!(how.takes_leave("bb", &wanted).is_some() && how.takes_leave("cc", &wanted).is_some());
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
