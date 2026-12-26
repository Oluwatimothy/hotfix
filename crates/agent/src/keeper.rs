//! Keeps the kernel as the order says: it has the order and the fixes, compares them with what the kernel runs, and
//! has the engine make up the difference.

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use hotfix_fix::{Fix, Kernel, Trust};
use prost::Message;
use rustix::fs::{MemfdFlags, memfd_create};

use crate::disk::{Disk, takes_no_writes};
use crate::log::{few, say};
use crate::many::at_once;
use crate::proto::{self, Order, Probe, Report, Trial};
use crate::{Config, ORDERED, SPEAKS, engine, kernel, unpack};

/// The longest that the tests of all fixes may take together.
const PROBES_MOST: Duration = Duration::from_secs(5);
/// How long the engine tries for, unless an order says otherwise.
const WAIT: Duration = Duration::from_secs(1);
/// How long a machine that is about to be captured may take until it is.
const CAPTURED_WITHIN: Duration = Duration::from_secs(5);
/// How long a change is on trial for. A machine that goes down within that time comes back without the fixes.
const TRIAL: Duration = Duration::from_secs(60);

const ORDER_FILE: &str = "order";
const TRIAL_FILE: &str = "trial";

pub struct Keeper {
    /// Where the order and the fixes are kept, so that a machine which starts anew needs nobody to tell it again.
    place: PathBuf,
    /// Where an order that was given while the machine did not run is found.
    ordered: PathBuf,
    kernel: Kernel,
    boot: String,
    trust: Trust,
    order: Order,
    fixes: BTreeMap<String, Fix>,
    probed: BTreeMap<String, Probe>,
    /// Whether the kernel has changed since the fixes' tests were run.
    unprobed: bool,
    trouble: String,
    /// The files that came with the order, by the ids of their fixes, until they are on the disk and the order too.
    unsaved: Option<BTreeMap<String, Arc<Vec<u8>>>>,
    disk: Disk,
    /// Whether virtax waits for this, and nobody uses the machine before it is done.
    pub is_urgent: bool,
    /// Whether the order that lay ready was taken, and is of no use there once it is on the disk.
    laid_ready: bool,
    unkept: String,
    /// What the order there is did to this machine, if that was no good. Nothing is put in then until something else is
    /// ordered.
    harm: String,
    trial: Option<(Instant, Trial)>,
    /// What the disk has about the last trial, or will have once it takes writes.
    last_trial: Option<Trial>,
    /// Until when the disk is not to have the trial.
    captured_until: Option<Instant>,
    /// Whether the order has been through its trial, on this kernel.
    proven: bool,
    /// Say what the kernel runs, and how it does.
    look: fn() -> Result<Option<engine::State>>,
    health: fn() -> proto::Health,
}

impl Keeper {
    /// # Errors
    ///
    /// When the running kernel does not say which one it is.
    pub fn new(place: &Path) -> Result<Self> {
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim().to_owned();
        Ok(Self::on(place, Path::new(ORDERED), kernel::running()?, boot))
    }

    fn on(place: &Path, ordered: &Path, kernel: Kernel, boot: String) -> Self {
        Self {
            place: place.to_owned(),
            ordered: ordered.to_owned(),
            kernel,
            boot,
            trust: Trust::default(),
            order: Order::default(),
            fixes: BTreeMap::new(),
            probed: BTreeMap::new(),
            unprobed: true,
            trouble: String::new(),
            unsaved: None,
            disk: Disk::default(),
            is_urgent: true,
            laid_ready: false,
            unkept: String::new(),
            harm: String::new(),
            trial: None,
            last_trial: None,
            captured_until: None,
            proven: false,
            look: engine::look,
            health: kernel::health,
        }
    }

    /// Takes a configuration, and then the last order there is.
    ///
    /// # Errors
    ///
    /// When it cannot be read, or the order that lies ready is none.
    pub fn configure(&mut self, config: &str) -> Result<()> {
        let config: Config = match config {
            "" | "null" => Config::default(),
            text => serde_json::from_str(text).context("the configuration is not understood")?,
        };
        self.trust = Trust::read(config.trust.iter().map(String::as_str))?;
        /* A key that is no longer trusted vouches for nothing: what is kept is opened again. */
        self.save();
        self.fixes.clear();
        self.remember();
        self.take_ordered()
    }

    fn remember(&mut self) {
        if self.last_trial.is_none() && !self.disk.is_behind() {
            let kept = fs::read(self.place.join(TRIAL_FILE)).ok();
            self.last_trial = kept.and_then(|bytes| Trial::decode(&*bytes).ok());
        }
        let kept = fs::read(self.place.join(ORDER_FILE)).ok().and_then(|bytes| Order::decode(&*bytes).ok());
        /* One that went well and is not on the disk by itself lacks its fixes there. The one before it has them. */
        let tried = self.last_trial.clone().filter(|trial| !trial.over || !trial.harm.is_empty());
        let tried = tried.and_then(|trial| trial.ordered);
        for order in kept.into_iter().chain(tried) {
            if order.number > self.order.number {
                self.order = order;
            }
        }
        self.fetch();
        self.recall();
    }

    /// Reads those of the ordered fixes that are on the disk and not here.
    fn fetch(&mut self) {
        for id in self.lacks() {
            let file = self.place.join(format!("{id}.hotfix"));
            match fs::read(&file).map_err(Into::into).and_then(|bytes| Fix::open(&bytes, &self.trust)) {
                Ok(fix) if fix.manifest.id == id && fix.manifest.kernel == self.kernel => {
                    self.fixes.insert(id, fix);
                }
                Ok(_) => say(format_args!("{} is another fix than its name says", file.display())),
                Err(_) if !file.exists() => {}
                Err(error) => say(format_args!("{} is not used: {error:#}", file.display())),
            }
        }
    }

