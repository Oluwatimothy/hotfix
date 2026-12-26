//! One machine: how it stands against what is wanted, and getting it there.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use hotfix_agent::proto::{Order, Ordered, Probe, Report};
use hotfix_agent::{Config, SPEAKS};
use virtax::{Ended, Error, Kind, Machine, MachineId, Missing, Phase, UsesService};

use crate::orders::{does_for, is_of, ready_for};
use crate::{Fleet, Manner, Wanted, agent, arrived, each, within};

/// On a machine: the kernel it was seen with last.
pub const KERNEL: &str = "hotfix.kernel";
/// On a machine: the mark of the fixes that its kernel was seen to run, all well. It is taken off before the machine is
/// told anything else, so one that is asleep and has it has just these in its memory.
pub const FIXES: &str = "hotfix.fixes";
/// On a machine: the number of the last order that it may have got.
const ORDER: &str = "hotfix.order";
/// On a machine: the mark of fixes that were no good for it, and why.
const HURT: &str = "hotfix.hurt";
pub(crate) const LABELS: [&str; 4] = [KERNEL, FIXES, ORDER, HURT];

/// The longest that one machine is seen to for. Each step has a limit of its own, and few come near it.
const SEEN_WITHIN: Duration = Duration::from_secs(180);
/// The longest that virtax takes to say how one machine is.
const FOUND_WITHIN: Duration = Duration::from_secs(30);
/// A machine that is woken to be changed goes back to sleep. It runs on for this long first, to show that it is well.
const WOKEN_FOR: Duration = Duration::from_secs(1);

/// For so long after a machine was changed, whatever goes wrong with it is taken for the change's doing.
pub(crate) const ON_TRIAL_FOR: Duration = Duration::from_secs(60);

/// How far to go with a machine that is not as it is wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Go {
    /// Only say so.
    Look,
    /// Give it the agent if it runs without, so that it can say which kernel it has. That changes nothing in the kernel.
    Meet,
    /// Tell it, awake or asleep.
    Tell,
    /// If it sleeps, wake it, tell it, and put it back to sleep.
    Wake,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Standing {
    /// Its kernel runs all that is wanted for it, and nothing else of ours. One that sleeps has it so in its memory.
    Right,
    /// It does not run, and gets what is wanted as it wakes or starts, before virtax shows it as running.
    Ready,
    /// It has all that there is for its kernel, or gets it as it wakes. But something is wanted that nobody made for that
    /// kernel, so there the fault still is.
    Open(String),
    /// It is not as it is wanted, and will be tried again: why.
    Not(String),
    /// What is wanted was no good for it. Nothing of that kind goes to any machine until something else is wanted.
    Hurt(String),
    /// Nothing can be done for it: why.
    Beyond(String),
}

impl Standing {
    /// Whether the kernel has all there is for it.
    #[must_use]
    pub fn is_well(&self) -> bool {
        matches!(self, Self::Right | Self::Open(_))
    }
}

impl fmt::Display for Standing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Right => f.write_str("as wanted"),
            Self::Ready => f.write_str("as wanted once it wakes"),
            Self::Open(why) => write!(f, "still open: {why}"),
            Self::Not(why) => write!(f, "not as wanted: {why}"),
            Self::Hurt(why) => write!(f, "hurt: {why}"),
            Self::Beyond(why) => write!(f, "left alone: {why}"),
        }
    }
}

/// A machine as it was found, or left.
#[derive(Clone, Debug)]
pub struct Seen {
    pub machine: Machine,
    pub standing: Standing,
    pub report: Option<Report>,
    /// The names of wanted fixes that nobody made for its kernel.
    pub not_made: BTreeSet<String>,
    /// When it was told something, or found to have been told as it woke, if it was.
    pub told: Option<Instant>,
    /// Whether it was told nothing though it is to change, for that was not allowed: its kernel lacks a rehearsal, others
    /// go first, or a halt was called.
    pub held: bool,
    pub took: Duration,
}

impl Seen {
    pub(crate) fn new(machine: Machine, standing: Standing) -> Self {
        let not_made = BTreeSet::new();
        Self { machine, standing, report: None, not_made, told: None, held: false, took: Duration::ZERO }
    }

    /// The kernel it was found to have, or said to have before it slept.
    #[must_use]
    pub fn kernel(&self) -> Option<&str> {
        let asked = self.report.as_ref().map(|report| &report.build_id);
        asked.or_else(|| self.machine.labels.get(KERNEL)).map(String::as_str)
    }

