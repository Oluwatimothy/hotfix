//! Keeps the kernel as the order says: it has the order and the fixes, compares them with what the kernel runs, and
//! has the engine make up the difference.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use hotfix_fix::{Fix, Kernel, Trust};
use prost::Message;

use crate::proto::{self, Order, Probe, Report};
use crate::{Config, SPEAKS, engine, kernel, unpack};

const PROBE_MOST: Duration = Duration::from_secs(5);
const WAIT: Duration = Duration::from_secs(1);

pub struct Keeper {
    /// Where the order and the fixes are kept, so that a machine which starts anew needs nobody to tell it again.
    place: PathBuf,
    kernel: Kernel,
    boot: String,
    trust: Trust,
    order: Order,
    fixes: BTreeMap<String, Fix>,
    probed: BTreeMap<String, Probe>,
    trouble: String,
}

impl Keeper {
    /// # Errors
    ///
    /// When the running kernel does not say which one it is.
    pub fn new(place: &Path) -> Result<Self> {
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim().to_owned();
        Ok(Self::on(place, kernel::running()?, boot))
    }

    fn on(place: &Path, kernel: Kernel, boot: String) -> Self {
        Self {
            place: place.to_owned(),
            kernel,
            boot,
            trust: Trust::default(),
            order: Order::default(),
            fixes: BTreeMap::new(),
            probed: BTreeMap::new(),
            trouble: String::new(),
        }
    }

    /// Takes a configuration, and the order that is in it or else the one kept from before.
    ///
    /// # Errors
    ///
    /// When it cannot be read.
    pub fn configure(&mut self, config: &str) -> Result<()> {
        let config: Config = match config {
            "" | "null" => Config::default(),
            text => serde_json::from_str(text).context("the configuration is not understood")?,
        };
        self.trust = Trust::read(config.trust.iter().map(String::as_str))?;
        /* A key that is no longer trusted vouches for nothing: what is kept is opened again. */
        self.fixes.clear();
        self.remember();
        if let Some(order) = config.order()? {
            self.take(order)?;
        }
        Ok(())
    }

    fn remember(&mut self) {
        let kept = fs::read(self.place.join("order")).ok().and_then(|bytes| Order::decode(&*bytes).ok());
        if let Some(order) = kept.filter(|order| order.number > self.order.number) {
            self.order = order;
        }
        for id in self.wanted() {
            let file = self.place.join(format!("{id}.hotfix"));
            match fs::read(&file).map_err(Into::into).and_then(|bytes| Fix::open(&bytes, &self.trust)) {
                Ok(fix) if fix.manifest.id == id && fix.manifest.kernel == self.kernel => {
                    self.fixes.insert(id, fix);
                }
                Ok(_) => println!("{} is another fix than its name says", file.display()),
                Err(_) if !file.exists() => {}
                Err(error) => println!("{} is not used: {error:#}", file.display()),
            }
        }
    }

    /// The ids of the ordered fixes that are for this kernel.
    fn wanted(&self) -> Vec<String> {
        let mine = self.order.fixes.iter().filter(|fix| fix.build_id == self.kernel.build_id);
        mine.map(|fix| fix.id.clone()).collect()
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
        let mut brought = Vec::new();
        for file in unpack(&std::mem::take(&mut order.files))? {
            let fix = Fix::open(&file, &self.trust)?;
            if fix.manifest.kernel == self.kernel {
                brought.push((file, fix));
            }
        }
        self.order = order;
        let kept = brought.iter().try_for_each(|(file, fix)| self.keep(&format!("{}.hotfix", fix.manifest.id), file));
        for (_, fix) in brought {
            self.fixes.insert(fix.manifest.id.clone(), fix);
        }
        if let Err(error) = kept.and_then(|()| self.keep("order", &self.order.encode_to_vec())) {
            /* The kernel can be fixed all the same. Only the next one that starts will have to be told. */
            println!("the order cannot be kept in {}: {error:#}", self.place.display());
        }
        self.tidy();
        Ok(())
    }

    /// Takes the files of fixes that are no longer ordered off the machine's disk.
    fn tidy(&self) {
        let wanted = self.wanted();
        for entry in fs::read_dir(&self.place).into_iter().flatten().flatten() {
            let path = entry.path();
            let is_fix = path.extension().is_some_and(|extension| extension == "hotfix");
            if is_fix && !wanted.iter().any(|id| path.file_stem().is_some_and(|stem| stem == id.as_str())) {
                let _ = fs::remove_file(path);
            }
        }
    }