    /// Finds out how the order has gone so far, which may have been before the machine started anew.
    fn recall(&mut self) {
        let trial = self.last_trial.clone();
        let of_this = |trial: &Trial| trial.order == self.order.number && trial.build_id == self.kernel.build_id;
        let Some(trial) = trial.filter(|trial| self.trial.is_none() && of_this(trial)) else { return };
        if trial.over && trial.harm.is_empty() {
            self.proven = true;
        } else if trial.over {
            self.harm = trial.harm;
        } else if trial.boot == self.boot {
            self.trial = Some((Instant::now(), trial));
        } else {
            self.harm = format!("the machine went down within {TRIAL:?} of being changed, and is up again without the change");
        }
    }

    /// The ids of the ordered fixes that are for this kernel.
    fn wanted(&self) -> Vec<String> {
        let mine = self.order.fixes.iter().filter(|fix| fix.build_id == self.kernel.build_id);
        mine.map(|fix| fix.id.clone()).collect()
    }

    /// The fixes that are to stay at hand: those that are ordered, and those that the kernel runs, for they may be ordered
    /// again. None when nobody can tell which those are.
    fn needed(&self) -> Option<Vec<String>> {
        let state = (self.look)().ok()?.unwrap_or_default();
        let on = state.fixes.into_iter().filter(|fix| fix.on).map(|fix| fix.id);
        Some(self.wanted().into_iter().chain(on).collect())
    }

