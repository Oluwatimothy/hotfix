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
use virtax::{MachineId, Phase};
use virtax_client::api::cluster::event::What;
use virtax_client::api::cluster::{Event, EventsRequest, changed};

use crate::machine::ON_TRIAL_FOR;
use crate::{Fleet, Go, Halt, Leave, Manner, Rehearsed, Rolled, Said, Seen, Standing, Wanted, within};

const LOOKS_AT_THE_DIRECTORY: Duration = Duration::from_millis(500);
/// Everything is looked at again this often, whatever virtax said or did not say.
const LOOKS_AT_ALL: Duration = Duration::from_secs(30);
/// A machine is looked at more closely for as long as a change of it is on trial. What a fix is no good for may take its
/// time to happen, and by then there may be others to be spared.
const LOOKS_AT_THOSE: Duration = Duration::from_secs(2);
/// How many of them are looked at each time, so that a large fleet is no burden. They take turns.
const AT_A_TIME: usize = 64;
/// A cluster that broke off what it was saying is asked again after this long.
const ASKS_AGAIN: Duration = Duration::from_millis(500);
/// The longest that a rollout waits for orders that are of no use any more to be taken away.
const TIDIES_WITHIN: Duration = Duration::from_secs(30);
const SAID: usize = 256;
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

impl Board {
    /// Something else is wanted from here on, and until a machine is looked at nobody knows whether it has that.
    fn begin_anew(&mut self) {
        self.halted = None;
        for row in self.machines.values_mut().filter(|row| ["right", "ready", "open"].contains(&row.standing)) {
            (row.standing, row.why) = ("not", "it has not been looked at since this is wanted".into());
        }
    }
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
    /// How to go about what is wanted now. Its halt is a new one each time that changes, and so is its leave: until a
    /// rollout has been through the machines of a kernel, a few at first and then more, and did no harm, none of them gets
    /// it in another way.
    manner: Manner,
    /// Whether all is to be gone through once nothing else is under way.
    due: bool,
    /// What goes through all, one at a time. It ends when this is dropped, as does what sees to single machines.
    rolling: JoinSet<(Halt, Result<Rolled>)>,
    /// What a rollout says of machines, and where it says it. What one for something else still has to say is not heard.
    said: mpsc::Receiver<Said>,
    says: mpsc::Sender<Said>,
    at_work: JoinSet<Found>,
    /// Machines that are being seen to, and whether something more happened to them since that began.
    busy: BTreeMap<MachineId, bool>,
    /// Machines as they were once they had been changed a moment ago, and until when they are on trial.
    on_trial: VecDeque<(Seen, Instant)>,
}

impl Now {
    /// Something else is wanted from here on. What is under way for what was wanted before goes no further.
    fn begin_anew(&mut self) {
        self.manner.halt.call();
        (self.manner.halt, self.manner.leave) = (Halt::default(), Some(Leave::default()));
        /* All of them are looked at now, and whoever is still well is on trial with what is wanted next. */
        self.on_trial.clear();
        (self.says, self.said) = mpsc::channel(SAID);
    }

    /// How far to go with a machine that is seen to on its own.
    fn manner_for_one(&self) -> Manner {
        /* Before there is anything wanted, nothing is known of what is not. */
        if self.wanted.is_empty() { Manner::only(Go::Look) } else { self.manner.clone() }
    }

    fn changed(&mut self, seen: &Seen) {
        if seen.told.is_some() && seen.machine.phase == Phase::Running {
            self.no_longer_on_trial(&seen.machine.id);
            self.on_trial.push_back((seen.clone(), Instant::now() + ON_TRIAL_FOR));
        }
    }

    fn no_longer_on_trial(&mut self, id: &MachineId) {
        self.on_trial.retain(|(seen, _)| seen.machine.id != *id);
    }

    /// Those of them whose turn it is.
    fn next_on_trial(&mut self) -> Vec<Seen> {
        self.on_trial.retain(|(_, until)| *until > Instant::now());
        let count = self.on_trial.len().min(AT_A_TIME);
        self.on_trial.rotate_left(count);
        self.on_trial.iter().rev().take(count).map(|(seen, _)| seen.clone()).collect()
    }
}

