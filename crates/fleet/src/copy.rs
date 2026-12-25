//! Copies of machines: as they are at one instant, with their memory and their disks, but on a network of their own that
//! nothing else is on and nothing leaves. What runs in a copy believes to be the machine, and reaches nobody.
//!
//! All that a copy is made of has its label, so that whatever became of who made it, it can be found and taken away.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use virtax::{Block, DiskId, Egress, Error, Machine, Net, Phase, Point, PointId, PointState};

use crate::{Fleet, arrived, within};

const NAME: &str = "hotfix copy";
/// On everything of a copy: which run of ours made it, the how manieth of that run it is, and after a dot when nobody can
/// need it any more, in seconds since 1970. One that is there still was left behind.
const LABEL: &str = "hotfix.copy";
/// The longest that a copy is needed for, besides the time that it is to run on for.
const NEEDED: Duration = Duration::from_secs(15 * 60);
/// The longest that it takes to make a copy, or to take one away.
const MADE_WITHIN: Duration = Duration::from_secs(180);

pub fn is_copy(machine: &Machine) -> bool {
    is_of_copy(&machine.labels)
}

pub(crate) fn is_of_copy(labels: &BTreeMap<String, String>) -> bool {
    labels.contains_key(LABEL)
}

fn since_1970(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Whether a thing with this label was left behind.
fn is_over(label: &str, now: SystemTime) -> bool {
    label.rsplit_once('.').and_then(|(_, until)| until.parse().ok()).is_none_or(|until| since_1970(now) > until)
}

/// A copy that runs. It is there until [`Fleet::discard`].
#[derive(Debug)]
#[must_use = "a copy goes on running until it is discarded"]
pub struct Copy {
    pub machine: Machine,
    label: String,
}

impl Fleet {
    fn new_label(&self, needed: Duration) -> String {
        static MADE: AtomicU64 = AtomicU64::new(0);
        let until = since_1970(SystemTime::now() + needed + NEEDED);
        format!("{}-{}.{until}", self.run, MADE.fetch_add(1, Ordering::Relaxed))
    }

    /// Copies a machine, awake or asleep, to have the copy run on for as long as `needed`. One that is awake goes on after
    /// an instant.
    ///
    /// # Errors
    ///
    /// When any part of it cannot be made. What was made is taken away again.
    pub async fn copy_of(&self, machine: &Machine, needed: Duration) -> Result<Copy> {
        let label = self.new_label(needed);
        let copy = within(MADE_WITHIN, "it takes too long", async {
            let point = self.client.machine(&machine.id).capture().name(NAME).label(LABEL, &label).await?;
            self.start(&point.id, &label).await
        });
        let copy = copy.await;
        self.or_nothing(copy, label).await.with_context(|| format!("{} cannot be copied", machine.id))
    }

    /// A machine that carries on from a point, with everything about it the copy's own.
    ///
    /// # Errors
    ///
    /// As [`Fleet::copy_of`].
    pub async fn copy_from(&self, point: &PointId, needed: Duration) -> Result<Copy> {
        let label = self.new_label(needed);
        let copy = within(MADE_WITHIN, "it takes too long", self.start(point, &label)).await;
        self.or_nothing(copy, label).await.with_context(|| format!("no machine can be made from {point}"))
    }

    async fn or_nothing(&self, copy: Result<Machine>, label: String) -> Result<Copy> {
        match copy {
            Ok(machine) => Ok(Copy { machine, label }),
            Err(error) => {
                self.take_away(|of| of == label).await.context("and what was made for it cannot be taken away")?;
                Err(error)
            }
        }
    }

    async fn start(&self, point: &PointId, label: &str) -> Result<Machine> {
        let point = self.ready(point).await?;
        let boot = self.disk_of(&point, "boot", label).await?;
        let mut create = self.client.machines().create_from_point(&point.id, &boot).name(NAME).label(LABEL, label);
        for block in point.shape.blocks().filter(|block| block.name != "boot") {
            let disk = self.disk_of(&point, &block.name, label).await?;
            create = create.block(Block::new(&block.name, disk));
        }
        let mut nets = point.shape.nets().peekable();
        if nets.peek().is_some() {
            let network = self.client.networks().create().name(NAME).label(LABEL, label).await?;
            for net in nets {
                create = create.net(Net::new(&net.name, &network.id).egress(Egress::Nothing));
            }
        }
        arrived("the copy does not start", create.wait()).await
    }

    pub(crate) async fn ready(&self, point: &PointId) -> Result<Point> {
        let point = self.client.point(point).ready().await?;
        match &point.state {
            PointState::Failed { why } => bail!("the point could not be kept: {why}"),
            _ => Ok(point),
        }
    }

    async fn disk_of(&self, point: &Point, name: &str, label: &str) -> Result<DiskId> {
        let frozen = point.disk(name).with_context(|| format!("the point has no disk {name}"))?;
        let copy = self.client.disk(frozen).copy().name(NAME).label(LABEL, label).await?;
        self.client.disk(&copy.id).ready().await?;
        Ok(copy.id)
    }

    /// Takes away a copy and all that was made for it.
    ///
    /// # Errors
    ///
    /// When some of it stays.
    pub async fn discard(&self, copy: Copy) -> Result<()> {
        self.take_away(|of| of == copy.label).await?;
        Ok(())
    }

    /// Takes away all copies that this run made, for when it is to end before its time.
    ///
    /// # Errors
    ///
    /// When some of it stays.
    pub async fn discard_all(&self) -> Result<()> {
        /* What was asked for last may still be on its way, and then it is not there yet to be taken away. */
        let mut without = 0;
        while without < 3 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            without = if self.take_away(|of| of.starts_with(&self.run)).await? == 0 { without + 1 } else { 0 };
        }
        Ok(())
    }

    /// Takes away the copies of runs that ended without doing so. How many things there were.
    ///
    /// # Errors
    ///
    /// When some of it stays.
    pub async fn discard_left_behind(&self) -> Result<usize> {
        let now = SystemTime::now();
        self.take_away(|of| is_over(of, now)).await
    }

    /// Takes away everything of the copies that `these` says so of, by their label. How many things that was. What cannot
    /// be taken away does not keep the rest.
    async fn take_away(&self, these: impl Fn(&str) -> bool) -> Result<usize> {
        within(MADE_WITHIN, "copies cannot be taken away", self.take_all_away(these)).await
    }

    async fn take_all_away(&self, these: impl Fn(&str) -> bool) -> Result<usize> {
        let these = |labels: &BTreeMap<String, String>| labels.get(LABEL).is_some_and(|of| these(of));
        let (mut count, mut failed) = (0, None);
        let mut done = |gone: Result<(), Error>| match gone {
            /* Whoever else took it away did what we were to do. */
            Ok(()) | Err(Error::Missing(_)) => count += 1,
            Err(error) => drop(failed.get_or_insert(error)),
        };
        for machine in self.client.machines().list().name(NAME).await?.iter().filter(|machine| these(&machine.labels)) {
            let handle = self.client.machine(&machine.id);
            if machine.phase != Phase::Stopped {
                /* One that does not stop cannot be removed either, and that says why. */
                let _ = handle.stop().force().wait().await;
            }
            done(handle.remove().await.map(drop));
        }
        for disk in self.client.disks().list().name(NAME).await?.iter().filter(|disk| these(&disk.labels)) {
            done(self.client.disk(&disk.id).remove().await.map(drop));
        }
        for point in self.client.points().list().name(NAME).await?.iter().filter(|point| these(&point.labels)) {
            done(self.client.point(&point.id).remove().await.map(drop));
        }
        for network in self.client.networks().list().name(NAME).await?.iter().filter(|network| these(&network.labels)) {
            done(self.client.network(&network.id).remove().await.map(drop));
        }
        match failed {
            Some(error) => Err(error.into()),
            None => Ok(count),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_is_left_behind_once_its_time_is_over() {
        let at = |seconds| UNIX_EPOCH + Duration::from_secs(seconds);
        assert!(!is_over("1f-2-0.1000", at(1000)) && is_over("1f-2-0.1000", at(1001)));
        assert!(is_over("1f-2-0", at(0)), "one from before there were times on them");
    }
}
