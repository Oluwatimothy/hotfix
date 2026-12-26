//! Trying a change where it can do no harm: on a copy of a machine of the fleet, in the very state that machine is in.

use std::time::{Duration, Instant};

use anyhow::Result;
use virtax::{Machine, MachineId, Point, PointId};

use crate::copy::is_of_copy;
use crate::machine::{FIXES, KERNEL, LABELS};
use crate::{Fleet, Go, Halt, Manner, Seen, Standing, Wanted};

/// On a point: the point it was made from, with other fixes in its memory.
pub const FROM: &str = "hotfix.from";
/// On a point: the one that was made from it last.
pub const NOW: &str = "hotfix.now";

/// What came of a rehearsal.
#[derive(Clone, Debug)]
pub struct Rehearsed {
    pub of: MachineId,
    pub kernel: String,
    /// How the copy stood once it had what is wanted, or the first thing about it that was not right.
    pub standing: Standing,
    /// How many fixes there are for that kernel.
    pub fixes: usize,
    pub took: Duration,
}

impl Rehearsed {
    #[must_use]
    pub fn went_well(&self) -> bool {
        self.standing.is_well()
    }
}

impl Fleet {
    /// Has a copy of `machine` do all that the fleet may be asked to: take what is wanted, run on with it for `soak`,
    /// give it up again, and take it once more. The machine itself is not touched.
    ///
    /// # Errors
    ///
    /// When no copy can be made. What goes wrong within the copy is what it is there for.
    pub async fn rehearse(&self, machine: &Machine, wanted: &Wanted, soak: Duration) -> Result<Rehearsed> {
        let begun = Instant::now();
        let copy = self.copy_of(machine, soak).await?;
        let mut kernel = machine.labels.get(KERNEL).cloned().unwrap_or_default();
        let mut standing = Standing::Right;
        for (wanted, soak) in [(wanted, soak), (&Wanted::default(), Duration::ZERO), (wanted, Duration::ZERO)] {
            let seen = self.changed(&copy.machine, wanted, soak).await;
            kernel = seen.report.as_ref().map_or(kernel, |report| report.build_id.clone());
            standing = seen.standing;
            if !standing.is_well() {
                break;
            }
        }
        /* What came of it counts, whatever is left of the copy: that is taken away later. */
        if let Err(error) = self.discard(copy).await {
            eprintln!("a copy of {} is still there: {error:#}", machine.id);
        }
        let fixes = wanted.for_kernel(&kernel).count();
        Ok(Rehearsed { of: machine.id.clone(), kernel, standing, fixes, took: begun.elapsed() })
    }

    /// Changes one machine, and looks at it again once it has run on.
    async fn changed(&self, machine: &Machine, wanted: &Wanted, soak: Duration) -> Seen {
        let machine = self.client.machine(&machine.id).get().await.unwrap_or_else(|_| machine.clone());
        /* It is ours alone, so there is nothing it may not be put through. */
        let how = Manner { halt: Halt::default(), go: Go::Wake, soak, tried: None, leave: None };
        let seen = self.see(machine.clone(), wanted, &how).await;
        tokio::time::sleep(soak).await;
        let gone = || Seen::new(machine, Standing::Not("it is gone".into()));
        self.look_again(seen, wanted, true).await.unwrap_or_else(gone)
    }

    /// Makes a point like `point`, but with what is wanted in its memory, so that every machine made from it is right
    /// from its first instruction on. The old one stays, and says which one is the new.
    ///
    /// # Errors
    ///
    /// When a machine made from it does not come to be as it is wanted.
    pub async fn bake(&self, point: &Point, wanted: &Wanted, soak: Duration) -> Result<PointId> {
        let copy = self.copy_from(&point.id, soak).await?;
        let seen = self.changed(&copy.machine, wanted, soak).await;
        let baked = match (&seen.standing, &seen.report) {
            (Standing::Right, Some(report)) => self.keep(&copy.machine, point, wanted, &report.build_id).await,
            (standing, _) => Err(anyhow::anyhow!("a machine made from it is not as it is wanted: {standing}")),
        };
        if let Err(error) = self.discard(copy).await {
            eprintln!("a machine made from {} is still there: {error:#}", point.id);
        }
        baked
    }

    async fn keep(&self, machine: &Machine, old: &Point, wanted: &Wanted, build_id: &str) -> Result<PointId> {
        let mut capture = self.client.machine(&machine.id).capture().name(&old.name);
        for (key, value) in
            old.labels.iter().filter(|(key, _)| !LABELS.contains(&key.as_str()) && ![FROM, NOW].contains(&key.as_str()))
        {
            capture = capture.label(key, value);
        }
        for tag in &old.tags {
            capture = capture.tag(tag);
        }
        let marked = capture.label(KERNEL, build_id).label(FIXES, wanted.mark(build_id)).label(FROM, old.id.as_str());
        let new = marked.wait().await?;
        self.ready(&new.id).await?;
        let mut update = self.client.point(&old.id).update();
        let labels = self.client.point(&old.id).get().await?.labels;
        for (key, value) in labels.iter().filter(|(key, _)| *key != NOW) {
            update = update.label(key, value);
        }
        update.label(NOW, new.id.as_str()).await?;
        Ok(new.id)
    }

    /// The points that a machine made from would not be right at once: those of kernels of ours without what is wanted,
    /// and those that nobody knows the kernel of. A point that has been made anew is left out.
    ///
    /// # Errors
    ///
    /// When the cluster does not answer.
    pub async fn stale_points(&self, wanted: &Wanted) -> Result<Vec<Point>> {
        let mut points = self.client.points().list().await?;
        points.retain(|point| {
            let right = |kernel: &String| point.labels.get(FIXES) == Some(&wanted.mark(kernel));
            point.inside.is_some()
                && !is_of_copy(&point.labels)
                && !point.labels.contains_key(NOW)
                && !point.labels.get(KERNEL).is_some_and(right)
        });
        Ok(points)
    }
}
