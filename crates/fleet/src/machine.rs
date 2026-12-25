//! One machine: how it stands against what is wanted, and getting it there.

use std::collections::BTreeSet;
use std::fmt;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use hotfix_agent::{Config, SPEAKS};
use hotfix_agent::proto::{Order, Probe, Report};
use virtax::{Kind, Machine, Phase, UsesService};

use crate::{Fleet, Wanted, agent};

/// On a machine: the kernel it was seen with, and the mark of the fixes that were in force when it was. A machine that
/// is asleep cannot be asked, and has in its memory what it had then.
pub const KERNEL: &str = "hotfix.kernel";
pub const FIXES: &str = "hotfix.fixes";

/// The kernel's flags for what should never be: a page that is not as it was left, a fault survived, a warning, and a
/// processor that did not get away.
const HURT: [(u32, &str); 4] = [
    (5, "its kernel found a bad page"),
    (7, "its kernel survived a fault"),
    (9, "its kernel warned of something"),
    (14, "a processor of its kernel hung"),
];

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
    /// Its kernel reported a fault since the change.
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
    /// Whether it was told anything.
    pub told: bool,
    pub took: Duration,
}

/// The number of an order given now, higher than that of any one before.
pub fn number(after: u64) -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(now.as_millis()).unwrap_or(u64::MAX).max(after + 1)
}

/// A fix that is in force, and whose own test says that the fault is there all the same.
fn unfixed(report: &Report) -> Option<&str> {
    report.fixes.iter().find(|fix| fix.in_force && fix.probe() == Probe::Vulnerable).map(|fix| fix.id.as_str())
}

/// Whether the machine has what is wanted of its kernel in force, and no more of ours.
fn is_right(report: &Report, wanted: &Wanted) -> bool {
    let ids = wanted.for_kernel(Some(&report.build_id)).map(|one| one.manifest.id.as_str()).collect::<BTreeSet<_>>();
    let there = report.fixes.iter().filter(|fix| fix.in_force).map(|fix| fix.id.as_str()).collect::<BTreeSet<_>>();
    let told = report.fixes.iter().filter(|fix| fix.wanted).map(|fix| fix.id.as_str()).collect::<BTreeSet<_>>();
    report.trouble.is_empty() && there == ids && told == ids
}

/// What the kernel has reported since `before` that should never be.
#[must_use]
pub fn hurt(before: u64, after: u64) -> Option<&'static str> {
    let new = after & !before;
    HURT.iter().find(|(bit, _)| new >> bit & 1 == 1).map(|(_, what)| *what)
}