    /// Whether there is anything to be done about it by somebody who goes so far.
    pub(crate) fn is_to_change(&self, go: Go) -> bool {
        match self.standing {
            Standing::Not(_) => true,
            /* It may have an order there, and not come to have it before it wakes. */
            Standing::Ready | Standing::Open(_) => go == Go::Wake && self.machine.phase == Phase::Hibernated,
            _ => false,
        }
    }

    /// Whether it knows all that is wanted, and could not carry it out so far. It goes on trying by itself.
    pub(crate) fn is_trying(&self, wanted: &Wanted) -> bool {
        self.report.as_ref().is_some_and(|report| {
            let knows = ids(report, |fix| fix.wanted) == wanted_ids(wanted, &report.build_id) && report.lacks.is_empty();
            knows && !report.trouble.is_empty() && report.harm.is_empty()
        })
    }

    /// What is wanted and nobody made for its kernel leaves it open, however well it is otherwise.
    fn stands(&mut self, standing: Standing) {
        self.standing = if matches!(standing, Standing::Right | Standing::Ready) && !self.not_made.is_empty() {
            Standing::Open(format!("nobody forged {} for its kernel", some_of(&self.not_made)))
        } else {
            standing
        };
    }

    /// The number of the last order that it may have got.
    fn last_order(&self) -> u64 {
        self.report.as_ref().map_or(0, |report| report.order).max(order_on(&self.machine.labels))
    }

    /// Why what is wanted is no good for it, if that was found. To do without any is good for everybody, and is tried
    /// again whatever came of it before.
    fn hurt_by(&self, wanted: &Wanted, kernel: &str) -> Option<&str> {
        let why = self.machine.labels.get(HURT).filter(|_| !wanted.asks_nothing_of(kernel))?;
        why.strip_prefix(&wanted.mark(kernel))?.strip_prefix(": ")
    }
}

/// What a machine has become since it was changed.
enum Became {
    Well(Box<Report>),
    Hurt(String),
    /// It does not run, and cannot be asked.
    Away(Box<Machine>),
    Gone,
}

fn order_on(labels: &BTreeMap<String, String>) -> u64 {
    labels.get(ORDER).and_then(|number| number.parse().ok()).unwrap_or(0)
}

/// The number of an order given now, higher than that of any one before.
pub(crate) fn number(after: u64) -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(now.as_millis()).unwrap_or(u64::MAX).max(after.saturating_add(1))
}

/// A fix that is in force, and whose own test says that the fault is there all the same.
fn unfixed(report: &Report) -> Option<&str> {
    report.fixes.iter().find(|fix| fix.in_force && fix.probe() == Probe::Vulnerable).map(|fix| fix.id.as_str())
}

fn ids(report: &Report, which: impl Fn(&hotfix_agent::proto::Fix) -> bool) -> BTreeSet<&str> {
    report.fixes.iter().filter(|fix| which(fix)).map(|fix| fix.id.as_str()).collect()
}

fn wanted_ids<'wanted>(wanted: &'wanted Wanted, build_id: &str) -> BTreeSet<&'wanted str> {
    wanted.for_kernel(build_id).map(|one| one.manifest.id.as_str()).collect()
}

/// Whether the machine has what is wanted of its kernel in force, and no more of ours.
fn is_right(report: &Report, wanted: &Wanted) -> bool {
    let wanted = wanted_ids(wanted, &report.build_id);
    report.trouble.is_empty() && ids(report, |fix| fix.in_force) == wanted && ids(report, |fix| fix.wanted) == wanted
}

/// Whether all that the machine was ordered to have is wanted still. Of one that was hurt, any of it may have been what did
/// that. One that was hurt as it was to do without any has nothing in it that could do so again.
fn wants_that_again(report: &Report, wanted: &Wanted) -> bool {
    let had = ids(report, |fix| fix.wanted);
    !had.is_empty() && had.is_subset(&wanted_ids(wanted, &report.build_id))
}

