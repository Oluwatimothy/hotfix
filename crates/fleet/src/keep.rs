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
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{MissedTickBehavior, interval};
use virtax::{Error, MachineId};
use virtax_client::api::cluster::event::What;
use virtax_client::api::cluster::{Event, EventsRequest, changed};

use crate::roll::kernel;
use crate::{Fleet, Go, Halt, Manner, Rehearsed, Rolled, Said, Seen, Standing, Tried, Wanted};

const LOOKS_AT_THE_DIRECTORY: Duration = Duration::from_millis(500);
/// Everything is looked at again this often, whatever virtax said or did not say.
const LOOKS_AT_ALL: Duration = Duration::from_secs(30);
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
            kernel: kernel(seen).map(ToOwned::to_owned),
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
    There(Box<Seen>),
    /// Its kernel has not been tried with what is wanted.
    Untried(Box<Seen>),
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
    tried: Tried,
    /// Of what is wanted now: each time that changes there is a new one.
    halt: Halt,
    /// Whether all is to be gone through once nothing else is under way.
    due: bool,
    rolling: Option<(Halt, JoinHandle<Result<Rolled>>)>,
    at_work: JoinSet<Found>,
    /// Machines that are being seen to, and whether something more happened to them since that began.
    busy: BTreeMap<MachineId, bool>,
}

impl Keep {
    /// # Errors
    ///
    /// When the cluster does not answer at the start. Later on it is waited for.
    pub async fn run(self) -> Result<()> {
        let mut now = Now {
            wanted: Wanted::default(),
            read: None,
            tried: self.manner.tried.clone().unwrap_or_default(),
            halt: Halt::default(),
            due: false,
            rolling: None,
            at_work: JoinSet::new(),
            busy: BTreeMap::new(),
        };
        let (says, mut said) = mpsc::channel(256);
        let mut events = self.events().await.context("the cluster does not say what happens in it")?;
        let (mut directory, mut all) = (interval(LOOKS_AT_THE_DIRECTORY), interval(LOOKS_AT_ALL));
        directory.set_missed_tick_behavior(MissedTickBehavior::Delay);
        all.set_missed_tick_behavior(MissedTickBehavior::Delay);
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
                Some(said) = said.recv() => self.show(&said),
                Some(found) = now.at_work.join_next() => if let Ok(found) = found { self.found(found, &mut now) },
                (halt, rolled) = async {
                    let (halt, rolling) = now.rolling.as_mut().expect("a rollout");
                    (halt.clone(), rolling.await)
                }, if now.rolling.is_some() => {
                    now.rolling = None;
                    while let Ok(said) = said.try_recv() {
                        self.show(&said);
                    }
                    self.rolled(rolled.map_err(Into::into).and_then(|rolled| rolled), &halt, &now);
                }
                _ = directory.tick() => self.look_at_the_directory(&mut now),
                _ = all.tick() => now.due = true,
            }
            if now.due && now.rolling.is_none() && !now.halt.is_called() && !now.wanted.is_empty() {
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

    /// Sees to one machine, at once and beside everything else.
    fn see(&self, id: MachineId, now: &mut Now) {
        if let Some(again) = now.busy.get_mut(&id) {
            *again = true;
            return;
        }
        now.busy.insert(id.clone(), false);
        let (fleet, wanted, tried, go) = (self.fleet.clone(), now.wanted.clone(), now.tried.clone(), self.manner.go);
        let rehearses = self.manner.tried.is_some();
        let may = !now.halt.is_called() && !now.wanted.is_empty();
        now.at_work.spawn(async move {
            let machine = match fleet.client.machine(&id).get().await {
                Ok(machine) if !crate::copy::is_copy(&machine) => machine,
                Ok(_) | Err(Error::Missing(_)) => return Found::Gone(id),
                Err(error) => {
                    eprintln!("{id} cannot be looked at: {error}");
                    return Found::Unknown(id);
                }
            };
            let first = if may { Go::Meet } else { Go::Look };
            let seen = fleet.see(machine, &wanted, first).await;
            if !may || !matches!(seen.standing, Standing::Not(_)) {
                return Found::There(Box::new(seen));
            }
            let known = kernel(&seen).is_some_and(|kernel| tried.has(kernel, &wanted));
            if rehearses && !known {
                return Found::Untried(Box::new(seen));
            }
            Found::There(Box::new(fleet.see(seen.machine, &wanted, go).await))
        });
    }

    fn found(&self, found: Found, now: &mut Now) {
        let id = match &found {
            Found::Gone(id) | Found::Unknown(id) => id.clone(),
            Found::There(seen) | Found::Untried(seen) => seen.machine.id.clone(),
        };
        match &found {
            Found::Gone(id) => {
                self.board.send_if_modified(|board| board.machines.remove(id.as_str()).is_some());
            }
            Found::Unknown(_) => {}
            Found::There(seen) => {
                self.row(seen);
                if matches!(seen.standing, Standing::Hurt(_)) {
                    self.halt(now, HURT);
                }
            }
            Found::Untried(seen) => {
                self.row(seen);
                now.due = true;
            }
        }
        if now.busy.remove(&id) == Some(true) {
            self.see(id, now);
        }
    }

    fn halt(&self, now: &Now, why: &str) {
        now.halt.call();
        self.board.send_modify(|board| {
            board.halted.get_or_insert_with(|| why.to_owned());
        });
    }

    fn row(&self, seen: &Seen) {
        self.board.send_modify(|board| {
            board.machines.insert(seen.machine.id.to_string(), Row::from(seen));
        });
    }

    fn show(&self, said: &Said) {
        match said {
            Said::Seen(seen) | Said::Spared(seen) => self.row(seen),
            Said::Rehearsed(rehearsed) => self.board.send_modify(|board| {
                board.rehearsals.push_front(rehearsed.into());
                board.rehearsals.truncate(REHEARSALS_SHOWN);
            }),
        }
    }

    fn roll(&self, now: &mut Now, says: &mpsc::Sender<Said>) {
        let (fleet, wanted, says) = (self.fleet.clone(), now.wanted.clone(), says.clone());
        let tried = self.manner.tried.as_ref().map(|_| now.tried.clone());
        let manner = Manner { halt: now.halt.clone(), tried, ..self.manner.clone() };
        let board = self.board.clone();
        board.send_modify(|board| board.rolling = true);
        let rolling = tokio::spawn(async move {
            let machines = fleet.machines().await?;
            /* That one was removed may have gone unheard. */
            let there = machines.iter().map(|machine| machine.id.as_str()).collect::<BTreeSet<_>>();
            board.send_modify(|board| board.machines.retain(|id, _| there.contains(id.as_str())));
            fleet.roll(machines, &wanted, &manner, &says).await
        });
        now.rolling = Some((now.halt.clone(), rolling));
    }

    fn rolled(&self, rolled: Result<Rolled>, halt: &Halt, now: &Now) {
        let broke_off = match &rolled {
            /* A machine that is hurt is so whatever is wanted by now. */
            Ok(rolled) if rolled.hurt > 0 => {
                self.halt(now, HURT);
                None
            }
            /* But a rehearsal says nothing of what was not rehearsed. */
            Ok(_) if halt.is_called() && *halt == now.halt => {
                self.halt(now, "the rehearsal did not go well");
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
                self.board.send_modify(|board| {
                    board.fixes = wanted.manifests().collect();
                    board.halted = None;
                });
                /* What is under way for what was wanted before goes no further. */
                now.halt.call();
                (now.wanted, now.halt, now.due) = (wanted, Halt::default(), true);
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