    /// Writes a file so that it is there whole or not at all, whenever the machine stops.
    fn keep(&self, name: &str, bytes: &[u8]) -> Result<()> {
        fs::create_dir_all(&self.place)?;
        let (new, file) = (self.place.join(format!(".{name}.new")), self.place.join(name));
        let mut writing = fs::File::create(&new)?;
        writing.write_all(bytes)?;
        writing.sync_all()?;
        fs::rename(new, file)?;
        fs::File::open(&self.place)?.sync_all()?;
        Ok(())
    }

    /// Whether the order is not carried out, though all that it takes is here.
    #[must_use]
    pub fn unsettled(&self) -> bool {
        !self.trouble.is_empty()
    }

    /// Has the kernel run what the order says and nothing else, trying for as long as the order allows or `most`.
    pub fn settle(&mut self, most: Duration) {
        let wait = match self.order.wait {
            0 => WAIT,
            ms => Duration::from_millis(ms.into()),
        };
        self.trouble = match self.make_up(wait.min(most)) {
            Ok(changed) => {
                if changed {
                    self.probe();
                }
                String::new()
            }
            Err(error) => format!("{error:#}"),
        };
        if self.unsettled() {
            println!("order {} is not carried out: {}", self.order.number, self.trouble);
        }
    }

    fn lacks(&self) -> Vec<String> {
        self.wanted().into_iter().filter(|id| !self.fixes.contains_key(id)).collect()
    }

    /// Whether anything had to change.
    fn make_up(&mut self, wait: Duration) -> Result<bool> {
        let lacks = self.lacks();
        if !lacks.is_empty() {
            bail!("the machine does not have {}", lacks.join(", "));
        }
        let wanted = self.wanted();
        let state = engine::look()?.unwrap_or_default();
        let on = |id: &str| state.fixes.iter().any(|fix| fix.id == id && fix.on);
        let off = state.fixes.iter().filter(|fix| fix.on && !wanted.contains(&fix.id)).map(|fix| &*fix.id).collect::<Vec<_>>();
        let new = wanted.iter().filter(|id| !on(id)).map(|id| &**id).collect::<Vec<_>>();
        if new.is_empty() && off.is_empty() {
            lost(&state)?;
            return Ok(false);
        }
        for id in &new {
            if !state.fixes.iter().any(|fix| fix.id == *id) {
                self.load(id)?;
            }
        }
        let state = engine::switch(&new, &off, wait)?;
        let last = state.last.clone().unwrap_or_default();
        if last.result != 0 {
            let inside = if last.inside.is_empty() { String::new() } else { format!(": {}", last.inside.join(", ")) };
            bail!("nothing was changed, as {}{inside}", last.why);
        }
        lost(&state)?;
        println!(
            "order {}: on {new:?}, off {off:?}, the processors stood still for {:?}, {} of {} tasks were kept for {:?}",
            self.order.number, last.stopped, last.kept, last.tasks, last.kept_for
        );
        Ok(true)
    }

    fn load(&self, id: &str) -> Result<()> {
        let fix = self.fixes.get(id).with_context(|| format!("the machine does not have {id}"))?;
        let slide = kernel::text()?.wrapping_sub(fix.manifest.text);
        if !engine::there() {
            kernel::load(&fix.manifest.engine, fix.engine.clone(), slide).context("the engine")?;
        }
        kernel::load(&fix.manifest.code, fix.code.clone(), slide).with_context(|| fix.manifest.name.clone())
    }

    /// Runs the test each fix brings, on the kernel as it is now.
    pub fn probe(&mut self) {
        self.probed.clear();
        for (id, fix) in &self.fixes {
            let Some(program) = &fix.probe else { continue };
            let said = run(&self.place, id, program).unwrap_or_else(|error| {
                println!("the test of {id} cannot be run: {error:#}");
                Probe::Unknown
            });
            self.probed.insert(id.clone(), said);
        }
    }