/// How a machine whose agent has answered stands.
fn judge(report: &Report, wanted: &Wanted) -> Standing {
    if !report.harm.is_empty() && wants_that_again(report, wanted) {
        Standing::Hurt(report.harm.clone())
    } else if is_right(report, wanted) {
        /* Only of what is wanted: one that does not do what it should can still be taken away. */
        unfixed(report).map_or(Standing::Right, |id| {
            Standing::Hurt(format!("{id} is in force, but its own test finds the fault still there"))
        })
    } else if report.trouble.is_empty() {
        Standing::Not("it has not been told of this".into())
    } else {
        Standing::Not(report.trouble.clone())
    }
}

/// The names if they are few, and else the first of them and how many more there are.
fn some_of(names: &BTreeSet<String>) -> String {
    let first = names.iter().take(3).map(String::as_str).collect::<Vec<_>>().join(", ");
    match names.len().saturating_sub(3) {
        0 => first,
        more => format!("{first} and {more} more"),
    }
}

impl Fleet {
    fn config(&self, machine: &Machine) -> Option<Config> {
        let ours = machine.inside.as_ref()?.services.iter().find(|uses| uses.service == self.service)?;
        Some(ours.config.as_deref().and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default())
    }

    /// Whether the machine has the agent, and that heeds who we do.
    fn has_agent(&self, machine: &Machine) -> bool {
        self.config(machine).is_some_and(|config| config.trust == self.trust)
    }

    /// Gives the machine the agent, or takes it off, beside the other services that it has by now.
    async fn give(&self, machine: &MachineId, agent: bool) -> Result<Machine> {
        let handle = self.client.machine(machine);
        let now = handle.get().await?;
        let services = now.inside.map(|inside| inside.services).unwrap_or_default();
        let others = services.into_iter().filter(|uses| uses.service != self.service);
        let config = serde_json::to_string(&Config { trust: self.trust.clone() })?;
        let ours = agent.then(|| UsesService::new(&self.service).config(config));
        Ok(handle.set_services(others.chain(ours)).await?)
    }

    /// Writes our labels on the machine, or takes them off, beside the others that it has by now.
    async fn label(&self, seen: &mut Seen, ours: &[(&str, Option<String>)]) -> Result<()> {
        let is_so = |labels: &BTreeMap<String, String>| ours.iter().all(|(key, value)| labels.get(*key) == value.as_ref());
        if is_so(&seen.machine.labels) {
            return Ok(());
        }
        let handle = self.client.machine(&seen.machine.id);
        let mut labels = handle.get().await?.labels;
        let last = order_on(&labels);
        for (key, value) in ours {
            match value {
                Some(value) => labels.insert((*key).to_owned(), value.clone()),
                None => labels.remove(*key),
            };
        }
        /* Whoever has told it something since it was looked at writes down what came of that. */
        if last > order_on(&labels).max(seen.last_order()) {
            return Ok(());
        }
        seen.machine = handle.update().labels(labels).await?;
        Ok(())
    }

    /// A machine as virtax has it by now, or none if it is gone.
    pub(crate) async fn now(&self, id: &MachineId) -> Result<Option<Machine>> {
        within(FOUND_WITHIN, "virtax does not say how it is", async {
            match self.client.machine(id).get().await {
                Ok(machine) => Ok(Some(machine)),
                Err(Error::Missing(_)) => Ok(None),
                Err(error) => Err(error),
            }
        })
        .await
    }

    /// Looks at a machine, and goes as far as `how` says to have it as it is wanted if it is not so already.
    pub async fn see(&self, machine: Machine, wanted: &Wanted, how: &Manner) -> Seen {
        let begun = Instant::now();
        let mut seen = Seen::new(machine, Standing::Right);
        let standing = if seen.machine.shape.kind != Kind::Oci {
            Standing::Beyond("it brings a kernel of its own".into())
        } else {
            let done = within(SEEN_WITHIN, "it cannot be seen to", async {
                match seen.machine.phase {
                    /* What is set on a machine as it comes out of a point or out of its sleep may never reach it. */
                    phase if phase != seen.machine.wanted => {
                        Ok::<_, anyhow::Error>(Standing::Not(format!("it is to be {} in a moment", seen.machine.wanted)))
                    }
                    Phase::Running => self.running(&mut seen, wanted, how).await,
                    Phase::Hibernated if how.go == Go::Wake => self.woken(&mut seen, wanted, how).await,
                    _ => self.asleep(&mut seen, wanted, how).await,
                }
            });
            done.await.unwrap_or_else(|error| Standing::Not(format!("{error:#}")))
        };
        /* One that cannot be asked now may have said so before. */
        let hurt = seen.kernel().and_then(|kernel| seen.hurt_by(wanted, kernel));
        let hurt = hurt.filter(|_| seen.report.is_none() && matches!(standing, Standing::Not(_)));
        let standing = hurt.map_or(standing, |why| Standing::Hurt(why.to_owned()));
        seen.stands(standing);
        seen.took = begun.elapsed();
        seen
    }

