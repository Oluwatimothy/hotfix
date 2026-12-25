//! Makes a fix for a running kernel out of a change to its source, or says why it cannot.
//!
//! What a change does to a kernel is not to be seen in its source: a function may be inlined into forty others, and a
//! line in a header may move a member that a thousand use. So the forge compiles every file the change goes into,
//! before and after, with the compiler and the words the kernel was built with, and compares what comes out. The
//! functions that differ are the ones to replace. Each is then found in the kernel as it runs, instruction by
//! instruction; if what was compiled here is not what runs there, nothing learnt here would hold there.
//!
//! Whatever cannot be shown to be safe is refused, with the reason: see [`Refusal`].

mod change;
mod emit;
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

use anyhow::{Context, Result};
use hotfix_fix::{Commit, Fix, Function, Manifest, Module, part_of};

pub use kernel::Kernel;
pub use refusal::Refusal;
pub use tree::{Tree, files_in};

use change::Change;
use emit::{Emitted, Emitter, Imports, Pair};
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
    tree: Tree,
    /// The kernel's files as this compiler makes them, kept from one fix to the next.
    before: PathBuf,
    engine: Module,
    engine_code: Vec<u8>,
}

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
        let before = tree.built.parent().context("the tree is at the root")?.join("before");
        fs::create_dir_all(&before)?;
        let (engine, engine_code) = module::engine(&tree, &kernel)?;
        Ok(Self { kernel, tree, before, engine, engine_code })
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
        let id = self.id(patches);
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
                id,
                name: name.to_owned(),
                kernel: self.kernel.id.clone(),
                text: self.kernel.global("_text").context("the kernel has no _text")?.address,
                commits: patches.iter().map(|patch| patch.commit.clone()).collect(),
                functions,
                engine: self.engine.clone(),
                code: Module { part: part_of(&code), imports: imports.0 },
                probe: probe.as_deref().map(part_of),
            },
            engine: self.engine_code.clone(),
            code,
            probe,
        })
    }

    /// The same changes to the same kernel by the same forge are the same fix.
    fn id(&self, patches: &[Patch]) -> String {
        let mut from = vec![self.kernel.id.build_id.clone(), self.engine.part.sha256.clone()];
        from.extend(patches.iter().map(|patch| patch.text.clone()));
        format!("hf_{}", &part_of(from.join("\0").as_bytes()).sha256[..16])
    }

    fn compile(&self, patches: &[Patch]) -> Result<Changes> {
        let mut changed = self.tree.copy()?;
        for patch in patches {
            changed.apply(&patch.text)?;
        }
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
        if units.is_empty() {
            refuse!(NotInThisKernel);
        }
        if let Some(file) = unused {
            refuse!(NotOnlyC, "{file}");
        }

        let kept = units.iter().filter(|unit| !self.kept(unit).exists()).cloned().collect::<BTreeSet<_>>();
        if !kept.is_empty() {
            /* Beside the kept ones, so that one which is there is whole. */
            let made = tempfile::Builder::new().prefix(".making-").tempdir_in(&self.before)?;
            for (unit, object) in self.tree.compile(&self.tree.built, made.path(), &kept)? {
                fs::rename(object, self.kept(&unit))?;
            }
        }
        let out = changed.place.path().join("out");
        fs::create_dir(&out)?;
        let after = self.tree.compile(&changed.path(), &out, &units)?;

        let mut changes = Vec::new();
        for (unit, object) in &after {
            let (before, after) = (fs::read(self.kept(unit))?, fs::read(object)?);
            let parsed = (objects::Object::parse(&before)?, objects::Object::parse(&after)?);
            let Some(change) = change::compare(unit, parsed.0, parsed.1)? else { continue };
            if let Some(what) = layout::difference(&layout::types(&before)?, &layout::types(&after)?) {
                refuse!(Layout, "{what}");
            }
            changes.push(change);
        }
        if changes.is_empty() {
            refuse!(NotInThisKernel);
        }
        Ok(Changes(changes))
    }

    fn kept(&self, unit: &Unit) -> PathBuf {
        self.before.join(format!("{}.o", unit.object.replace('/', "__")))
    }

    fn emit(&self, changes: &Changes, imports: &mut Imports) -> Result<(Vec<Emitted>, Vec<String>)> {
        let (also, elsewhere) = changes.shared(&self.kernel)?;
        let (mut emitted, mut files) = (Vec::new(), Vec::new());
        for (number, (change, also)) in changes.0.iter().zip(&also).enumerate() {
            let needs = change.needs(also)?;
            let one = Emitter::new(&self.kernel, change, imports, &elsewhere, number)?.emit(&needs)?;
            emitted.push(one);
            files.push(change.unit.source.clone());
        }
        Ok((emitted, files))
    }
}

impl Changes {
    /// The new functions that one file brings and another uses: for each file what it has to bring for others, and
    /// their names.
    fn shared(&self, kernel: &Kernel) -> Result<(Vec<BTreeSet<usize>>, BTreeSet<String>)> {
        let mut also = vec![BTreeSet::new(); self.0.len()];
        let mut names = BTreeSet::new();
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
            wanted.retain(|name| !names.contains(name));
            if wanted.is_empty() {
                return Ok((also, names));
            }
            for name in wanted {
                let brings = self.0.iter().enumerate().find_map(|(at, change)| {
                    let is_it = |thing: &usize| change.after.symbols[*thing].name == name;
                    change.new.iter().copied().find(is_it).or_else(|| change.data.keys().copied().find(is_it)).map(|thing| (at, thing))
                });
                let Some((at, thing)) = brings else {
                    refuse!(NotTheRunningCode, "the changed code uses {name}, which this kernel does not have");
                };
                also[at].insert(thing);
                names.insert(name);
            }
        }
    }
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
