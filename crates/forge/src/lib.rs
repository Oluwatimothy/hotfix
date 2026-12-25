//! Makes a fix for a running kernel out of a change to its source, or says why it cannot.
//!
//! What a change does to a kernel is not to be seen in its source: a function may be inlined into forty others, and a
//! line in a header may move a member that a thousand use. So the forge compiles every file the change goes into,
//! before and after, with the compiler and the words the kernel was built with, and compares what comes out. The
//! functions that differ are the ones to replace. Each is then found in the kernel as it runs, instruction by
//! instruction; if what was compiled here is not what runs there, nothing learnt here would hold there.
//!
//! Whatever cannot be shown to be safe is refused, with the reason: see [`Refusal`].

mod account;
mod change;
mod emit;
mod flow;
mod history;
mod kernel;
mod layout;
mod module;
mod objects;
mod refusal;
mod running;
mod tree;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result};
use hotfix_fix::{Commit, Fix, Function, Import, Manifest, Module, Needless, part_of};

pub use history::History;
pub use kernel::Kernel;
pub use refusal::Refusal;
pub use tree::{Tree, files_in};

use change::Change;
use emit::{Emitted, Emitter, Imports, Pair, Shared};
use history::{Since, unknown_names};
use refusal::refuse;
use tree::Unit;

/// A change to Linux: what it says it is, and its patch.
#[derive(Clone, Debug)]
pub struct Patch {
    pub commit: Commit,
    pub text: String,
}

/// A kernel to make fixes for.
pub struct Forge {
    pub kernel: Kernel,
    /// The most of the kernel's files to compile for one fix. A change to a header may take thousands: whoever cannot
    /// wait for that gets [`TooMuch`] instead.
    pub most: usize,
    tree: Tree,
    /// The kernel's files as this compiler makes them, kept from one fix to the next.
    before: PathBuf,
    /// Held while any of them are made.
    making: Mutex<()>,
    engine: Module,
    engine_code: Vec<u8>,
}

/// A change that goes into more of the kernel's files than the forge was allowed to compile.
#[derive(Clone, Copy, Debug)]
pub struct TooMuch(pub usize);

impl std::fmt::Display for TooMuch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} files would have to be compiled", self.0)
    }
}

impl std::error::Error for TooMuch {}

/// What a fix would be made of, before anything is written.
struct Changes(Vec<Change>);

impl Forge {
    /// Opens the kernel that virtax's `guest/linux/build` left in `built`, made with the image `builder`.
    ///
    /// # Errors
    ///
    /// When it was not built, or the engine does not compile for it.
    pub fn open(built: &Path, builder: &str) -> Result<Self> {
        let tree = Tree::read(built, builder)?;
        let release = fs::read_to_string(tree.built.join("include/config/kernel.release"))
            .context("the kernel was configured, but not built")?;
        let kernel = Kernel::read(&tree.built.join("vmlinux"), release.trim())?;
        /* virtax builds a new kernel in the place of the last one, whose files are of no use to it. */
        let before = tree.built.parent().context("the tree is at the root")?.join("before").join(&kernel.id.build_id);
        fs::create_dir_all(&before)?;
        let (engine, engine_code) = module::engine(&tree, &kernel)?;
        Ok(Self { kernel, most: usize::MAX, tree, before, making: Mutex::new(()), engine, engine_code })
    }