    async fn running(&self, seen: &mut Seen, wanted: &Wanted, how: &Manner) -> Result<Standing> {
        let known = seen.machine.labels.contains_key(KERNEL);
        let config = self.config(&seen.machine);
        if config.is_none() && !known && wanted.is_empty() {
            return Ok(Standing::Right);
        }
        let given = !self.has_agent(&seen.machine);
        if given {
            if how.go < Go::Meet {
                let why = match config {
                    Some(_) => "its agent heeds another key than yours",
                    None if known => "its agent was taken off it, whatever it had",
                    None => "it does not have the agent",
                };
                return Ok(Standing::Not(why.into()));
            }
            seen.machine = self.give(&seen.machine.id, true).await?;
        }
        let handle = self.client.machine(&seen.machine.id);
        let patience = if given { agent::STARTS_WITHIN } else { agent::STILL_THERE_WITHIN };
        let mut report = match agent::look(&handle, &self.service, patience).await {
            /* Somebody set the agent on it before it ran, and so it never got it: see `asleep`. virtax forgets
             * what it takes for given only as a machine without the service wakes. */
            Err(_) if !given && !known && how.go < Go::Wake => {
                return Ok(Standing::Not(
                    "the agent was set on it before it ran, and virtax does not bring it there: --wake mends that".into(),
                ));
            }
            Err(_) if !given && !known => {
                self.give(&seen.machine.id, false).await?;
                arrived("it does not go to sleep", handle.hibernate().wait()).await?;
                arrived("it does not wake", handle.wake().wait()).await?;
                seen.machine = self.give(&seen.machine.id, true).await?;
                agent::look(&handle, &self.service, agent::STARTS_WITHIN).await?
            }
            report => report?,
        };
        if report.speaks != SPEAKS {
            return Ok(Standing::Not(
                "its agent is of another version, and is replaced only when the machine starts anew".into(),
            ));
        }
        seen.not_made = wanted.not_made_for(&report.build_id);
        let mut standing = judge(&report, wanted);
        /* It may have gone down on this before the agent had written down what it was told. */
        if let (Standing::Not(_), Some(why)) = (&standing, seen.hurt_by(wanted, &report.build_id)) {
            standing = Standing::Hurt(why.to_owned());
        }
        if matches!(standing, Standing::Not(_)) && how.go >= Go::Tell {
            if let Some(why) = how.takes_leave(&report.build_id, wanted) {
                (standing, seen.held) = (Standing::Not(why.into()), true);
            } else {
                seen.report = Some(report.clone());
                match self.tell(seen, &report, wanted).await? {
                    Ok(after) => {
                        standing = judge(&after, wanted);
                        report = after;
                    }
                    Err(why) => standing = Standing::Hurt(why),
                }
            }
        }
        /* It has carried out what it found as it woke, and is on trial like one that was told. */
        let laid = ready_for(&seen.machine).filter(|(_, number)| *number == report.order);
        if how.go >= Go::Meet && standing == Standing::Right && laid.is_some() {
            seen.told.get_or_insert_with(Instant::now);
        }
        if how.go >= Go::Meet {
            self.note(seen, &report, wanted, &standing).await?;
        }
        seen.report = Some(report);
        Ok(standing)
    }

    /// Has a machine that runs carry out what is wanted: how it is then, or how that hurt it.
    async fn tell(&self, seen: &mut Seen, before: &Report, wanted: &Wanted) -> Result<Result<Report, String>> {
        let number = number(seen.last_order());
        /* From here on nobody can know what it has until it says so. */
        self.label(seen, &[(FIXES, None), (HURT, None), (ORDER, Some(number.to_string()))]).await?;
        let has = |id: &str| before.fixes.iter().any(|fix| fix.id == id && !fix.name.is_empty());
        let order = wanted.order(number, |kernel| kernel == before.build_id, has);
        let handle = self.client.machine(&seen.machine.id);
        let told = *seen.told.insert(Instant::now());
        let why = match agent::settle(&handle, &self.service, &order).await {
            Ok(report) if report.boot == before.boot => return Ok(Ok(report)),
            Ok(_) => anyhow!("it started anew"),
            Err(error) => error,
        };
        /* It may have gone to sleep or away, the connection may have broken, or this was the last it did. */
        Ok(match self.has_come_through(&seen.machine.id, Some(&before.boot), number, told).await? {
            Became::Well(report) => Ok(*report),
            Became::Hurt(why) => Err(why),
            Became::Away(_) | Became::Gone => return Err(why.context("no answer")),
        })
    }

