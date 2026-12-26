//! Keeping a fleet right by itself: whatever comes, wakes, starts anew or is changed is seen to as virtax says so, and a
//! change of the directory is rolled out.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use hotfix_fix::{Manifest, Trust};
use serde::Serialize;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval};
use virtax::{Error, MachineId, Phase};
use virtax_client::api::cluster::event::What;
use virtax_client::api::cluster::{Event, EventsRequest, changed};

use crate::{Fleet, Go, Halt, Manner, Rehearsed, Rolled, Said, Seen, Standing, Wanted};

const LOOKS_AT_THE_DIRECTORY: Duration = Duration::from_millis(500);
/// Everything is looked at again this often, whatever virtax said or did not say.
const LOOKS_AT_ALL: Duration = Duration::from_secs(30);
/// A machine is looked at more closely for as long as a change of it is on trial. What a fix is no good for may take its
/// time to happen, and by then there may be others to be spared.
const ON_TRIAL_FOR: Duration = Duration::from_secs(60);
const LOOKS_AT_THOSE: Duration = Duration::from_secs(2);
/// How many of them are looked at each time, so that a large fleet is no burden. They take turns.
const AT_A_TIME: usize = 64;
/// A cluster that broke off what it was saying is asked again after this long.
const ASKS_AGAIN: Duration = Duration::from_millis(500);
const HURT: &str = "a machine was hurt";
const REHEARSALS_SHOWN: usize = 8;