    /// How things are, as the kernel shows them now.
    #[must_use]
    pub fn report(&self) -> Report {
        let (state, mut trouble) = match engine::look() {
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
            speaks: SPEAKS,
            boot: self.boot.clone(),
            tainted: fs::read_to_string("/proc/sys/kernel/tainted").ok().and_then(|text| text.trim().parse().ok()).unwrap_or(0),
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
        ensure!(lost.is_empty(), "{} is on, but something else wrote over {}", fix.id, lost.join(", "));
    }
    Ok(())
}

/// Runs a fix's test: 0 is a kernel that has the fix, 1 is one that needs it.
fn run(place: &Path, id: &str, program: &[u8]) -> Result<Probe> {
    fs::create_dir_all(place)?;
    let file = place.join(format!(".{id}.test"));
    fs::write(&file, program)?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o700))?;
    let child = Command::new(&file).env_clear().stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    let _ = fs::remove_file(&file);
    let (mut child, begun) = (child?, Instant::now());
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(match status.code() {
                Some(0) => Probe::Fixed,
                Some(1) => Probe::Vulnerable,
                _ => Probe::Unknown,
            });
        }
        if begun.elapsed() > PROBE_MOST {
            child.kill()?;
            child.wait()?;
            return Ok(Probe::Unknown);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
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

    fn config(key: &Key) -> String {
        format!(r#"{{"trust":["{}"]}}"#, key.public())
    }

    #[test]
    fn keeps_what_it_was_ordered_over_a_restart() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let mut keeper = Keeper::on(place.path(), kernel("aa"), String::new());
        keeper.configure(&config(&key))?;
        keeper.take(order(5, &[("hf_1", "aa"), ("hf_2", "bb")], vec![fix("hf_1", "aa", &key)?, fix("hf_2", "bb", &key)?]))?;
        assert_eq!((keeper.wanted(), keeper.lacks()), (vec!["hf_1".to_owned()], vec![]), "hf_2 is for another kernel");

        let mut again = Keeper::on(place.path(), kernel("aa"), String::new());
        again.configure(&config(&key))?;
        assert_eq!((again.order.number, again.lacks()), (5, vec![]));

        let mut newer = Keeper::on(place.path(), kernel("bb"), String::new());
        newer.configure(&config(&key))?;
        assert_eq!(newer.lacks(), ["hf_2"], "a machine that started with another kernel needs that one's fix");
        Ok(())
    }

    #[test]
    fn keeps_no_files_of_what_is_no_longer_ordered() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let there = |id: &str| place.path().join(format!("{id}.hotfix")).exists();
        let mut keeper = Keeper::on(place.path(), kernel("aa"), String::new());
        keeper.configure(&config(&key))?;
        keeper.take(order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        assert!(there("hf_1"));
        keeper.take(order(6, &[("hf_2", "aa")], vec![fix("hf_2", "aa", &key)?]))?;
        assert!(there("hf_2") && !there("hf_1"));
        keeper.take(order(7, &[("hf_1", "aa")], vec![]))?;
        assert!(keeper.lacks().is_empty(), "it has it in its memory for as long as it runs");
        Ok(())
    }

    #[test]
    fn an_older_order_changes_nothing() -> Result<()> {
        let (place, key) = (tempfile::tempdir()?, Key::from_bytes([1; 32]));
        let mut keeper = Keeper::on(place.path(), kernel("aa"), String::new());
        keeper.configure(&config(&key))?;
        keeper.take(order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        keeper.take(order(4, &[], vec![]))?;
        assert_eq!((keeper.order.number, keeper.wanted().len()), (5, 1));
        Ok(())
    }

    #[test]
    fn a_fix_of_somebody_else_changes_nothing() -> Result<()> {
        let (place, key, other) = (tempfile::tempdir()?, Key::from_bytes([1; 32]), Key::from_bytes([2; 32]));
        let mut keeper = Keeper::on(place.path(), kernel("aa"), String::new());
        keeper.configure(&config(&key))?;
        assert!(keeper.take(order(5, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &other)?])).is_err());
        assert_eq!(keeper.order.number, 0);

        keeper.take(order(6, &[("hf_1", "aa")], vec![fix("hf_1", "aa", &key)?]))?;
        keeper.configure(&config(&other))?;
        assert_eq!(keeper.lacks(), ["hf_1"], "who signed it is trusted no longer");
        Ok(())
    }
}