    /// How a machine is that was `told` order `number` at that time, by that `boot` of its kernel if that is known. To stop,
    /// to start anew or to sleep is no harm: its owner may have it do any of that at any time.
    async fn has_come_through(&self, id: &MachineId, boot: Option<&str>, number: u64, told: Instant) -> Result<Became> {
        /* One that somebody has asked to stop or to sleep need not answer any more. */
        let stays = |now: &Machine| now.phase == Phase::Running && now.wanted == Phase::Running;
        let Some(now) = self.now(id).await? else { return Ok(Became::Gone) };
        if !stays(&now) {
            /* virtax writes down how a command ended by itself, and nothing when somebody had the machine stop. */
            let failed = now.ended.as_ref().filter(|ended| now.phase == Phase::Stopped && **ended != Ended::Code(0));
            return Ok(match failed {
                Some(ended) if told.elapsed() < ON_TRIAL_FOR => {
                    let how = match ended {
                        Ended::Code(code) => format!("code {code}"),
                        Ended::Signal(signal) => format!("signal {signal}"),
                    };
                    Became::Hurt(format!("what it runs ended with {how} within {ON_TRIAL_FOR:?} of its being changed"))
                }
                _ => Became::Away(Box::new(now)),
            });
        }
        let error = match agent::look(&self.client.machine(id), &self.service, agent::COMES_BACK_WITHIN).await {
            Ok(report) if !report.harm.is_empty() => return Ok(Became::Hurt(report.harm)),
            /* The agent writes down what it is about to do. One that has forgotten it went down before it could. */
            Ok(report) if boot.is_some_and(|boot| boot != report.boot) && report.order < number => {
                return Ok(Became::Hurt("it started anew as it was changed, and does not know of it".into()));
            }
            Ok(report) => return Ok(Became::Well(Box::new(report))),
            Err(error) => error,
        };
        Ok(match self.now(id).await? {
            None => Became::Gone,
            Some(now) if !stays(&now) => Became::Away(Box::new(now)),
            Some(_) => Became::Hurt(format!("it no longer answers since it was changed: {error:#}")),
        })
    }

    /// Looks again at a machine that was changed. None if it is gone.
    pub(crate) async fn look_again(&self, mut seen: Seen, wanted: &Wanted) -> Option<Seen> {
        let is_hurt = matches!(seen.standing, Standing::Hurt(_));
        let (Some(told), Some(before), false) = (seen.told, seen.report.clone(), is_hurt) else { return Some(seen) };
        let came = self.has_come_through(&seen.machine.id, Some(&before.boot), before.order, told).await;
        let (report, standing) = match came {
            Ok(Became::Well(report)) => {
                let standing = judge(&report, wanted);
                (*report, standing)
            }
            Ok(Became::Hurt(why)) => (before, Standing::Hurt(why)),
            /* It was put to sleep, or stopped, and either is no harm. */
            Ok(Became::Away(now)) => {
                seen.machine = *now;
                return Some(seen);
            }
            Ok(Became::Gone) => return None,
            Err(error) => {
                seen.standing = Standing::Not(format!("it cannot be looked at again: {error:#}"));
                return Some(seen);
            }
        };
        if standing != seen.standing
            && let Err(error) = self.note(&mut seen, &report, wanted, &standing).await
        {
            eprintln!("how {} is by now cannot be written on it: {error:#}", seen.machine.id);
        }
        seen.report = Some(report);
        seen.stands(standing);
        Some(seen)
    }