impl Keep {
    /// # Errors
    ///
    /// When the cluster does not answer at the start. Later on it is waited for.
    pub async fn run(self) -> Result<()> {
        let (says, said) = mpsc::channel(SAID);
        let mut now = Now {
            wanted: Wanted::default(),
            read: None,
            manner: Manner { leave: Some(Leave::default()), ..self.manner.clone() },
            due: false,
            rolling: JoinSet::new(),
            said,
            says,
            at_work: JoinSet::new(),
            busy: BTreeMap::new(),
            on_trial: VecDeque::new(),
        };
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
                Some(said) = now.said.recv() => self.show(&said, &mut now),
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
                    while let Ok(said) = now.said.try_recv() {
                        self.show(&said, &mut now);
                    }
                    let (halt, rolled) = rolled.unwrap_or_else(|error| (Halt::default(), Err(error.into())));
                    self.rolled(rolled, &halt, &mut now);
                }
                _ = directory.tick() => self.look_at_the_directory(&mut now),
                _ = all.tick() => now.due = true,
                _ = on_trial.tick() => {
                    for seen in now.next_on_trial() {
                        self.look_back(seen, &mut now);
                    }
                }
            }
            if now.due && now.rolling.is_empty() && !now.wanted.is_empty() {
                now.due = false;
                self.roll(&mut now);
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
            let machine = match fleet.now(&id).await {
                Ok(Some(machine)) if !crate::copy::is_copy(&machine) => machine,
                Ok(_) => return Found::Gone(id),
                Err(error) => {
                    eprintln!("{id} cannot be looked at: {error:#}");
                    return Found::Unknown(id);
                }
            };
            /* Most are as they should be, and only one that is not has to wait for its turn, if it may change now. */
            let mut seen = fleet.see(machine, &wanted, &Manner::only(how.go.min(Go::Meet))).await;
            if how.go >= Go::Tell && seen.is_to_change(how.go) && !how.halt.is_called() && !seen.is_trying(&wanted) {
                seen.held = seen.kernel().is_some_and(|kernel| how.holds_back(kernel, &wanted).is_some());
                if !seen.held {
                    seen = fleet.see_in_turn(seen.machine, &wanted, &how).await;
                }
            }
            if seen.told.is_some() && seen.standing.is_well() {
                tokio::time::sleep(how.soak).await;
                let Some(again) = fleet.look_again(seen, &wanted).await else { return Found::Gone(id) };
                seen = again;
            }
            Found::There(Box::new(seen), halt)
        });
    }

    /// Looks again at a machine that is on trial. One that was well and no longer answers has been hurt, which a look at
    /// it alone does not tell.
    fn look_back(&self, seen: Seen, now: &mut Now) {
        let id = seen.machine.id.clone();
        if now.busy.contains_key(&id) {
            return;
        }
        now.busy.insert(id.clone(), false);
        let (fleet, wanted, halt) = (self.fleet.clone(), now.wanted.clone(), now.manner.halt.clone());
        now.at_work.spawn(async move {
            let Some(mut seen) = fleet.look_again(seen, &wanted).await else { return Found::Gone(id) };
            if seen.machine.phase != Phase::Running {
                seen = fleet.see(seen.machine, &wanted, &Manner::only(Go::Look)).await;
            }
            /* That was before, and does not begin another trial. */
            seen.told = None;
            Found::There(Box::new(seen), halt)
        });
    }

    fn found(&self, found: Found, now: &mut Now) {
        let id = match &found {
            Found::Gone(id) | Found::Unknown(id) => id.clone(),
            Found::There(seen, _) => seen.machine.id.clone(),
        };
        /* That it was woken and put back is no news of it. What could not be done then is tried again with all others. */
        let was_woken = now.manner.go == Go::Wake
            && matches!(&found, Found::There(seen, _) if seen.machine.phase == Phase::Hibernated && !seen.standing.is_well());
        match &found {
            Found::Gone(id) => {
                now.no_longer_on_trial(id);
                self.board.send_if_modified(|board| board.machines.remove(id.as_str()).is_some());
            }
            Found::Unknown(_) => {}
            /* It was looked at for what was wanted before. */
            Found::There(_, halt) if *halt != now.manner.halt => now.due = true,
            Found::There(seen, halt) => {
                self.row(seen);
                now.changed(seen);
                /* Nothing was tried on its kernel so far, or a rollout is under way and may have missed it. */
                now.due |= seen.held;
                if matches!(seen.standing, Standing::Hurt(_)) {
                    /* Those that have not carried it out yet are to stop trying. */
                    now.due |= !halt.is_called();
                    self.halt(now, halt, HURT);
                }
            }
        }
        if now.busy.remove(&id) == Some(true) && !was_woken {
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
            Said::Found(seen) => self.row(seen),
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
    fn roll(&self, now: &mut Now) {
        let (fleet, wanted, says) = (self.fleet.clone(), now.wanted.clone(), now.says.clone());
        let (manner, board) = (now.manner.clone(), self.board.clone());
        board.send_modify(|board| board.rolling = !manner.halt.is_called());
        now.rolling.spawn(async move {
            let rolled = async {
                /* Neither keeps anybody from being fixed. */
                let (copies, orders) = tokio::join!(
                    fleet.discard_left_behind(),
                    within(TIDIES_WITHIN, "orders are still there", fleet.forget_orders())
                );
                for error in copies.err().into_iter().chain(orders.err()) {
                    eprintln!("something that is of no use any more is still there: {error:#}");
                }
                let machines = fleet.machines().await?;
                /* That one was removed may have gone unheard. */
                let there = machines.iter().map(|machine| machine.id.as_str()).collect::<BTreeSet<_>>();
                board.send_modify(|board| board.machines.retain(|id, _| there.contains(id.as_str())));
                anyhow::Ok(fleet.roll(machines, &wanted, &manner, &says).await)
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
            Ok(_) => None,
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
                    self.board.send_modify(Board::begin_anew);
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