    /// Makes a fix named `name` of `patches`, which are made in their order.
    ///
    /// # Errors
    ///
    /// With a [`Refusal`] when they cannot be made to a running kernel, and with another error when the forge itself
    /// is at a loss.
    pub fn forge(&self, name: &str, patches: &[Patch], probe: Option<Vec<u8>>) -> Result<Fix> {
        let changes = self.compile(patches)?;
        let mut imports = Imports::default();
        let (emitted, files) = self.emit(&changes, &mut imports)?;
        let id = self.id(patches, probe.as_deref());
        let code = module::fix(&self.tree, &self.kernel, &id, &emitted)?;
        /* The module's own glue uses a few things of the kernel too, by name. */
        for name in hotfix_fix::undefined(&code)? {
            if name != "hotfix_know_1" && !imports.0.contains_key(&name) {
                imports.0.insert(name.clone(), module::by_name(&self.kernel, &name)?);
            }
        }
        let functions = emitted
            .iter()
            .zip(files)
            .flat_map(|(emitted, file)| emitted.pairs.iter().map(move |pair| function(pair, &file)))
            .collect();
        Ok(Fix {
            manifest: Manifest {
                functions,
                engine: self.engine.clone(),
                code: Module { part: part_of(&code), imports: imports.0 },
                probe: probe.as_deref().map(part_of),
                ..self.manifest(id, name, patches)?
            },
            engine: self.engine_code.clone(),
            code,
            probe,
        })
    }

    /// What there is to say of any file for this kernel, whatever is in it.
    fn manifest(&self, id: String, name: &str, patches: &[Patch]) -> Result<Manifest> {
        let edge = |name: &str| {
            self.kernel.global(name).map(|symbol| symbol.address).with_context(|| format!("the kernel has no {name}"))
        };
        let (text, end) = (edge("_text")?, edge("_etext")?);
        let nothing = Module { part: part_of(&[]), imports: BTreeMap::new() };
        Ok(Manifest {
            id,
            name: name.to_owned(),
            kernel: self.kernel.id.clone(),
            text,
            text_size: end - text,
            commits: patches.iter().map(|patch| patch.commit.clone()).collect(),
            needless: None,
            functions: Vec::new(),
            engine: nothing.clone(),
            code: nothing,
            probe: None,
        })
    }

    /// Whether the kernel was built of source that has `patches` in it.
    ///
    /// # Errors
    ///
    /// When that cannot be found out.
    pub fn has(&self, patches: &[Patch]) -> Result<bool> {
        let patches = patches.iter().map(|patch| patch.text.as_str()).collect::<Vec<_>>();
        /* One that could go in as well is not known to be there. */
        Ok(patches.iter().all(|patch| !files_in(patch).is_empty()) && self.tree.has(&patches)? && !self.tree.applies(&patches)?)
    }

    /// Whether `patches` are to nothing but C, of which alone the forge knows what became of it in the kernel.
    #[must_use]
    pub fn only_c(patches: &[Patch]) -> bool {
        let files = patches.iter().flat_map(|patch| files_in(&patch.text)).collect::<Vec<_>>();
        !files.is_empty() && files.iter().all(|file| file.ends_with(".c") || file.ends_with(".h"))
    }

    /// A file that brings no code, and says that this kernel needs none of `patches`.
    ///
    /// # Errors
    ///
    /// When the kernel does not have what every kernel has.
    pub fn nothing_to_do(&self, name: &str, patches: &[Patch], why: Needless) -> Result<Fix> {
        let manifest = Manifest { needless: Some(why), ..self.manifest(self.id(patches, None), name, patches)? };
        Ok(Fix { manifest, engine: Vec::new(), code: Vec::new(), probe: None })
    }

    /// The same changes to the same kernel by the same forge, with the same test, are the same fix.
    fn id(&self, patches: &[Patch], probe: Option<&[u8]>) -> String {
        let mut from = vec![self.kernel.id.build_id.clone(), self.engine.part.sha256.clone()];
        from.extend(patches.iter().map(|patch| patch.text.clone()));
        from.extend(probe.map(|probe| part_of(probe).sha256));
        format!("hf_{}", &part_of(from.join("\0").as_bytes()).sha256[..16])
    }