    /// Writes on the machine what it is found to have, for when it cannot be asked.
    async fn note(&self, seen: &mut Seen, report: &Report, wanted: &Wanted, standing: &Standing) -> Result<()> {
        let mark = wanted.mark(&report.build_id);
        let kernel = (KERNEL, Some(report.build_id.clone()));
        match standing {
            Standing::Right => {
                let order = (ORDER, Some(seen.last_order().max(report.order).to_string()));
                self.label(seen, &[kernel, order, (FIXES, Some(mark)), (HURT, None)]).await?;
                /* The order that it was given in its sleep has done its work. */
                if ready_for(&seen.machine).is_some() {
                    seen.machine = self.lay(&seen.machine.id, None).await?;
                }
            }
            Standing::Hurt(why) => self.label(seen, &[kernel, (FIXES, None), (HURT, Some(format!("{mark}: {why}")))]).await?,
            /* Something may have undone what was in force. */
            _ if seen.machine.labels.get(FIXES) == Some(&mark) => self.label(seen, &[kernel, (FIXES, None)]).await?,
            _ => self.label(seen, &[kernel]).await?,
        }
        Ok(())
    }

    /// A machine that does not run finds its order as it wakes or starts.
    ///
    /// Only an agent that is in its memory or on its disk already can heed one. virtax 0.1.21 does not put the files of a
    /// service into a machine that got the service in its sleep, not as it wakes and not after: it takes them for given.
    /// So the agent is never set on such a machine, and taken off one that has it so, for only then can it get it once it
    /// runs.
    async fn asleep(&self, seen: &mut Seen, wanted: &Wanted, how: &Manner) -> Result<Standing> {
        let phase = seen.machine.phase;
        let has_service = self.config(&seen.machine).is_some();
        let Some(kernel) = seen.machine.labels.get(KERNEL).cloned() else {
            if !has_service && wanted.is_empty() {
                return Ok(Standing::Right);
            }
            if has_service && phase == Phase::Hibernated && how.go >= Go::Tell && !how.halt.is_called() {
                seen.machine = self.give(&seen.machine.id, false).await?;
            }
            return Ok(Standing::Not(format!("it is {phase}, and can be given the agent only once it runs")));
        };
        if !has_service {
            return Ok(Standing::Not(format!(
                "its agent was taken off it. It is {phase}, and can be given it only once it runs"
            )));
        }
        seen.not_made = wanted.not_made_for(&kernel);
        let mark = wanted.mark(&kernel);
        if let Some(why) = seen.hurt_by(wanted, &kernel) {
            return Ok(Standing::Hurt(why.to_owned()));
        }
        let has_agent = self.has_agent(&seen.machine);
        let stopped = phase == Phase::Stopped;
        /* The agent has no use for one that is older than what it was told since. */
        let laid = ready_for(&seen.machine).filter(|(_, number)| *number >= seen.last_order()).map(|(marks, _)| marks);
        /* One that is stopped starts with whatever kernel virtax has by then, and has its last order on its disk. */
        if has_agent && laid.is_none() && seen.machine.labels.get(FIXES) == Some(&mark) && (!stopped || wanted.is_empty()) {
            return Ok(if stopped { Standing::Ready } else { Standing::Right });
        }
        let mut kernels = BTreeSet::from([kernel.as_str()]);
        if stopped && how.go > Go::Look {
            kernels.extend(wanted.kernels().into_iter().filter(|kernel| how.holds_back(kernel, wanted).is_none()));
        }
        if has_agent && laid.is_some_and(|laid| does_for(laid, wanted, &kernel, &kernels)) {
            return Ok(Standing::Ready);
        }
        if phase == Phase::Paused {
            return Ok(Standing::Not("it is paused, and nothing reaches it until it goes on".into()));
        }
        if how.go < Go::Tell {
            return Ok(Standing::Not(format!("it is {phase}, and has not been told of this")));
        }
        if let Some(why) = how.takes_leave(&kernel, wanted) {
            seen.held = true;
            return Ok(Standing::Not(why.into()));
        }
        if !has_agent {
            seen.machine = self.give(&seen.machine.id, true).await?;
        }
        for again in [true, false] {
            let (secret, number) = self.kept(wanted, &kernels, seen.last_order()).await?;
            /* From here on it may wake with it at any time, and nobody can know what it has until it says so. */
            self.label(seen, &[(FIXES, None), (HURT, None), (ORDER, Some(number.to_string()))]).await?;
            match self.lay(&seen.machine.id, Some(secret)).await {
                Err(Error::Missing(Missing::NoSuchSecret { .. } | Missing::NoSuchStore { .. })) if again => {
                    self.is_gone(wanted, &kernels).await;
                }
                laid => {
                    seen.machine = laid?;
                    break;
                }
            }
        }
        if (seen.machine.phase, seen.machine.wanted) != (phase, phase) {
            seen.held = true;
            return Ok(Standing::Not("it woke before it was told, and may not have found its order".into()));
        }
        seen.told = Some(Instant::now());
        Ok(Standing::Ready)
    }

