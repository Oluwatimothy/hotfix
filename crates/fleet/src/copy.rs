//! Copies of machines: as they are at one instant, with their memory and their disks, but on a network of their own that
//! nothing else is on and nothing leaves. What runs in a copy believes to be the machine, and reaches nobody.
//!
//! All that a copy is made of has its label, so that whatever became of who made it, it can be found and taken away.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use virtax::{Arrival, Block, DiskId, Egress, Machine, Net, Phase, Point, PointId, PointState};

use crate::Fleet;

const NAME: &str = "hotfix copy";
/// On everything of a copy: which run of ours made it, and the how manieth of that run it is.
const LABEL: &str = "hotfix.copy";
/// No copy is needed for this long: one that is older was left behind.
const LEFT_BEHIND: Duration = Duration::from_secs(15 * 60);

pub fn is_copy(machine: &Machine) -> bool {
    machine.labels.contains_key(LABEL)
}

/// A copy that runs. It is there until [`Fleet::discard`].
#[derive(Debug)]
#[must_use = "a copy goes on running until it is discarded"]
pub struct Copy {
    pub machine: Machine,
    label: String,
}

impl Fleet {
    fn new_label(&self) -> String {
        static MADE: AtomicU64 = AtomicU64::new(0);
        format!("{}-{}", self.run, MADE.fetch_add(1, Ordering::Relaxed))
    }

    /// Copies a machine, awake or asleep. One that is awake goes on after an instant.
    ///
    /// # Errors
    ///
    /// When any part of it cannot be made. What was made is taken away again.
    pub async fn copy_of(&self, machine: &Machine) -> Result<Copy> {
        let label = self.new_label();
        let copy = async {
            let point = self.client.machine(&machine.id).capture().name(NAME).label(LABEL, &label).await?;
            self.start(&point.id, &label).await
        }
        .await;
        self.or_nothing(copy, label).await.with_context(|| format!("{} cannot be copied", machine.id))
    }

    /// A machine that carries on from a point, with everything about it the copy's own.
    ///
    /// # Errors
    ///
    /// As [`Fleet::copy_of`].
    pub async fn copy_from(&self, point: &PointId) -> Result<Copy> {
        let label = self.new_label();
        let copy = self.start(point, &label).await;
        self.or_nothing(copy, label).await.with_context(|| format!("no machine can be made from {point}"))
    }

    async fn or_nothing(&self, copy: Result<Machine>, label: String) -> Result<Copy> {
        match copy {
            Ok(machine) => Ok(Copy { machine, label }),
            Err(error) => {
                self.take_away(|of, _| of == label).await.context("and what was made for it cannot be taken away")?;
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
        match create.wait().await? {
            Arrival::Arrived(machine) => Ok(machine),
            Arrival::CalledOff { why, .. } => bail!("the copy did not start: {why}"),
            _ => bail!("somebody else asked something of the copy"),
        }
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
        self.take_away(|of, _| of == copy.label).await?;
        Ok(())
    }

    /// Takes away all copies that this run made, for when it is to end before its time.
    ///
    /// # Errors
    ///
    /// When some of it stays.
    pub async fn discard_all(&self) -> Result<()> {
        /* What was asked for last may still be on its way. */
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if self.take_away(|of, _| of.starts_with(&self.run)).await? == 0 {
                break;
            }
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
        self.take_away(|_, made| made.and_then(|made| now.duration_since(made).ok()).is_some_and(|age| age > LEFT_BEHIND)).await
    }

    /// Takes away everything of the copies that `these` says so of, by their label and when they were made. How many
    /// things that was.
    async fn take_away(&self, these: impl Fn(&str, Option<SystemTime>) -> bool) -> Result<usize> {
        let these = |labels: &BTreeMap<String, String>, made| labels.get(LABEL).is_some_and(|of| these(of, made));
        let (machines, points) = tokio::try_join!(async { self.client.machines().list().name(NAME).await }, async {
            self.client.points().list().name(NAME).await
        },)?;
        let mut count = 0;
        for machine in machines.iter().filter(|machine| these(&machine.labels, machine.made)) {
            let handle = self.client.machine(&machine.id);
            if machine.phase != Phase::Stopped {
                handle.stop().force().wait().await?;
            }
            handle.remove().await?;
            count += 1;
        }
        for disk in self.client.disks().list().name(NAME).await?.iter().filter(|disk| these(&disk.labels, disk.made)) {
            self.client.disk(&disk.id).remove().await?;
            count += 1;
        }
        for point in points.iter().filter(|point| these(&point.labels, point.made)) {
            self.client.point(&point.id).remove().await?;
            count += 1;
        }
        for network in
            self.client.networks().list().name(NAME).await?.iter().filter(|network| these(&network.labels, network.made))
        {
            self.client.network(&network.id).remove().await?;
            count += 1;
        }
        Ok(count)
    }
}