    /// Makes a fix of `patch` and what it cannot be made without, out of `history` since the kernel's release: as few of
    /// the latest changes to the same files as it takes for it to apply and to compile, and whichever changes brought
    /// the names it does not compile without.
    ///
    /// # Errors
    ///
    /// As [`Forge::forge`]. When nothing before it will do, with why the first try did not.
    pub fn forge_after(&self, name: &str, patch: &Patch, history: &History, probe: Option<Vec<u8>>) -> Result<Fix> {
        let since = Since::new(history, &self.kernel.id.release, &patch.commit.id)?;
        let earlier = since.to(&files_in(&patch.text))?;
        let mut brought = Vec::<Patch>::new();
        let mut why = None;
        for from in (0..=earlier.len()).rev() {
            loop {
                let patches = since.in_order(earlier[from..].iter().chain(&brought), patch);
                if !self.tree.applies(&patches.iter().map(|patch| patch.text.as_str()).collect::<Vec<_>>())? {
                    break;
                }
                let error = match self.forge(name, &patches, probe.clone()) {
                    Err(error) if matches!(error.downcast_ref(), Some(Refusal::DoesNotCompile(_))) => error,
                    done => return done,
                };
                let missing = since.that_brought(&unknown_names(&error.to_string()), &patches)?;
                why.get_or_insert(error);
                let Some(missing) = missing else { break };
                brought.extend(self.with_its_needs(&since, missing)?);
            }
        }
        match why {
            Some(error) => Err(error),
            None => refuse!(DoesNotApply, "nor with the {} changes before it to the same files", earlier.len()),
        }
    }

    /// A change, and as few of the latest ones before it to the same files as it takes for it to apply.
    fn with_its_needs(&self, since: &Since<'_>, patch: Patch) -> Result<Vec<Patch>> {
        let earlier = since.before(&patch)?;
        for from in (0..=earlier.len()).rev() {
            let patches = since.in_order(&earlier[from..], &patch);
            if self.tree.applies(&patches.iter().map(|patch| patch.text.as_str()).collect::<Vec<_>>())? {
                return Ok(patches);
            }
        }
        Ok(vec![patch])
    }

    /// Whether any of the files that `patch` changes goes into this kernel.
    #[must_use]
    pub fn concerns(&self, patch: &str) -> bool {
        files_in(patch).iter().any(|file| !self.tree.units_of(file).is_empty() || !self.tree.closed_units_of(file).is_empty())
    }