    /// Takes the order that was given while the machine did not run, if there is one.
    ///
    /// # Errors
    ///
    /// As [`Keeper::take`]. It stays where it is then.
    pub fn take_ordered(&mut self) -> Result<()> {
        let bytes = match fs::read(&self.ordered) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            bytes => bytes.with_context(|| self.ordered.display().to_string())?,
        };
        let order = Order::decode(&*bytes).context("the order that lies ready is not understood")?;
        if order.number < self.order.number {
            let _ = self.disk.remove(vec![self.ordered.clone()]);
            return Ok(());
        }
        self.take(order)?;
        self.laid_ready = true;
        Ok(())
    }

    /// Takes an order, unless it is older than the one there is.
    ///
    /// # Errors
    ///
    /// When a file that comes with it is no fix that is trusted. The order before it stays then.
    pub fn take(&mut self, mut order: Order) -> Result<()> {
        if order.number < self.order.number {
            return Ok(());
        }
        let files = unpack(&std::mem::take(&mut order.files))?;
        let fixes = at_once(&files, self.is_urgent, |file| Fix::open(file, &self.trust))?;
        let (had, before) = (self.wanted(), std::mem::replace(&mut self.order, order).number);
        if self.order.number > before && self.wanted() == had {
            self.renumber(before);
        } else if self.order.number > before {
            (self.trial, self.proven) = (None, false);
            self.harm.clear();
            /* It may have lain ready before, and have brought the machine down. */
            self.recall();
        }
        /* What is of no use any more goes, from here as from the disk: whoever wants it again has to bring it again. */
        let mut unsaved = self.unsaved.take().unwrap_or_default();
        for (file, fix) in files.into_iter().zip(fixes) {
            if fix.manifest.kernel == self.kernel {
                unsaved.insert(fix.manifest.id.clone(), Arc::new(file));
                self.fixes.insert(fix.manifest.id.clone(), fix);
            }
        }
        if let Some(needed) = self.needed() {
            self.fixes.retain(|id, _| needed.contains(id));
            unsaved.retain(|id, _| needed.contains(id));
        }
        self.unsaved = Some(unsaved);
        self.fetch();
        Ok(())
    }

    /// The same fixes were ordered by another number. How they have gone so far, well or not, goes for that one too.
    fn renumber(&mut self, before: u64) {
        let of_that = |trial: &Trial| trial.order == before;
        if let Some((_, trial)) = self.trial.as_mut().filter(|(_, trial)| of_that(trial)) {
            trial.order = self.order.number;
        }
        if let Some(trial) = self.last_trial.clone().filter(of_that) {
            self.write_trial(&Trial { order: self.order.number, ..trial });
        }
    }

    /// Puts the order on the disk, and the fixes that came with it, if they are not there yet. Whoever waits for the kernel
    /// to be changed need not wait for this: a machine that starts without one of them says so, and is told again.
    pub fn save(&mut self) {
        let Some(files) = self.unsaved.take() else { return };
        let named = files.iter().map(|(id, file)| (format!("{id}.hotfix"), file.clone())).collect();
        let order = vec![(ORDER_FILE.to_owned(), Arc::new(self.order.encode_to_vec()))];
        /* The order comes after the files that it takes, so that it is never there without them. */
        let kept = if self.disk.is_behind() {
            /* It has enough to do, and all that it is given has to stay in memory until then. */
            Err(takes_no_writes())
        } else {
            self.disk.keep(&self.place, named).and_then(|()| self.disk.keep(&self.place, order))
        };
        let unkept = match kept {
            Ok(()) => {
                self.tidy();
                if std::mem::take(&mut self.laid_ready) {
                    let _ = self.disk.remove(vec![self.ordered.clone()]);
                }
                String::new()
            }
            /* The kernel is fixed all the same. Only the next one that starts will have to be told, unless there is room
             * before that. */
            Err(error) => {
                self.unsaved = Some(files);
                format!("the order cannot be kept in {}: {error:#}", self.place.display())
            }
        };
        if !unkept.is_empty() && unkept != self.unkept {
            say(&unkept);
        }
        self.unkept = unkept;
    }

    /// Takes the fixes that are of no use any more off the machine's disk, and from here as well. Nobody brings a fix again
    /// that is said to be here, and one that is only here is not there when the machine starts anew.
    fn tidy(&mut self) {
        let Some(needed) = self.needed() else { return };
        self.fixes.retain(|id, _| needed.contains(id));
        let there = fs::read_dir(&self.place).into_iter().flatten().flatten().map(|entry| entry.path());
        let is_of_no_use = |path: &PathBuf| {
            let is_fix = path.extension().is_some_and(|extension| extension == "hotfix");
            is_fix && !needed.iter().any(|id| path.file_stem().is_some_and(|stem| stem == id.as_str()))
        };
        let _ = self.disk.remove(there.filter(is_of_no_use).collect());
    }

    /// From here on, whatever goes wrong is taken for the order's doing. That is on the disk before the kernel changes.
    fn begin_trial(&mut self) {
        let trial = Trial {
            order: self.order.number,
            build_id: self.kernel.build_id.clone(),
            boot: self.boot.clone(),
            before: Some((self.health)()),
            over: self.proven,
            harm: String::new(),
            ordered: None,
        };
        self.write_trial(&trial);
        self.trial = Some((Instant::now(), trial));
    }

    fn end_trial(&mut self, well: bool) {
        let trial = self.trial.take();
        self.proven = well;
        match trial {
            Some((_, trial)) if well || !self.harm.is_empty() => {
                self.write_trial(&Trial { over: true, harm: self.harm.clone(), ..trial });
            }
            _ => {
                self.last_trial = None;
                let _ = self.disk.remove(vec![self.place.join(TRIAL_FILE)]);
            }
        }
    }

    fn write_trial(&mut self, trial: &Trial) {
        let trial = Trial { ordered: Some(self.order.clone()), ..trial.clone() };
        let file = vec![(TRIAL_FILE.to_owned(), Arc::new(trial.encode_to_vec()))];
        self.last_trial = Some(trial);
        if let Err(error) = self.disk.keep(&self.place, file) {
            say(format_args!("if the machine goes down now, nobody will know why: {error:#}"));
        }
    }

    /// The machine is about to be captured. One that never ran on may start from what its disk has by then, such as when it
    /// is stopped in its sleep. That is not to look as if it had gone down, so the disk is without the trial meanwhile.
    pub fn is_captured(&mut self) {
        self.save();
        if self.trial.is_some() && !self.proven {
            self.captured_until = Some(Instant::now() + CAPTURED_WITHIN);
            self.last_trial = None;
            let _ = self.disk.remove(vec![self.place.join(TRIAL_FILE)]);
        }
    }

    /// The machine runs on after that.
    pub fn goes_on(&mut self) {
        self.captured_until = None;
        self.watch();
    }

    /// Looks whether a change that is on trial has done harm.
    pub fn watch(&mut self) {
        if self.captured_until.is_some_and(|until| until <= Instant::now()) {
            self.captured_until = None;
        }
        if let (Some((_, trial)), None, None) = (&self.trial, &self.last_trial, self.captured_until) {
            self.write_trial(&trial.clone());
        }
        let Some((begun, trial)) = &self.trial else { return };
        let over = begun.elapsed() >= TRIAL;
        if let Some(harm) = kernel::harm(&trial.before.unwrap_or_default(), &(self.health)())
            && self.harm.is_empty()
        {
            self.harm = format!("{harm} after it was changed");
            say(format_args!("order {}: {}", self.order.number, self.harm));
        }
        if over {
            self.end_trial(self.harm.is_empty());
        }
    }

    /// The machine is about to stop, which is not the same as to go down.
    pub fn leave(&mut self) {
        self.save();
        self.watch();
        if self.trial.is_some() {
            self.end_trial(self.proven);
        }
    }

    /// Whether there is something to come back to: a change on trial, or an order not carried out.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.trial.is_some() || self.is_unsettled()
    }

    /// Whether the order is not carried out, though it may be another time.
    #[must_use]
    pub fn is_unsettled(&self) -> bool {
        !self.trouble.is_empty() && self.harm.is_empty()
    }

    /// Has the kernel run what the order says and nothing else, trying for as long as the order allows or `most`.
    pub fn settle(&mut self, most: Duration) {
        let wait = match self.order.wait {
            0 => WAIT,
            ms => Duration::from_millis(ms.into()),
        };
        self.trouble = match self.make_up(wait.min(most)) {
            Ok(()) => String::new(),
            Err(error) => format!("{error:#}"),
        };
        if !self.trouble.is_empty() {
            say(format_args!("order {} is not carried out: {}", self.order.number, self.trouble));
        }
    }

    fn lacks(&self) -> Vec<String> {
        self.wanted().into_iter().filter(|id| !self.fixes.contains_key(id)).collect()
    }

    fn make_up(&mut self, wait: Duration) -> Result<()> {
        /* What went wrong before this is not to be taken for a part of how things were before the next change. */
        self.watch();
        let wanted = self.wanted();
        let there = (self.look)()?;
        let other = there.as_ref().map(|state| state.engine).filter(|engine| *engine != engine::OURS);
        let state = there.unwrap_or_default();
        let on = |id: &str| state.fixes.iter().any(|fix| fix.id == id && fix.on);
        let off = state.fixes.iter().filter(|fix| fix.on && !wanted.contains(&fix.id)).map(|fix| &*fix.id).collect::<Vec<_>>();
        let new = wanted.iter().filter(|id| !on(id)).map(|id| &**id).collect::<Vec<_>>();
        if !new.is_empty() && !self.harm.is_empty() {
            bail!("{}", self.harm);
        }
        let lacks = self.lacks();
        if !lacks.is_empty() {
            bail!("the machine does not have {}", few(&lacks));
        }
        if new.is_empty() && off.is_empty() {
            return lost(&state);
        }
        /* To take a fix back may go wrong as well. */
        self.begin_trial();
        let changed = self.change(&new, &off, &state, other, wait);
        if changed.is_err() {
            /* It may have failed because of what it did. */
            self.watch();
            if self.trial.is_some() {
                self.end_trial(self.proven && self.harm.is_empty());
            }
        } else if !off.is_empty() {
            /* Once the order is on the disk, what was taken out is of no use there. */
            self.unsaved.get_or_insert_default();
        }
        self.unprobed |= changed.is_ok();
        changed
    }

    fn change(&self, new: &[&str], off: &[&str], state: &engine::State, other: Option<u32>, wait: Duration) -> Result<()> {
        let text = kernel::text()?;
        let mut loads = Vec::new();
        for id in new.iter().filter(|id| !state.fixes.iter().any(|fix| fix.id == **id)) {
            if let Some(other) = other {
                bail!("its kernel has engine {other} until it starts again, and this is for engine {}", engine::OURS);
            }
            let fix = self.fixes.get(*id).with_context(|| format!("the machine does not have {id}"))?;
            loads.push((fix, text.wrapping_sub(fix.manifest.text)));
        }
        if let Some((fix, slide)) = loads.first()
            && !engine::there()
        {
            kernel::load(&fix.manifest.engine, fix.engine.clone(), *slide).context("the engine")?;
        }
        at_once(&loads, self.is_urgent, |(fix, slide)| {
            kernel::load(&fix.manifest.code, fix.code.clone(), *slide).with_context(|| fix.manifest.name.clone())
        })?;
        let state = engine::switch(new, off, wait)?;
        let last = state.last.clone().unwrap_or_default();
        if last.result != 0 {
            let inside = if last.inside.is_empty() { String::new() } else { format!(": {}", last.inside.join(", ")) };
            bail!("nothing was changed, as {}{inside}", last.why);
        }
        say(format_args!(
            "order {}: on {}, off {}, the processors stood still for {:?}, {} of {} tasks were kept for {:?}",
            self.order.number,
            few(new),
            few(off),
            last.stopped,
            last.kept,
            last.tasks,
            last.kept_for
        ));
        lost(&state)
    }

    /// Runs the test that each fix brings, on the kernel as it is now, if it has changed since they were run last.
    pub fn probe(&mut self) {
        if !std::mem::take(&mut self.unprobed) {
            return;
        }
        let mut running = Vec::new();
        for (id, fix) in &self.fixes {
            let Some(program) = &fix.probe else { continue };
            match start(program) {
                Ok(child) => running.push((id.clone(), child)),
                Err(error) => {
                    say(format_args!("the test of {id} cannot be run: {error:#}"));
                    self.probed.insert(id.clone(), Probe::Unknown);
                }
            }
        }
        let begun = Instant::now();
        while !running.is_empty() {
            let late = begun.elapsed() > PROBES_MOST;
            running.retain_mut(|(id, child)| {
                let said = match child.try_wait() {
                    Ok(None) if !late => return true,
                    Ok(Some(status)) if status.code() == Some(0) => Probe::Fixed,
                    Ok(Some(status)) if status.code() == Some(1) => Probe::Vulnerable,
                    _ => Probe::Unknown,
                };
                if late {
                    let _ = child.kill().and_then(|()| child.wait());
                }
                self.probed.insert(std::mem::take(id), said);
                false
            });
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// How things are, as the kernel shows them now.
    #[must_use]
    pub fn report(&mut self) -> Report {
        self.save();
        self.watch();
        let (state, mut trouble) = match (self.look)() {
            Ok(state) => (state.unwrap_or_default(), self.trouble.clone()),
            Err(error) => (engine::State::default(), format!("{error:#}")),
        };
        let wanted = self.wanted();
        if trouble.is_empty()
            && let Err(error) = lost(&state)
        {
            trouble = format!("{error:#}");
        }
        let mut ids = wanted.clone();
        ids.extend(state.fixes.iter().map(|fix| fix.id.clone()).filter(|id| !wanted.contains(id)));
        Report {
            release: self.kernel.release.clone(),
            build_id: self.kernel.build_id.clone(),
            order: self.order.number,
            fixes: ids
                .into_iter()
                .map(|id| proto::Fix {
                    name: self.fixes.get(&id).map(|fix| fix.manifest.name.clone()).unwrap_or_default(),
                    wanted: wanted.contains(&id),
                    in_force: state.fixes.iter().any(|fix| fix.id == id && fix.in_force()),
                    probe: self.probed.get(&id).copied().unwrap_or(Probe::None).into(),
                    id,
                })
                .collect(),
            lacks: self.lacks(),
            trouble,
            last: state.last.map(|last| proto::Move {
                result: last.result,
                stopped_ns: nanoseconds(last.stopped),
                tasks: last.tasks,
                walked: last.walked,
                tries: last.tries,
                kept: last.kept,
                kept_ns: nanoseconds(last.kept_for),
                inside: last.inside,
            }),
            boot: self.boot.clone(),
            harm: self.harm.clone(),
            speaks: SPEAKS,
            unkept: self.unkept.clone(),
        }
    }
}

fn nanoseconds(time: Duration) -> u64 {
    u64::try_from(time.as_nanos()).unwrap_or(u64::MAX)
}

/// A fix that is on, but that the kernel's text no longer leads to, is what must never go unseen.
fn lost(state: &engine::State) -> Result<()> {
    for fix in state.fixes.iter().filter(|fix| fix.on) {
        let lost = fix.functions.iter().filter(|(_, there)| !there).map(|(name, _)| &**name).collect::<Vec<_>>();
        ensure!(lost.is_empty(), "{} is on, but something else wrote over {}", fix.id, few(&lost));
    }
    Ok(())
}

/// Starts a fix's test, from memory: it ends with 0 on a kernel that has the fix, and with 1 on one that needs it.
fn start(program: &[u8]) -> Result<Child> {
    let mut file = fs::File::from(memfd_create("hotfix-test", MemfdFlags::CLOEXEC)?);
    file.write_all(program)?;
    let mut test = Command::new(format!("/proc/self/fd/{}", file.as_raw_fd()));
    Ok(test.env_clear().stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?)
}

#[cfg(test)]
mod tests {
    use hotfix_fix::{Key, Manifest, Module, part_of};

    use super::*;
    use crate::proto::Ordered;

    fn kernel(build_id: &str) -> Kernel {
        Kernel { release: "6.18.66".into(), build_id: build_id.into() }
    }

    fn fix(id: &str, build_id: &str, key: &Key) -> Result<Vec<u8>> {
        let module = |bytes: &[u8]| Module { part: part_of(bytes), imports: BTreeMap::new() };
        let manifest = Manifest {
            id: id.into(),
            name: "a fix".into(),
            kernel: kernel(build_id),
            text: 0,
            text_size: 0,
            needless: None,
            commits: Vec::new(),
            functions: Vec::new(),
            engine: module(b"e"),
            code: module(b"c"),
            probe: None,
        };
        Fix { manifest, engine: b"e".to_vec(), code: b"c".to_vec(), probe: None }.seal(key)
    }

    fn order(number: u64, fixes: &[(&str, &str)], files: Vec<Vec<u8>>) -> Order {
        let fixes = fixes.iter().map(|(id, build_id)| Ordered { id: (*id).into(), build_id: (*build_id).into() }).collect();
        let raw = files.iter().flat_map(|file| [&(file.len() as u32).to_le_bytes(), &file[..]].concat()).collect::<Vec<_>>();
        Order { number, fixes, files: zstd::encode_all(&raw[..], 3).unwrap_or_default(), wait: 0 }
    }

    fn on(place: &tempfile::TempDir, kernel: Kernel, boot: String) -> Keeper {
        Keeper::on(&place.path().join("kept"), &place.path().join("ordered"), kernel, boot)
    }

    fn told(keeper: &mut Keeper, order: Order) -> Result<()> {
        keeper.take(order)?;
        keeper.save();
        Ok(())
    }

    fn config(key: &Key) -> String {
        format!(r#"{{"trust":["{}"]}}"#, key.public())
    }

    #[test]
    fn keeps_what_it_was_ordered_over_a_restart() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let mut keeper = on(&place, kernel("aa"), String::new());
        keeper.configure(&config(&key))?;
        told(&mut keeper, order(5, &[("hf_1", "aa"), ("hf_2", "bb")], vec![fix("hf_1", "aa", &key)?, fix("hf_2", "bb", &key)?]))?;
        assert_eq!((keeper.wanted(), keeper.lacks()), (vec!["hf_1".to_owned()], vec![]), "hf_2 is for another kernel");

        let mut again = on(&place, kernel("aa"), String::new());
        again.configure(&config(&key))?;
        assert_eq!((again.order.number, again.lacks()), (5, vec![]));

        let mut newer = on(&place, kernel("bb"), String::new());
        newer.configure(&config(&key))?;
        assert_eq!(newer.lacks(), ["hf_2"], "a machine that started with another kernel needs that one's fix");
        Ok(())
    }

    #[test]
    fn what_is_no_longer_ordered_has_to_be_brought_again() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let there = |id: &str| place.path().join(format!("kept/{id}.hotfix")).exists();
        let mut keeper = on(&place, kernel("aa"), String::new());
        assert!(!there("hf_1"));
        keeper.configure(&config(&key))?;
        told(&mut keeper, order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        assert!(there("hf_1"));
        told(&mut keeper, order(6, &[("hf_2", "aa")], vec![fix("hf_2", "aa", &key)?]))?;
        assert!(there("hf_2") && !there("hf_1"));
        told(&mut keeper, order(7, &[("hf_1", "aa")], vec![]))?;
        assert_eq!(keeper.lacks(), ["hf_1"], "one that starts again would not have it either");
        told(&mut keeper, order(8, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        assert!(keeper.lacks().is_empty() && there("hf_1"));
        Ok(())
    }

    #[test]
    fn an_order_that_cannot_be_kept_leaves_the_last_one_whole() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let mut keeper = on(&place, kernel("aa"), String::new());
        keeper.configure(&config(&key))?;
        told(&mut keeper, order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        assert!(keeper.unkept.is_empty());
        /* In the way of the file that is written first. */
        fs::create_dir(place.path().join("kept/.hf_2.hotfix.new"))?;
        told(&mut keeper, order(6, &[("hf_2", "aa")], vec![fix("hf_2", "aa", &key)?]))?;
        assert!(!keeper.unkept.is_empty() && keeper.lacks().is_empty(), "it has it for as long as it runs, and says so");
        let mut again = on(&place, kernel("aa"), String::new());
        again.configure(&config(&key))?;
        assert_eq!((again.order.number, again.lacks()), (5, vec![]));
        /* Nothing is lost if there is room later on. */
        fs::remove_dir(place.path().join("kept/.hf_2.hotfix.new"))?;
        assert!(keeper.report().unkept.is_empty());
        let mut again = on(&place, kernel("aa"), String::new());
        again.configure(&config(&key))?;
        assert_eq!((again.order.number, again.lacks()), (6, vec![]));
        Ok(())
    }

    #[test]
    fn a_fix_brings_its_test_and_that_is_run() -> Result<()> {
        let place = tempfile::tempdir()?;
        let mut keeper = on(&place, kernel("aa"), String::new());
        let key = Key::from_bytes([1; 32]);
        for (id, program) in [("hf_1", &fs::read("/bin/true")?[..]), ("hf_2", &fs::read("/bin/false")?), ("hf_3", b"no program")]
        {
            let fix = Fix::open(&fix(id, "aa", &key)?, &Trust::read([&*key.public()])?)?;
            keeper.fixes.insert(id.into(), Fix { probe: Some(program.to_vec()), ..fix });
        }
        keeper.probe();
        let said = keeper.probed.into_values().collect::<Vec<_>>();
        assert_eq!(said, [Probe::Fixed, Probe::Vulnerable, Probe::Unknown]);
        assert!(!place.path().join("kept").exists(), "nothing of that is on the disk");
        Ok(())
    }

    #[test]
    fn one_that_is_stopped_in_its_sleep_did_not_go_down() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let boot = |boot: &str| -> Result<Keeper> {
            let mut keeper = on(&place, kernel("aa"), boot.into());
            keeper.configure(&config(&key))?;
            Ok(keeper)
        };
        let mut keeper = boot("1")?;
        told(&mut keeper, order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        keeper.begin_trial();
        keeper.is_captured();
        keeper.watch();
        assert!(boot("2")?.harm.is_empty(), "nothing was wrong with it");
        keeper.goes_on();
        assert!(keeper.trial.is_some() && !boot("3")?.harm.is_empty(), "it woke, and then it went down");

        let mut keeper = boot("4")?;
        told(&mut keeper, order(6, &[], vec![]))?;
        keeper.begin_trial();
        keeper.is_captured();
        keeper.captured_until = Some(Instant::now());
        keeper.watch();
        assert!(!boot("5")?.harm.is_empty(), "it ran on after a point was made of it, and then it went down");
        Ok(())
    }

    #[test]
    fn a_disk_that_takes_no_writes_holds_nobody_up() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let mut keeper = on(&place, kernel("aa"), String::new());
        keeper.configure(&config(&key))?;
        told(&mut keeper, order(5, &[], Vec::new()))?;
        /* Whoever opens this to write waits until somebody reads. */
        let stuck = place.path().join("kept/.hf_1.hotfix.new");
        ensure!(Command::new("mkfifo").arg(&stuck).status()?.success());
        keeper.take(order(6, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        let begun = Instant::now();
        assert!(keeper.report().unkept.contains("takes no writes"));
        keeper.begin_trial();
        assert!(keeper.trial.is_some() && keeper.report().unkept.contains("takes no writes"), "it goes on without");
        assert!(begun.elapsed() < Duration::from_millis(500), "and waits only once: {:?}", begun.elapsed());
        let file = &keeper.unsaved.as_ref().context("nothing is unsaved")?["hf_1"];
        assert_eq!(Arc::strong_count(file), 2, "it is given to the disk once, however often somebody asks");
        keeper.harm = "it was no good".into();
        keeper.end_trial(false);
        keeper.take(order(7, &[("hf_1", "aa")], Vec::new()))?;

        let mut reader = fs::File::open(&stuck)?;
        fs::remove_file(&stuck)?;
        std::io::copy(&mut reader, &mut std::io::sink())?;
        while keeper.disk.is_behind() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(keeper.report().unkept.is_empty());
        let mut again = on(&place, kernel("aa"), String::new());
        again.configure(&config(&key))?;
        assert_eq!((again.order.number, again.lacks(), &*again.harm), (7, vec![], "it was no good"));
        Ok(())
    }

    #[test]
    fn an_order_that_is_on_trial_and_cannot_be_kept_does_not_do_away_with_the_last_one() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let boot = |boot: &str| -> Result<Keeper> {
            let mut keeper = on(&place, kernel("aa"), boot.into());
            keeper.configure(&config(&key))?;
            Ok(keeper)
        };
        let mut keeper = boot("1")?;
        told(&mut keeper, order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        fs::create_dir(place.path().join("kept/.hf_2.hotfix.new"))?;
        keeper.take(order(6, &[("hf_1", "aa"), ("hf_2", "aa")], vec![fix("hf_2", "aa", &key)?]))?;
        keeper.begin_trial();
        keeper.save();
        assert!(!boot("2")?.harm.is_empty() && boot("2")?.order.number == 6, "it went down on that one");
        keeper.end_trial(true);
        let again = boot("3")?;
        assert_eq!((again.order.number, again.lacks()), (5, vec![]), "it was stopped, and has what it can have");
        Ok(())
    }

    fn runs_the_first() -> Result<Option<engine::State>> {
        let fixes = vec![engine::Fix { id: "hf_1".into(), on: true, functions: vec![] }];
        Ok(Some(engine::State { fixes, ..engine::State::default() }))
    }

    #[test]
    fn what_the_kernel_still_runs_stays_at_hand() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let there = |id: &str| place.path().join(format!("kept/{id}.hotfix")).exists();
        let mut keeper = on(&place, kernel("aa"), "1".into());
        keeper.configure(&config(&key))?;
        told(&mut keeper, order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        /* What takes over from it could not go in yet, and is given up again. */
        keeper.look = runs_the_first;
        told(&mut keeper, order(6, &[("hf_2", "aa")], vec![fix("hf_2", "aa", &key)?]))?;
        assert!(there("hf_1") && there("hf_2"));
        told(&mut keeper, order(7, &[("hf_1", "aa")], vec![]))?;
        assert!(keeper.lacks().is_empty() && there("hf_1") && !there("hf_2"));
        keeper.look = || bail!("it has been at work for too long");
        told(&mut keeper, order(8, &[], vec![]))?;
        assert!(there("hf_1"), "nobody knows whether the kernel runs it");
        Ok(())
    }

    #[test]
    fn what_was_taken_back_has_to_be_brought_again() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let mut keeper = on(&place, kernel("aa"), "1".into());
        keeper.configure(&config(&key))?;
        told(&mut keeper, order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        /* It is in force as it is taken back, and out by the time that this is on the disk. */
        keeper.look = runs_the_first;
        keeper.take(order(6, &[], Vec::new()))?;
        assert!(keeper.fixes.contains_key("hf_1"));
        keeper.look = || Ok(None);
        keeper.save();
        assert!(!place.path().join("kept/hf_1.hotfix").exists());
        told(&mut keeper, order(7, &[("hf_1", "aa")], Vec::new()))?;
        assert_eq!(keeper.report().lacks, ["hf_1"], "or the machine would start anew without it");
        told(&mut keeper, order(8, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        let mut again = on(&place, kernel("aa"), "2".into());
        again.configure(&config(&key))?;
        assert!(again.lacks().is_empty());
        Ok(())
    }

    #[test]
    fn harm_is_seen_by_the_next_agent_though_it_ended_the_last() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let mut keeper = on(&place, kernel("aa"), "1".into());
        keeper.configure(&config(&key))?;
        told(&mut keeper, order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        keeper.health = proto::Health::default;
        keeper.begin_trial();
        let mut again = on(&place, kernel("aa"), "1".into());
        again.health = || proto::Health { faults: 1, ..proto::Health::default() };
        again.configure(&config(&key))?;
        again.settle(Duration::ZERO);
        assert!(again.harm.contains("fault") && again.trouble == again.harm, "{}", again.trouble);
        assert!(!again.is_unsettled(), "and the same is not put in again");
        assert_eq!(again.report().harm, again.harm);
        Ok(())
    }

    #[test]
    fn harm_is_known_to_the_next_kernel_though_its_order_was_never_kept() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let mut keeper = on(&place, kernel("aa"), "1".into());
        keeper.configure(&config(&key))?;
        keeper.take(order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        keeper.health = proto::Health::default;
        keeper.begin_trial();
        keeper.health = || proto::Health { faults: 1, ..proto::Health::default() };
        keeper.watch();
        keeper.end_trial(false);
        let mut again = on(&place, kernel("aa"), "2".into());
        again.configure(&config(&key))?;
        assert_eq!((again.report().order, &again.harm), (5, &keeper.harm));
        assert!(!again.harm.is_empty() && !again.is_unsettled());
        Ok(())
    }

    #[test]
    fn an_order_may_be_taken_twice_before_it_is_saved() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let mut keeper = on(&place, kernel("aa"), String::new());
        keeper.configure(&config(&key))?;
        for _ in 0..2 {
            keeper.take(order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        }
        keeper.save();
        assert_eq!(keeper.unkept, "");
        Ok(())
    }

    #[test]
    fn an_order_lies_ready_until_it_is_taken() -> Result<()> {
        let (place, key, other) = (tempfile::tempdir()?, Key::from_bytes([1; 32]), Key::from_bytes([2; 32]));
        let ready = place.path().join("ordered");
        let mut keeper = on(&place, kernel("aa"), String::new());
        keeper.configure(&config(&key))?;
        fs::write(&ready, order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &other)?]).encode_to_vec())?;
        assert!(keeper.take_ordered().is_err() && ready.exists(), "who signed it is not trusted yet");
        keeper.configure(&config(&other))?;
        assert!(keeper.lacks().is_empty() && ready.exists(), "it is not on the disk yet");
        keeper.save();
        assert_eq!((keeper.order.number, ready.exists()), (5, false));
        fs::write(&ready, order(4, &[], vec![]).encode_to_vec())?;
        keeper.take_ordered()?;
        keeper.save();
        assert_eq!((keeper.order.number, ready.exists()), (5, false), "an older one is of no use to anybody");
        let mut again = on(&place, kernel("aa"), String::new());
        again.configure(&config(&other))?;
        assert_eq!((again.order.number, again.lacks()), (5, vec![]));
        Ok(())
    }

    #[test]
    fn a_machine_that_went_down_before_its_order_was_kept_does_without_too() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let laid = order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]).encode_to_vec();
        fs::write(place.path().join("ordered"), laid)?;
        let mut keeper = on(&place, kernel("aa"), "1".into());
        keeper.configure(&config(&key))?;
        keeper.begin_trial();
        assert!(!place.path().join("kept/hf_1.hotfix").exists());
        /* As it starts, virtax puts the same order there again. */
        let mut again = on(&place, kernel("aa"), "2".into());
        again.configure(&config(&key))?;
        assert!(!again.harm.is_empty() && again.order.number == 5);
        again.take(order(6, &[], vec![]))?;
        assert!(again.harm.is_empty() && again.lacks().is_empty());
        Ok(())
    }

    #[test]
    fn what_a_machine_went_down_on_is_known_though_its_fixes_were_not_on_the_disk() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let mut keeper = on(&place, kernel("aa"), "1".into());
        keeper.configure(&config(&key))?;
        told(&mut keeper, order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        keeper.take(order(6, &[("hf_1", "aa"), ("hf_2", "aa")], vec![fix("hf_2", "aa", &key)?]))?;
        keeper.begin_trial();
        assert!(!place.path().join("kept/hf_2.hotfix").exists());
        let mut again = on(&place, kernel("aa"), "2".into());
        again.configure(&config(&key))?;
        assert!(!again.harm.is_empty());
        assert_eq!((again.order.number, again.lacks()), (6, vec!["hf_2".to_owned()]));
        told(&mut again, order(7, &[("hf_1", "aa")], vec![]))?;
        assert!(again.harm.is_empty() && again.lacks().is_empty(), "the one from before is still there, and right as it was");
        Ok(())
    }

    #[test]
    fn a_machine_that_went_down_does_without() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let boot = |kernel_id: &str, boot: &str| -> Result<Keeper> {
            let mut keeper = on(&place, kernel(kernel_id), boot.into());
            keeper.configure(&config(&key))?;
            Ok(keeper)
        };
        let mut keeper = boot("aa", "1")?;
        told(&mut keeper, order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        keeper.begin_trial();
        assert!(boot("aa", "1")?.harm.is_empty(), "only the agent went down");
        assert!(boot("bb", "2")?.harm.is_empty(), "it was another kernel");
        let mut keeper = boot("aa", "2")?;
        keeper.settle(Duration::ZERO);
        assert!(!keeper.harm.is_empty() && !keeper.trouble.is_empty() && !keeper.is_unsettled());
        assert!(!boot("aa", "3")?.harm.is_empty(), "and it stays so");
        told(&mut keeper, order(6, &[("hf_1", "aa")], vec![]))?;
        assert!(!keeper.harm.is_empty() && !boot("aa", "3")?.harm.is_empty(), "the same by another number is no better");
        told(&mut keeper, order(7, &[], vec![]))?;
        assert!(keeper.harm.is_empty(), "until something else is wanted");

        told(&mut keeper, order(8, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        keeper.begin_trial();
        keeper.leave();
        told(&mut keeper, order(9, &[("hf_1", "aa")], vec![]))?;
        assert!(boot("aa", "4")?.harm.is_empty(), "it was stopped, which is no harm");
        keeper.begin_trial();
        keeper.end_trial(true);
        told(&mut keeper, order(10, &[("hf_1", "aa")], vec![]))?;
        let mut keeper = boot("aa", "5")?;
        assert!(keeper.proven && keeper.order.number == 10);
        keeper.begin_trial();
        assert!(boot("aa", "6")?.harm.is_empty(), "it had run on well for long enough before");
        Ok(())
    }

    #[test]
    fn harm_is_remembered_until_something_else_is_ordered() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let boot = |boot: &str| -> Result<Keeper> {
            let mut keeper = on(&place, kernel("aa"), boot.into());
            keeper.configure(&config(&key))?;
            Ok(keeper)
        };
        let mut keeper = boot("1")?;
        told(&mut keeper, order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        keeper.begin_trial();
        keeper.harm = "it warned".into();
        keeper.end_trial(false);
        assert_eq!(boot("1")?.harm, "it warned", "though the agent started anew");
        let mut again = boot("2")?;
        assert_eq!(again.harm, "it warned", "though the machine did");
        again.settle(Duration::ZERO);
        assert_eq!((&*again.trouble, again.is_unsettled()), ("it warned", false), "and the same is not put in again");
        told(&mut keeper, order(5, &[("hf_1", "aa")], vec![]))?;
        assert!(!keeper.harm.is_empty(), "the same order again excuses nothing");
        told(&mut keeper, order(6, &[("hf_1", "aa")], vec![]))?;
        assert!(!keeper.harm.is_empty() && boot("1")?.harm == "it warned", "nor does the same by another number");
        told(&mut keeper, order(7, &[], vec![]))?;
        assert!(keeper.harm.is_empty() && boot("1")?.harm.is_empty());
        Ok(())
    }

    #[test]
    fn an_older_order_changes_nothing() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let mut keeper = on(&place, kernel("aa"), String::new());
        keeper.configure(&config(&key))?;
        told(&mut keeper, order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        told(&mut keeper, order(4, &[], vec![]))?;
        assert_eq!((keeper.order.number, keeper.wanted().len()), (5, 1));
        Ok(())
    }

    #[test]
    fn a_fix_of_somebody_else_changes_nothing() -> Result<()> {
        let (place, key, other) = (tempfile::tempdir()?, Key::from_bytes([1; 32]), Key::from_bytes([2; 32]));
        let mut keeper = on(&place, kernel("aa"), String::new());
        keeper.configure(&config(&key))?;
        assert!(keeper.take(order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &other)?])).is_err());
        assert_eq!(keeper.order.number, 0);

        told(&mut keeper, order(6, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        keeper.configure(&config(&other))?;
        assert_eq!(keeper.lacks(), ["hf_1"], "who signed it is trusted no longer");
        Ok(())
    }
}