/// How everything stands, for whoever looks.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Board {
    pub fixes: Vec<Arc<Manifest>>,
    pub machines: BTreeMap<String, Row>,
    pub rehearsals: VecDeque<Rehearsal>,
    /// Whether a rollout is under way.
    pub rolling: bool,
    /// Why nothing is changed any more until the directory does.
    pub halted: Option<String>,
    /// What is wrong with the directory, while what it said before goes on being wanted.
    pub trouble: Option<String>,
    /// Why the cluster cannot be worked with just now. It is tried again.
    pub cluster: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Row {
    pub name: String,
    pub phase: String,
    pub kernel: Option<String>,
    pub standing: &'static str,
    pub why: String,
    pub in_force: Vec<String>,
    /// How long its processors stood still when it was changed last.
    pub stopped_ns: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Rehearsal {
    pub of: String,
    pub kernel: String,
    pub well: bool,
    pub how: String,
    pub took_ms: u64,
    pub at: u64,
}

impl From<&Seen> for Row {
    fn from(seen: &Seen) -> Self {
        let report = seen.report.as_ref();
        let (standing, why) = match &seen.standing {
            Standing::Right => ("right", ""),
            Standing::Ready => ("ready", ""),
            Standing::Open(why) => ("open", why.as_str()),
            Standing::Not(why) => ("not", why.as_str()),
            Standing::Hurt(why) => ("hurt", why.as_str()),
            Standing::Beyond(why) => ("beyond", why.as_str()),
        };
        let in_force = report.into_iter().flat_map(|report| &report.fixes).filter(|fix| fix.in_force).map(|fix| fix.id.clone());
        Self {
            name: seen.machine.name.clone(),
            phase: seen.machine.phase.to_string(),
            kernel: seen.kernel().map(ToOwned::to_owned),
            standing,
            why: why.to_owned(),
            in_force: in_force.collect(),
            stopped_ns: report.and_then(|report| report.last.as_ref()).map(|last| last.stopped_ns).filter(|&stopped| stopped > 0),
        }
    }
}

impl From<&Rehearsed> for Rehearsal {
    fn from(rehearsed: &Rehearsed) -> Self {
        Self {
            of: rehearsed.of.to_string(),
            kernel: rehearsed.kernel.clone(),
            well: rehearsed.went_well(),
            how: rehearsed.standing.to_string(),
            took_ms: u64::try_from(rehearsed.took.as_millis()).unwrap_or(u64::MAX),
            at: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
        }
    }
}

/// What is known of a machine once it was seen to on its own.
enum Found {
    Gone(MachineId),
    /// It could not be looked at, and is among those looked at later.
    Unknown(MachineId),
    /// With the word that ends what was wanted when it was looked at.
    There(Box<Seen>, Halt),
}

/// Keeps a fleet as a directory says, for as long as it runs.
pub struct Keep {
    pub fleet: Fleet,
    pub directory: PathBuf,
    pub trust: Trust,
    pub manner: Manner,
    pub board: watch::Sender<Board>,
}

struct Now {
    wanted: Wanted,
    /// The directory as it was read last.
    read: Option<Vec<(PathBuf, u64, SystemTime)>>,
    /// How to go about what is wanted now. Its halt is a new one each time that changes.
    manner: Manner,
    /// Whether what is wanted now has been through all machines, a few at first and then more, and did no harm. Until it
    /// has, nobody gets it in another way.
    proven: bool,
    /// Machines that were found not to have it before that.
    waiting: BTreeSet<MachineId>,
    /// Whether all is to be gone through once nothing else is under way.
    due: bool,
    /// What goes through all, one at a time. It ends when this is dropped, as does what sees to single machines.
    rolling: JoinSet<(Halt, Result<Rolled>)>,
    at_work: JoinSet<Found>,
    /// Machines that are being seen to, and whether something more happened to them since that began.
    busy: BTreeMap<MachineId, bool>,
    /// Machines that were changed a moment ago, and until when they are on trial.
    on_trial: VecDeque<(MachineId, Instant)>,
}

impl Now {
    /// Something else is wanted from here on. What is under way for what was wanted before goes no further.
    fn begin_anew(&mut self) {
        self.manner.halt.call();
        self.manner.halt = Halt::default();
        self.proven = false;
        self.waiting.clear();
    }

    /// How far to go with a machine that is seen to on its own.
    fn manner_for_one(&self) -> Manner {
        match (self.wanted.is_empty(), self.proven) {
            /* Before there is anything wanted, nothing is known of what is not. */
            (true, _) => Manner::only(Go::Look),
            (false, false) => Manner::only(Go::Meet),
            (false, true) => self.manner.clone(),
        }
    }

    /// What is wanted has been through all: those that waited for that are free to have it, unless it was no good.
    fn came_through(&mut self, halt: &Halt) -> BTreeSet<MachineId> {
        if *halt != self.manner.halt || halt.is_called() {
            return BTreeSet::new();
        }
        self.proven = true;
        std::mem::take(&mut self.waiting)
    }

    fn changed(&mut self, seen: &Seen) {
        if seen.told && seen.machine.phase == Phase::Running {
            self.on_trial.retain(|(id, _)| *id != seen.machine.id);
            self.on_trial.push_back((seen.machine.id.clone(), Instant::now() + ON_TRIAL_FOR));
        }
    }

    /// Those of them whose turn it is.
    fn next_on_trial(&mut self) -> Vec<MachineId> {
        self.on_trial.retain(|(_, until)| *until > Instant::now());
        let count = self.on_trial.len().min(AT_A_TIME);
        self.on_trial.rotate_left(count);
        self.on_trial.iter().rev().take(count).map(|(id, _)| id.clone()).collect()
    }
}

impl Keep {
    /// # Errors
    ///
    /// When the cluster does not answer at the start. Later on it is waited for.
    pub async fn run(self) -> Result<()> {
        let mut now = Now {
            wanted: Wanted::default(),
            read: None,
            manner: self.manner.clone(),
            proven: false,
            waiting: BTreeSet::new(),
            due: false,
            rolling: JoinSet::new(),
            at_work: JoinSet::new(),
            busy: BTreeMap::new(),
            on_trial: VecDeque::new(),
        };
        let (says, mut said) = mpsc::channel(256);
        let mut events = self.events().await.context("the cluster does not say what happens in it")?;
        let [mut directory, mut all, mut on_trial] = [LOOKS_AT_THE_DIRECTORY, LOOKS_AT_ALL, LOOKS_AT_THOSE].map(interval);
        for each in [&mut directory, &mut all, &mut on_trial] {
            each.set_missed_tick_behavior(MissedTickBehavior::Delay);
        }
        loop {
            tokio::select! {
                event = events.message() => match event {
                    Ok(Some(event)) => self.heard(&event, &mut now),
                    /* What happened until it is heard again is found by looking at everything. */
                    _ => {
                        events = self.events_again().await;
                        now.due = true;
                    }
                },
                Some(said) = said.recv() => self.show(&said, &mut now),
                Some(found) = now.at_work.join_next() => match found {
                    Ok(found) => self.found(found, &mut now),
                    /* Which machine that was is not known any more, so all of them are free to be seen to. */
                    Err(error) => {
                        eprintln!("hotfix itself failed on a machine: {error}");
                        now.busy.clear();
                        now.due = true;
                    }
                },
                Some(rolled) = now.rolling.join_next() => {
                    while let Ok(said) = said.try_recv() {
                        self.show(&said, &mut now);
                    }
                    let (halt, rolled) = rolled.unwrap_or_else(|error| (Halt::default(), Err(error.into())));
                    self.rolled(rolled, &halt, &mut now);
                }
                _ = directory.tick() => self.look_at_the_directory(&mut now),
                _ = all.tick() => now.due = true,
                _ = on_trial.tick() => {
                    for id in now.next_on_trial() {
                        /* What is being seen to is looked at anyway. */
                        if !now.busy.contains_key(&id) {
                            self.see(id, &mut now);
                        }
                    }
                }
            }
            if now.due && now.rolling.is_empty() && !now.wanted.is_empty() {
                now.due = false;
                self.roll(&mut now, &says);
            }
        }
    }

    /// What happens in the cluster from now on.
    async fn events(&self) -> Result<tonic::Streaming<Event>> {
        let request = EventsRequest { after: None, follow: Some(true), machine: None, node: None };
        Ok(self.fleet.client.services().cluster.clone().events(request).await?.into_inner())
    }

    async fn events_again(&self) -> tonic::Streaming<Event> {
        loop {
            tokio::time::sleep(ASKS_AGAIN).await;
            match self.events().await {
                Ok(events) => {
                    self.board.send_modify(|board| board.cluster = None);
                    return events;
                }
                Err(error) => {
                    self.board.send_modify(|board| board.cluster = Some(format!("the cluster does not answer: {error:#}")))
                }
            }
        }
    }

    fn heard(&self, event: &Event, now: &mut Now) {
        let machine = match &event.what {
            Some(What::MachineCreated(one)) => &one.machine,
            Some(What::MachineRemoved(one)) => &one.machine,
            Some(What::MachinePhase(one)) => &one.machine,
            Some(What::Changed(one)) if one.of() == changed::Of::Machine => &one.id,
            _ => return,
        };
        self.see(MachineId::from(machine.clone()), now);
    }

    /// Sees to one machine, beside everything else.
    fn see(&self, id: MachineId, now: &mut Now) {
        if let Some(again) = now.busy.get_mut(&id) {
            *again = true;
            return;
        }
        now.busy.insert(id.clone(), false);
        let (fleet, wanted, how) = (self.fleet.clone(), now.wanted.clone(), now.manner_for_one());
        let halt = now.manner.halt.clone();
        now.at_work.spawn(async move {
            let machine = match fleet.client.machine(&id).get().await {
                Ok(machine) if !crate::copy::is_copy(&machine) => machine,
                Ok(_) | Err(Error::Missing(_)) => return Found::Gone(id),
                Err(error) => {
                    eprintln!("{id} cannot be looked at: {error}");
                    return Found::Unknown(id);
                }
            };
            /* Most are as they should be, and only one that is not has to wait for its turn. */
            let mut seen = fleet.see(machine, &wanted, &Manner::only(how.go.min(Go::Meet))).await;
            let is_to_change = match seen.standing {
                Standing::Not(_) => true,
                Standing::Ready | Standing::Open(_) => how.go == Go::Wake && seen.machine.phase == Phase::Hibernated,
                _ => false,
            };
            if is_to_change && how.may_tell() {
                seen = fleet.see_in_turn(seen.machine, &wanted, &how).await;
            }
            if seen.told && seen.standing.is_well() {
                tokio::time::sleep(how.soak).await;
                seen = fleet.look_again(seen, &wanted).await;
            }
            Found::There(Box::new(seen), halt)
        });
    }

    fn found(&self, found: Found, now: &mut Now) {
        let id = match &found {
            Found::Gone(id) | Found::Unknown(id) => id.clone(),
            Found::There(seen, _) => seen.machine.id.clone(),
        };
        match &found {
            Found::Gone(id) => {
                self.board.send_if_modified(|board| board.machines.remove(id.as_str()).is_some());
            }
            Found::Unknown(_) => {}
            Found::There(seen, halt) => {
                self.row(seen);
                now.changed(seen);
                if seen.untried {
                    /* It has a kernel that nothing was tried on so far. */
                    (now.due, now.proven) = (true, false);
                }
                if !now.proven && matches!(seen.standing, Standing::Not(_)) {
                    now.waiting.insert(id.clone());
                }
                if matches!(seen.standing, Standing::Hurt(_)) {
                    /* Those that have not carried it out yet are to stop trying. Or it was something else that did this,
                     * and what is wanted by now may be just what mends it. */
                    now.due |= *halt != now.manner.halt || !halt.is_called();
                    self.halt(now, halt, HURT);
                }
            }
        }
        if now.busy.remove(&id) == Some(true) {
            self.see(id, now);
        }
    }

    /// Has nothing more come of what is wanted, if that is what was found to be no good, and not something before it.
    fn halt(&self, now: &Now, of: &Halt, why: &str) {
        if *of != now.manner.halt {
            return;
        }
        of.call();
        self.board.send_modify(|board| {
            board.halted.get_or_insert_with(|| why.to_owned());
        });
    }

    fn row(&self, seen: &Seen) {
        self.board.send_modify(|board| {
            board.machines.insert(seen.machine.id.to_string(), Row::from(seen));
        });
    }

    fn show(&self, said: &Said, now: &mut Now) {
        match said {
            Said::Seen(seen) | Said::Spared(seen) => {
                self.row(seen);
                now.changed(seen);
            }
            Said::Rehearsed(rehearsed) => self.board.send_modify(|board| {
                board.rehearsals.push_front(rehearsed.into());
                board.rehearsals.truncate(REHEARSALS_SHOWN);
            }),
        }
    }

    /// Goes through all machines. Once there is a halt they are only looked at, so that what is shown stays true.
    fn roll(&self, now: &mut Now, says: &mpsc::Sender<Said>) {
        let (fleet, wanted, says) = (self.fleet.clone(), now.wanted.clone(), says.clone());
        let (manner, board) = (now.manner.clone(), self.board.clone());
        board.send_modify(|board| board.rolling = !manner.halt.is_called());
        now.rolling.spawn(async move {
            let rolled = async {
                /* Neither keeps anybody from being fixed. */
                let (copies, orders) = tokio::join!(fleet.discard_left_behind(), fleet.forget_orders());
                for error in copies.err().into_iter().chain(orders.err()) {
                    eprintln!("something that is of no use any more is still there: {error:#}");
                }
                let machines = fleet.machines().await?;
                /* That one was removed may have gone unheard. */
                let there = machines.iter().map(|machine| machine.id.as_str()).collect::<BTreeSet<_>>();
                board.send_modify(|board| board.machines.retain(|id, _| there.contains(id.as_str())));
                fleet.roll(machines, &wanted, &manner, &says).await
            };
            (manner.halt.clone(), rolled.await)
        });
    }

    fn rolled(&self, rolled: Result<Rolled>, halt: &Halt, now: &mut Now) {
        let broke_off = match &rolled {
            Ok(rolled) if rolled.hurt > 0 => {
                self.halt(now, halt, HURT);
                None
            }
            Ok(_) if halt.is_called() => {
                self.halt(now, halt, "the rehearsal did not go well");
                None
            }
            Ok(_) => {
                for id in now.came_through(halt) {
                    self.see(id, now);
                }
                None
            }
            /* This is no verdict on the fixes, so all is gone through again before long. */
            Err(error) => Some(format!("the rollout broke off, and is tried again: {error:#}")),
        };
        self.board.send_modify(|board| {
            board.rolling = false;
            board.cluster = broke_off;
        });
    }

    fn look_at_the_directory(&self, now: &mut Now) {
        let there = match self.files() {
            Ok(there) => there,
            Err(error) => return self.trouble(Some(format!("{error:#}"))),
        };
        if now.read.as_ref() == Some(&there) {
            return;
        }
        match Wanted::read(&self.directory, &self.trust) {
            Ok(wanted) if wanted.is_empty() => {
                self.trouble(Some("there is no fix in the directory: what was wanted before still is".into()));
            }
            Ok(wanted) => {
                self.trouble(None);
                /* A file that was only touched, or renamed, is no reason to try again what was no good. */
                if wanted.mark_of_all() != now.wanted.mark_of_all() || now.wanted.is_empty() {
                    now.begin_anew();
                    self.board.send_modify(|board| board.halted = None);
                }
                self.board.send_modify(|board| board.fixes = wanted.manifests().collect());
                (now.wanted, now.due) = (wanted, true);
            }
            Err(error) => self.trouble(Some(format!("{error:#}"))),
        }
        now.read = Some(there);
    }

    fn files(&self) -> Result<Vec<(PathBuf, u64, SystemTime)>> {
        let entries =
            std::fs::read_dir(&self.directory).with_context(|| format!("{} cannot be read", self.directory.display()))?;
        let files = entries.map(|entry| {
            let entry = entry?;
            let about = entry.metadata()?;
            Ok((entry.path(), about.len(), about.modified()?))
        });
        Ok(files.collect::<Result<BTreeSet<_>>>()?.into_iter().collect())
    }

    fn trouble(&self, trouble: Option<String>) {
        self.board.send_if_modified(|board| {
            let new = board.trouble != trouble;
            board.trouble = trouble;
            new
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(number: usize) -> MachineId {
        MachineId::from(format!("mch_{number}"))
    }

    fn now(wanted: Wanted) -> Now {
        Now {
            wanted,
            read: None,
            manner: Manner { halt: Halt::default(), go: Go::Tell, soak: Duration::ZERO, tried: None },
            proven: false,
            waiting: BTreeSet::new(),
            due: false,
            rolling: JoinSet::new(),
            at_work: JoinSet::new(),
            busy: BTreeMap::new(),
            on_trial: VecDeque::new(),
        }
    }

    #[test]
    fn nobody_gets_ahead_of_a_rollout() {
        let mut now = now(Wanted::of_ids(&[("hf_1", "aa")]));
        assert!(!now.manner_for_one().may_tell(), "it has been through nobody yet");
        now.waiting.insert(id(1));
        let before = now.manner.halt.clone();
        assert_eq!(now.came_through(&before).len(), 1);
        assert!(now.manner_for_one().may_tell() && now.waiting.is_empty());

        now.begin_anew();
        now.waiting.insert(id(2));
        assert!(before.is_called() && !now.manner_for_one().may_tell(), "something else is wanted now");
        assert!(now.came_through(&before).is_empty() && !now.proven, "that was the rollout of what was wanted before");

        let halt = now.manner.halt.clone();
        halt.call();
        assert!(now.came_through(&halt).is_empty() && !now.proven, "it did harm");
    }

    #[tokio::test(start_paused = true)]
    async fn those_on_trial_take_turns_and_are_let_go() {
        let mut now = now(Wanted::default());
        now.on_trial = (0..100).map(|number| (id(number), Instant::now() + ON_TRIAL_FOR)).collect();
        let twice = [now.next_on_trial(), now.next_on_trial()].concat();
        assert_eq!(twice.len(), 2 * AT_A_TIME);
        assert_eq!(twice.iter().collect::<BTreeSet<_>>().len(), 100, "each had its turn before any had two");
        tokio::time::advance(ON_TRIAL_FOR).await;
        assert!(now.next_on_trial().is_empty() && now.on_trial.is_empty());
    }
}