    fn compile(&self, patches: &[Patch]) -> Result<Changes> {
        if let Some(patch) = patches.iter().find(|patch| files_in(&patch.text).is_empty()) {
            refuse!(DoesNotApply, "{:?} names no file that it changes", patch.commit.title);
        }
        if !patches.iter().any(|patch| self.concerns(&patch.text)) {
            refuse!(NotInThisKernel);
        }
        let mut changed = self.tree.copy()?;
        for patch in patches {
            changed.apply(&patch.text)?;
        }
        changed.number_as_before()?;
        let mut units = BTreeSet::new();
        let mut unused = None;
        for file in changed.files() {
            let extension = Path::new(&file).extension().and_then(|extension| extension.to_str()).unwrap_or_default();
            let into = self.tree.units_of(&file);
            match extension {
                "c" | "h" => units.extend(into),
                _ if file.starts_with("Documentation/") || file.starts_with("tools/") || file.starts_with("MAINTAINERS") => {}
                _ => unused = unused.or(Some(file)),
            }
        }
        /* What builds the kernel, or is assembled into it, matters only if the C beside it is in this kernel. */
        let closed = changed.files().iter().flat_map(|file| self.tree.closed_units_of(file)).collect::<BTreeSet<_>>();
        if units.is_empty() && closed.is_empty() {
            refuse!(NotInThisKernel);
        }
        if let Some(file) = unused {
            refuse!(NotOnlyC, "{file}");
        }
        if units.len() + closed.len() > self.most {
            return Err(TooMuch(units.len() + closed.len()).into());
        }

        let out = changed.place.path().join("out");
        fs::create_dir(&out)?;
        self.keep(&closed)?;
        for (unit, object) in &self.tree.compile(&changed.path(), &out, &closed)? {
            let (before, after) = (fs::read(self.kept(unit))?, fs::read(object)?);
            if !account::is_same(&objects::Object::parse(&before)?, &objects::Object::parse(&after)?) {
                refuse!(NotOnlyC, "what {} becomes, which is no C of the kernel's own", unit.source);
            }
        }
        let (mut changes, mut other) = (Vec::new(), None);
        /* One file for each that was changed tells most of what there is to refuse, long before all of them would. */
        let first =
            changed.files().iter().filter_map(|file| self.tree.units_of(file).into_iter().next()).collect::<BTreeSet<_>>();
        let rest = units.difference(&first).cloned().collect();
        for units in [first, rest] {
            self.keep(&units)?;
            let made = self.tree.compile(&changed.path(), &out, &units)?.into_iter().collect::<Vec<_>>();
            let compared = at_once(&made, |(unit, object)| {
                let (before, after) = (fs::read(self.kept(unit))?, fs::read(object)?);
                fs::remove_file(object)?;
                let what = layout::disagreement(&before, &after)?;
                match (change::compare(unit, objects::Object::parse(&before)?, objects::Object::parse(&after)?), what) {
                    (Ok(Some(_)) | Err(_), Some(what)) => refuse!(Layout, "{what}"),
                    (change, what) => Ok((change?, what)),
                }
            });
            for one in compared {
                let (change, what) = one?;
                changes.extend(change);
                other = other.or(what);
            }
        }
        /* A file whose code is the same may still make or keep what now looks different to the code that is not. */
        if let Some(what) = other.filter(|_| !changes.is_empty()) {
            refuse!(Layout, "{what}");
        }
        for change in &changes {
            self.check_moved(change)?;
        }
        if changes.iter().all(|change| change.replaced.is_empty()) {
            refuse!(NotInThisKernel);
        }
        Ok(Changes(changes))
    }

    /// Refuses what is new in its file, but not in the kernel: it was in another one, and all that nobody compiled anew goes
    /// on with that.
    fn check_moved(&self, change: &Change) -> Result<()> {
        let brought = change.data.iter().filter(|(_, fate)| **fate == change::Fate::Brought).map(|(thing, _)| thing);
        for &thing in change.new.iter().chain(brought) {
            let symbol = &change.after.symbols[thing];
            if symbol.global && self.kernel.global(&symbol.name).is_some() {
                refuse!(
                    Unknown,
                    "{} comes to {} from another file, and the kernel has it there",
                    symbol.name,
                    change.unit.source
                );
            }
        }
        Ok(())
    }

    /// Has the kernel's own version of each unit at hand, compiled the way the changed ones will be.
    fn keep(&self, units: &BTreeSet<Unit>) -> Result<()> {
        let _making = self.making.lock().unwrap_or_else(PoisonError::into_inner);
        let missing = units.iter().filter(|unit| !self.kept(unit).exists()).cloned().collect::<BTreeSet<_>>();
        if missing.is_empty() {
            return Ok(());
        }
        /* Made beside the kept ones, so that one which is there is whole. */
        let made = tempfile::Builder::new().prefix(".making-").tempdir_in(&self.before)?;
        for (unit, object) in self.tree.compile(&self.tree.built, made.path(), &missing)? {
            fs::rename(object, self.kept(&unit))?;
        }
        Ok(())
    }

    /// Compiles the kernel's own version of everything ahead, which the first fixes would otherwise wait for.
    ///
    /// # Errors
    ///
    /// When something of it does not compile.
    pub fn warm(&self) -> Result<()> {
        self.keep(&self.tree.units())
    }

    fn kept(&self, unit: &Unit) -> PathBuf {
        self.before.join(format!("{}.o", unit.object.replace('/', "__")))
    }