impl Fleet {
    fn uses<'machine>(&self, machine: &'machine Machine) -> Option<&'machine UsesService> {
        machine.inside.as_ref()?.services.iter().find(|uses| uses.service == self.service)
    }

    fn config(&self, machine: &Machine) -> Option<Config> {
        self.uses(machine).map(|uses| uses.config.as_deref().and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default())
    }

    /// The services of the machine that are not ours.
    fn others(&self, machine: &Machine) -> impl Iterator<Item = UsesService> + use<'_> {
        let services = machine.inside.iter().flat_map(|inside| inside.services.clone()).collect::<Vec<_>>();
        services.into_iter().filter(|uses| uses.service != self.service)
    }

    /// Gives the machine the agent with `config`, beside the services it has.
    async fn give(&self, machine: &Machine, config: &Config) -> Result<Machine> {
        let ours = UsesService::new(&self.service).config(serde_json::to_string(config)?);
        Ok(self.client.machine(&machine.id).set_services(self.others(machine).chain([ours])).await?)
    }

    /// Looks at a machine, and goes as far as `go` to have it as it is wanted if it is not so already.
    pub async fn see(&self, machine: Machine, wanted: &Wanted, go: Go) -> Seen {
        let begun = Instant::now();
        let mut seen = Seen {
            standing: Standing::Right,
            report: None,
            not_made: BTreeSet::new(),
            told: false,
            took: Duration::ZERO,
            machine,
        };
        seen.standing = if seen.machine.shape.kind != Kind::Oci {
            Standing::Beyond("it brings a kernel of its own".into())
        } else {
            let done = match seen.machine.phase {
                /* What is set on a machine as it comes out of a point or out of its sleep may never reach it. */
                phase if phase != seen.machine.wanted => {
                    Ok(Standing::Not(format!("it is to be {} in a moment", seen.machine.wanted)))
                }
                Phase::Running => self.running(&mut seen, wanted, go).await,
                Phase::Hibernated if go == Go::Wake => self.woken(&mut seen, wanted).await,
                _ => self.asleep(&mut seen, wanted, go).await,
            };
            done.unwrap_or_else(|error| Standing::Not(format!("{error:#}")))
        };
        if matches!(seen.standing, Standing::Right | Standing::Ready) && !seen.not_made.is_empty() {
            let names = seen.not_made.iter().map(String::as_str).collect::<Vec<_>>().join(", ");
            seen.standing = Standing::Open(format!("nobody forged {names} for its kernel"));
        }
        seen.took = begun.elapsed();
        seen
    }

    async fn running(&self, seen: &mut Seen, wanted: &Wanted, go: Go) -> Result<Standing> {
        let tell = go >= Go::Tell;
        let config = self.config(&seen.machine);
        if config.is_none() && wanted.is_empty() {
            return Ok(Standing::Right);
        }
        let plain = Config { trust: self.trust.clone(), order: None };
        let had_it = config.is_some() && seen.machine.labels.contains_key(KERNEL);
        if config.as_ref().is_none_or(|config| config.trust != self.trust) {
            if go < Go::Meet {
                return Ok(Standing::Not("it does not have the agent".into()));
            }
            seen.machine = self.give(&seen.machine, &plain).await?;
            seen.told = true;
        }
        let handle = self.client.machine(&seen.machine.id);
        let mut report = if seen.told {
            agent::look(&handle, &self.service, agent::STARTS_WITHIN).await?
        } else {
            match agent::look(&handle, &self.service, agent::STILL_THERE_WITHIN).await {
                /* Somebody set the agent on it before it ran, and so it never got it: see `asleep`. virtax forgets
                 * what it takes for given only as a machine without the service wakes. */
                Err(_) if !had_it && go < Go::Wake => {
                    return Ok(Standing::Not(
                        "the agent was set on it before it ran, and virtax does not bring it there: --wake mends that".into(),
                    ));
                }
                Err(_) if !had_it => {
                    handle.set_services(self.others(&seen.machine)).await?;
                    handle.hibernate().wait().await.context("it does not go to sleep")?;
                    handle.wake().wait().await.context("it does not wake")?;
                    seen.machine = self.give(&seen.machine, &plain).await?;
                    seen.told = true;
                    agent::look(&handle, &self.service, agent::STARTS_WITHIN).await?
                }
                report => report?,
            }
        };
        if report.speaks != SPEAKS {
            return Ok(Standing::Not("its agent is of another version, and is replaced only when the machine starts anew".into()));
        }
        let before = report.tainted;
        if !is_right(&report, wanted) && tell {
            let has = |id: &str| report.fixes.iter().any(|fix| fix.id == id && !fix.name.is_empty());
            let order = wanted.order(number(report.order), Some(&report.build_id), has);
            report = agent::settle(&handle, &self.service, &order).await?;
            seen.told = true;
        }
        seen.not_made = wanted.not_made_for(&report.build_id);
        let standing = if let Some(why) = hurt(before, report.tainted) {
            Standing::Hurt(format!("{why} since the change"))
        } else if is_right(&report, wanted) {
            /* Only of what is wanted: one that does not do what it should can still be taken away. */
            unfixed(&report).map_or(Standing::Right, |id| {
                Standing::Hurt(format!("{id} is in force, but its own test finds the fault still there"))
            })
        } else if report.trouble.is_empty() {
            Standing::Not("it has not been told of this".into())
        } else {
            Standing::Not(report.trouble.clone())
        };
        if standing == Standing::Right && go >= Go::Meet {
            self.note(seen, &report, wanted).await?;
            /* The order that it was given in its sleep has done its work. */
            if self.config(&seen.machine).is_some_and(|config| config.order.is_some()) {
                seen.machine = self.give(&seen.machine, &plain).await?;
            }
        }
        seen.report = Some(report);
        Ok(standing)
    }

    /// Writes on the machine what it has, for when it is asleep.
    async fn note(&self, seen: &mut Seen, report: &Report, wanted: &Wanted) -> Result<()> {
        let mark = wanted.mark(&report.build_id);
        let labels = &seen.machine.labels;
        if labels.get(KERNEL) != Some(&report.build_id) || labels.get(FIXES) != Some(&mark) {
            let mut update = self.client.machine(&seen.machine.id).update();
            for (key, value) in labels.iter().filter(|(key, _)| *key != KERNEL && *key != FIXES) {
                update = update.label(key, value);
            }
            seen.machine = update.label(KERNEL, &report.build_id).label(FIXES, mark).await?;
        }
        Ok(())
    }

    /// A machine that does not run cannot be asked anything, and nothing reaches it as it wakes before virtax shows it
    /// as running. But the configuration of its agent does, so the order and the fixes go in there.
    ///
    /// Only an agent that is in its memory already can heed them. virtax 0.1.21 does not put the files of a service into
    /// a machine that got the service in its sleep, not as it wakes and not after: it takes them for given. So the agent
    /// is never set on such a machine, and taken off one that has it so, for only then can it get it once it runs.
    async fn asleep(&self, seen: &mut Seen, wanted: &Wanted, go: Go) -> Result<Standing> {
        let kernel = seen.machine.labels.get(KERNEL).cloned();
        if let Some(kernel) = &kernel {
            seen.not_made = wanted.not_made_for(kernel);
        }
        let marked = kernel.as_ref().is_some_and(|kernel| seen.machine.labels.get(FIXES) == Some(&wanted.mark(kernel)));
        let config = self.config(&seen.machine);
        let given = config.as_ref().and_then(|config| config.order().ok().flatten());
        let stopped = seen.machine.phase == Phase::Stopped;
        if config.is_none() && wanted.is_empty() {
            return Ok(Standing::Right);
        }
        if marked && given.is_none() {
            /* One that is stopped has nothing in its memory. But its agent has its last order on its disk. */
            return Ok(if stopped { Standing::Ready } else { Standing::Right });
        }
        if seen.machine.phase == Phase::Paused {
            return Ok(Standing::Not("it is paused, and nothing reaches it until it goes on".into()));
        }
        let Some(kernel) = kernel else {
            if config.is_some() && !stopped && go >= Go::Tell {
                seen.machine = self.client.machine(&seen.machine.id).set_services(self.others(&seen.machine)).await?;
            }
            return Ok(Standing::Not(format!("it is {}, and can be given the agent only once it runs", seen.machine.phase)));
        };
        let after = given.as_ref().map_or(0, |order| order.number);
        let order = wanted.order(number(after), Some(&kernel), |_| false);
        let ids = |order: &Order| order.fixes.iter().map(|fix| fix.id.clone()).collect::<BTreeSet<_>>();
        let trusts = config.is_some_and(|config| config.trust == self.trust);
        if trusts && given.is_some_and(|given| ids(&given) == ids(&order)) {
            return Ok(Standing::Ready);
        }
        if go < Go::Tell {
            return Ok(Standing::Not(format!("it is {}, and has not been told of this", seen.machine.phase)));
        }
        let config = Config { trust: self.trust.clone(), order: None }.ordering(&order);
        seen.machine = self.give(&seen.machine, &config).await?;
        seen.told = true;
        Ok(Standing::Ready)
    }

    /// Wakes a machine that sleeps without what is wanted, sees to it, and has it sleep again.
    async fn woken(&self, seen: &mut Seen, wanted: &Wanted) -> Result<Standing> {
        let before = self.asleep(seen, wanted, Go::Tell).await?;
        if before == Standing::Right {
            return Ok(before);
        }
        let handle = self.client.machine(&seen.machine.id);
        handle.wake().wait().await.context("it does not wake")?;
        seen.machine = handle.get().await?;
        let now = self.running(seen, wanted, Go::Tell).await;
        handle.hibernate().wait().await.context("it does not go back to sleep")?;
        seen.machine = handle.get().await?;
        now
    }
}