    /// Wakes a machine that sleeps without what is wanted, sees to it, and has it sleep again.
    async fn woken(&self, seen: &mut Seen, wanted: &Wanted, how: &Manner) -> Result<Standing> {
        let how = Manner { go: Go::Tell, ..how.clone() };
        let before = self.asleep(seen, wanted, &how).await?;
        if matches!(before, Standing::Right | Standing::Hurt(_)) || seen.held || how.halt.is_called() {
            return Ok(before);
        }
        /* It finds its order as it wakes, and that is the one time that it is told, whatever is left to do then. */
        let finds_it = !matches!(before, Standing::Not(_));
        let how = if finds_it { Manner { leave: None, ..how } } else { how };
        let handle = self.client.machine(&seen.machine.id);
        let told = finds_it.then(Instant::now);
        seen.told = told;
        seen.machine = arrived("it does not wake", handle.wake().wait()).await?;
        let now = async {
            if let Some(told) = told
                && let Became::Hurt(why) = self.has_come_through(&seen.machine.id, None, 0, told).await?
            {
                let mark = seen.kernel().map(|kernel| wanted.mark(kernel)).unwrap_or_default();
                self.label(seen, &[(FIXES, None), (HURT, Some(format!("{mark}: {why}")))]).await?;
                return Ok(Standing::Hurt(why));
            }
            seen.standing = self.running(seen, wanted, &how).await?;
            if seen.told.is_some() {
                tokio::time::sleep(WOKEN_FOR).await;
                *seen = self.look_again(seen.clone(), wanted).await.context("it is gone")?;
            }
            anyhow::Ok(seen.standing.clone())
        }
        .await;
        /* It slept, and whatever came of this, it is to sleep. One that was hurt may not be able to. */
        match (now, arrived("it does not go back to sleep", handle.hibernate().wait()).await) {
            (now, Ok(machine)) => {
                seen.machine = machine;
                now
            }
            (Ok(Standing::Hurt(why)), Err(_)) => Ok(Standing::Hurt(why)),
            (now, Err(error)) => now.and(Err(error)),
        }
    }

    /// Has nothing more come of what was wanted: a machine that does not run finds no order any more, and one that could not
    /// be changed yet stops trying. Whatever is in force stays. Says which machines had an order there.
    ///
    /// # Errors
    ///
    /// When the cluster does not answer.
    pub async fn withdraw(&self, wanted: &Wanted) -> Result<BTreeSet<MachineId>> {
        let machines = self.machines().await?;
        let has_order = |machine: &&Machine| {
            let kernel = machine.labels.get(KERNEL);
            kernel.zip(ready_for(machine)).is_some_and(|(kernel, (laid, _))| is_of(laid, wanted, kernel))
        };
        /* The orders first, for any of these may wake at any moment. */
        let laid = each(machines.iter().filter(has_order).map(|machine| machine.id.clone()), |id| {
            let fleet = self.clone();
            async move {
                let taken = within(SEEN_WITHIN, "it may still find its order as it wakes", fleet.lay(&id, None)).await;
                taken.map_err(|error| error.context(id.clone())).map(|_| id)
            }
        });
        let mut without = BTreeSet::new();
        for taken in laid.await {
            match taken {
                Ok(id) => drop(without.insert(id)),
                Err(error) => eprintln!("{error:#}"),
            }
        }
        /* One that was hurt has stopped by itself, and is to remember it. */
        let may_be_trying = |machine: &Machine| {
            let has = |label| machine.labels.contains_key(label);
            machine.phase == Phase::Running && has(ORDER) && !has(FIXES) && !has(HURT) && self.has_agent(machine)
        };
        let stopped = each(machines.into_iter().filter(may_be_trying), |machine| {
            let (fleet, wanted, id) = (self.clone(), wanted.clone(), machine.id.clone());
            async move {
                let stopped = within(SEEN_WITHIN, "it may go on trying", fleet.stop_trying(machine, &wanted));
                stopped.await.map_err(|error| error.context(id))
            }
        });
        for error in stopped.await.into_iter().filter_map(Result::err) {
            eprintln!("{error:#}");
        }
        Ok(without)
    }