    fn emit(&self, changes: &Changes, imports: &mut Imports) -> Result<(Vec<Emitted>, Vec<String>)> {
        let (also, shared) = changes.shared(&self.kernel)?;
        let (mut emitted, mut files) = (Vec::new(), Vec::new());
        for (number, (change, also)) in changes.0.iter().zip(&also).enumerate() {
            let needs = change.needs(also)?;
            if needs.is_empty() {
                continue;
            }
            let one = Emitter::new(&self.kernel, change, imports, &shared, number)?.emit(&needs)?;
            emitted.push(one);
            files.push(change.unit.source.clone());
        }
        Ok((emitted, files))
    }
}

impl Changes {
    /// What the units use of each other: for each what it has to bring for others, and all that is so used.
    fn shared(&self, kernel: &Kernel) -> Result<(Vec<BTreeSet<usize>>, Shared)> {
        let mut also = vec![BTreeSet::new(); self.0.len()];
        let mut shared = Shared::default();
        loop {
            let mut wanted = BTreeSet::new();
            for (change, also) in self.0.iter().zip(&also) {
                for thing in change.needs(also)? {
                    for &other in change.after.refers(thing)?.keys() {
                        let symbol = &change.after.symbols[other];
                        if symbol.section.is_none() && kernel.global(&symbol.name).is_none() {
                            wanted.insert(symbol.name.clone());
                        }
                    }
                }
            }
            wanted.retain(|name| !shared.brought.contains(name) && !shared.opened.contains_key(name));
            if wanted.is_empty() {
                return Ok((also, shared));
            }
            for name in wanted {
                if let Some((at, thing)) = self.0.iter().enumerate().find_map(|(at, change)| Some((at, change.brings(&name)?))) {
                    also[at].insert(thing);
                    shared.brought.insert(name);
                    continue;
                }
                /* Nobody brings it and it compiles, so the kernel has it, for one file alone until now. */
                let mut there = kernel.all(&name);
                let (Some(symbol), None) = (there.next(), there.next()) else {
                    refuse!(
                        NotTheRunningCode,
                        "the changed code uses {name}, which this kernel does not have, or has more than one of"
                    );
                };
                shared.opened.insert(name, Import { address: symbol.address, moves: !symbol.absolute });
            }
        }
    }
}

/// Does the same with each of `items`, as many at a time as there are processors, and has what came of each in its place.
fn at_once<Item: Sync, Done: Send>(items: &[Item], work: impl Fn(&Item) -> Result<Done> + Sync) -> Vec<Result<Done>> {
    let next = AtomicUsize::new(0);
    let some = || {
        let take = || {
            let at = next.fetch_add(1, Ordering::Relaxed);
            items.get(at).map(|item| (at, work(item)))
        };
        std::iter::from_fn(take).collect::<Vec<_>>()
    };
    let mut done = std::thread::scope(|scope| {
        let threads = std::thread::available_parallelism().map_or(1, usize::from).min(items.len());
        let at_work = (0..threads).map(|_| scope.spawn(some)).collect::<Vec<_>>();
        at_work
            .into_iter()
            .flat_map(|one| one.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect::<Vec<_>>()
    });
    done.sort_by_key(|(at, _)| *at);
    done.into_iter().map(|(_, one)| one).collect()
}

fn function(pair: &Pair, file: &str) -> Function {
    Function {
        name: pair.name.clone(),
        file: file.to_owned(),
        address: pair.old.address,
        size: pair.old.size,
        new_size: pair.new_size,
    }
}

/// How many functions of each file a set of changes replaces, for whoever wants to say so.
#[must_use]
pub fn by_file(functions: &[Function]) -> BTreeMap<&str, Vec<&str>> {
    let mut files = BTreeMap::<_, Vec<_>>::new();
    for function in functions {
        files.entry(function.file.as_str()).or_default().push(function.name.as_str());
    }
    files
}