#[cfg(test)]
mod tests {
    use hotfix_agent::proto::Fix;

    use super::*;

    #[test]
    fn only_new_trouble_counts() {
        assert_eq!(hurt(0, 1 << 12), None, "a module of ours always sets this one");
        assert_eq!(hurt(1 << 9, 1 << 9 | 1 << 12), None, "it had warned before");
        assert!(hurt(1 << 9, 1 << 9 | 1 << 7).is_some_and(|why| why.contains("fault")));
        assert!(hurt(0, 1 << 9).is_some_and(|why| why.contains("warned")));
    }

    #[test]
    fn a_kernel_that_fails_the_test_of_a_fix_does_not_have_it() {
        let fix = |probe: Probe| Fix { id: "hf_1".into(), wanted: true, in_force: true, probe: probe.into(), ..Fix::default() };
        let report = |probe: Probe| Report { fixes: vec![fix(probe)], ..Report::default() };
        assert_eq!(unfixed(&report(Probe::Fixed)), None);
        assert_eq!(unfixed(&report(Probe::None)), None);
        assert_eq!(unfixed(&report(Probe::Vulnerable)), Some("hf_1"));
    }

    #[test]
    fn a_later_order_has_a_higher_number() {
        assert!(number(0) > 1_700_000_000_000);
        assert_eq!(number(u64::MAX - 1), u64::MAX);
    }
}