    async fn stop_trying(&self, machine: Machine, wanted: &Wanted) -> Result<()> {
        let handle = self.client.machine(&machine.id);
        let report = agent::look(&handle, &self.service, agent::STILL_THERE_WITHIN).await?;
        let (has, told) = (ids(&report, |fix| fix.in_force), ids(&report, |fix| fix.wanted));
        if report.speaks != SPEAKS || !report.harm.is_empty() || has == told || told != wanted_ids(wanted, &report.build_id) {
            return Ok(());
        }
        let fixes = has.iter().map(|id| Ordered { id: (*id).to_owned(), build_id: report.build_id.clone() }).collect();
        let mut seen = Seen { report: Some(report.clone()), ..Seen::new(machine, Standing::Right) };
        let number = number(seen.last_order());
        self.label(&mut seen, &[(ORDER, Some(number.to_string()))]).await?;
        agent::settle(&handle, &self.service, &Order { number, fixes, files: Vec::new(), wait: 0 }).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use hotfix_agent::proto::Fix;

    use super::*;

    fn report(fixes: &[(&str, bool, bool)]) -> Report {
        let fix = |&(id, wanted, in_force): &(&str, bool, bool)| Fix { id: id.into(), wanted, in_force, ..Fix::default() };
        Report { build_id: "aa".into(), fixes: fixes.iter().map(fix).collect(), ..Report::default() }
    }

    #[test]
    fn a_machine_is_right_with_all_that_is_wanted_and_no_more() {
        let wanted = Wanted::of_ids(&[("hf_1", "aa"), ("hf_9", "bb")]);
        assert_eq!(judge(&report(&[("hf_1", true, true)]), &wanted), Standing::Right);
        for not in [&[][..], &[("hf_1", true, false)], &[("hf_1", true, true), ("hf_2", false, true)], &[("hf_1", false, true)]] {
            assert!(matches!(judge(&report(not), &wanted), Standing::Not(_)), "{not:?}");
        }
        let troubled = Report { trouble: "a task is in the way".into(), ..report(&[("hf_1", true, true)]) };
        assert_eq!(judge(&troubled, &wanted), Standing::Not("a task is in the way".into()));
    }

    #[test]
    fn a_machine_that_was_hurt_is_told_only_to_do_without() {
        let hurt = Report { harm: "its kernel warned".into(), ..report(&[("hf_1", true, true), ("hf_2", true, true)]) };
        let stands = |wanted: &[(&str, &str)]| judge(&hurt, &Wanted::of_ids(wanted));
        assert!(matches!(stands(&[("hf_1", "aa"), ("hf_2", "aa")]), Standing::Hurt(_)));
        assert!(matches!(stands(&[("hf_1", "aa"), ("hf_2", "aa"), ("hf_3", "aa")]), Standing::Hurt(_)), "more is no remedy");
        assert!(matches!(stands(&[("hf_1", "aa")]), Standing::Not(_)));
        assert!(matches!(stands(&[]), Standing::Not(_)));
        let without = Report { harm: "it went down".into(), ..report(&[]) };
        assert_eq!(judge(&without, &Wanted::of_ids(&[])), Standing::Right);
        assert!(matches!(judge(&without, &Wanted::of_ids(&[("hf_1", "aa")])), Standing::Not(_)), "nor to do without for ever");
    }

    #[test]
    fn a_kernel_that_fails_the_test_of_a_fix_does_not_have_it() {
        let with = |probe: Probe| {
            let mut report = report(&[("hf_1", true, true)]);
            report.fixes[0].probe = probe.into();
            report
        };
        assert_eq!(unfixed(&with(Probe::Fixed)), None);
        assert_eq!(unfixed(&with(Probe::None)), None);
        assert_eq!(unfixed(&with(Probe::Vulnerable)), Some("hf_1"));
        assert!(matches!(judge(&with(Probe::Vulnerable), &Wanted::of_ids(&[("hf_1", "aa")])), Standing::Hurt(_)));
    }

    #[test]
    fn a_later_order_has_a_higher_number() {
        assert!(number(0) > 1_700_000_000_000);
        assert_eq!(number(u64::MAX - 1), u64::MAX);
    }
}
