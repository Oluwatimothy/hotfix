//! What is wanted of the fleet: a directory of fixes. A file there is a fix that is to be in force everywhere, and one
//! that is taken away is to be undone everywhere.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use hotfix_agent::proto::{Order, Ordered};
use hotfix_fix::{Fix, Manifest, Trust, part_of};

#[derive(Clone, Debug)]
pub struct One {
    pub manifest: Arc<Manifest>,
    pub file: Arc<Vec<u8>>,
}

/// The fixes of a directory.
#[derive(Clone, Debug, Default)]
pub struct Wanted(Vec<One>);

impl Wanted {
    /// Reads every file `*.hotfix` of `directory`.
    ///
    /// # Errors
    ///
    /// When one is not signed by who is trusted, or two for one kernel change the same function: each of the two was
    /// made of the kernel without the other, so that no order of the two has both.
    pub fn read(directory: &Path, trust: &Trust) -> Result<Self> {
        let mut files = Vec::new();
        for entry in fs::read_dir(directory).with_context(|| format!("{} cannot be read", directory.display()))? {
            let path = entry?.path();
            if path.extension().is_some_and(|extension| extension == "hotfix") {
                files.push(path);
            }
        }
        files.sort();
        let mut fixes = Vec::new();
        for path in files {
            let file = fs::read(&path)?;
            let fix = Fix::open(&file, trust).with_context(|| path.display().to_string())?;
            fixes.push(One { manifest: Arc::new(fix.manifest), file: Arc::new(file) });
        }
        Self::of(fixes)
    }

    fn of(mut fixes: Vec<One>) -> Result<Self> {
        fixes.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
        fixes.dedup_by(|a, b| a.manifest.id == b.manifest.id);
        let mut changed = BTreeMap::new();
        for one in &fixes {
            for function in &one.manifest.functions {
                let before = changed.insert((&one.manifest.kernel, function.address), &one.manifest.name);
                ensure!(
                    before.is_none(),
                    "{:?} and {:?} both change {}: forge one fix of the two",
                    before.map(String::as_str).unwrap_or_default(),
                    one.manifest.name,
                    function.name
                );
            }
        }
        Ok(Self(fixes))
    }

    /// What each fix says of itself.
    pub fn manifests(&self) -> impl Iterator<Item = Arc<Manifest>> {
        self.0.iter().map(|one| Arc::clone(&one.manifest))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Those that the kernel with this build id is to have, or that any is for a kernel that is not known.
    pub fn for_kernel<'fixes>(&'fixes self, build_id: Option<&'fixes str>) -> impl Iterator<Item = &'fixes One> {
        let its = move |one: &&One| build_id.is_none_or(|id| one.manifest.kernel.build_id == id);
        self.0.iter().filter(its).filter(|one| one.manifest.needless.is_none())
    }

    /// The names of the fixes that there is no file of for this kernel, though there is for another. A file that says
    /// that the kernel needs nothing is one.
    #[must_use]
    pub fn not_made_for(&self, build_id: &str) -> BTreeSet<String> {
        let names = |its: bool| {
            let files = self.0.iter().filter(move |one| !its || one.manifest.kernel.build_id == build_id);
            files.map(|one| one.manifest.name.clone()).collect::<BTreeSet<_>>()
        };
        &names(false) - &names(true)
    }

    /// The fixes in a few letters: the same for the same fixes, whatever else there is.
    #[must_use]
    pub fn mark(&self, build_id: &str) -> String {
        let ids = self.for_kernel(Some(build_id)).map(|one| one.manifest.id.as_str()).collect::<Vec<_>>();
        part_of(ids.join(" ").as_bytes()).sha256[..16].to_owned()
    }

    /// The order that has a machine's kernel be as this says, with the files of the fixes that `has` does not have.
    pub fn order(&self, number: u64, build_id: Option<&str>, has: impl Fn(&str) -> bool) -> Order {
        let fixes = self
            .for_kernel(build_id)
            .map(|one| Ordered { id: one.manifest.id.clone(), build_id: one.manifest.kernel.build_id.clone() });
        let files = self.for_kernel(build_id).filter(|one| !has(&one.manifest.id)).map(|one| &*one.file);
        Order { number, fixes: fixes.collect(), files: pack(files), wait: 0 }
    }
}

/// The files as an order has them.
fn pack<'files>(files: impl Iterator<Item = &'files Vec<u8>>) -> Vec<u8> {
    let mut raw = Vec::new();
    for file in files {
        raw.extend(u32::try_from(file.len()).expect("a fix has a size that was checked").to_le_bytes());
        raw.extend(file);
    }
    if raw.is_empty() { raw } else { zstd::bulk::compress(&raw, 3).expect("memory can be written to") }
}

#[cfg(test)]
mod tests {
    use hotfix_fix::{Function, Kernel, Module, Needless};

    use super::*;

    fn one(id: &str, name: &str, build_id: &str, address: u64) -> One {
        let module = Module { part: part_of(b""), imports: BTreeMap::new() };
        let function = Function { name: "f".into(), file: "f.c".into(), address, size: 16, new_size: 16 };
        let manifest = Manifest {
            id: id.into(),
            name: name.into(),
            kernel: Kernel { release: "6".into(), build_id: build_id.into() },
            text: 0,
            text_size: 0,
            needless: None,
            commits: Vec::new(),
            functions: vec![function],
            engine: module.clone(),
            code: module,
            probe: None,
        };
        One { manifest: Arc::new(manifest), file: Arc::new(id.as_bytes().to_vec()) }
    }

    #[test]
    fn a_machine_is_ordered_what_is_for_its_kernel() -> Result<()> {
        let wanted = Wanted::of(vec![one("hf_1", "keys", "aa", 1), one("hf_2", "keys", "bb", 1), one("hf_3", "pipe", "aa", 2)])?;
        let order = wanted.order(9, Some("aa"), |id| id == "hf_1");
        assert_eq!(order.fixes.iter().map(|fix| &*fix.id).collect::<Vec<_>>(), ["hf_1", "hf_3"]);
        assert_eq!(zstd::bulk::decompress(&order.files, 99)?, b"\x04\0\0\0hf_3", "it has the other");
        assert_eq!(wanted.order(9, None, |_| false).fixes.len(), 3, "whichever kernel it turns out to have");
        assert_eq!(wanted.not_made_for("bb").into_iter().collect::<Vec<_>>(), ["pipe"]);
        assert_ne!(wanted.mark("aa"), wanted.mark("bb"));
        Ok(())
    }

    #[test]
    fn a_kernel_that_needs_nothing_is_not_one_that_was_forgotten() -> Result<()> {
        let mut has_it = one("hf_2", "keys", "bb", 1);
        let manifest = Arc::make_mut(&mut has_it.manifest);
        (manifest.needless, manifest.functions) = (Some(Needless::HasIt), Vec::new());
        let wanted = Wanted::of(vec![one("hf_1", "keys", "aa", 1), has_it])?;
        assert!(wanted.not_made_for("bb").is_empty() && wanted.not_made_for("aa").is_empty());
        assert_eq!(wanted.not_made_for("cc").into_iter().collect::<Vec<_>>(), ["keys"]);
        assert!(wanted.order(9, Some("bb"), |_| false).fixes.is_empty());
        assert_eq!(wanted.order(9, None, |_| false).fixes.len(), 1);
        Ok(())
    }

    #[test]
    fn two_fixes_of_one_function_are_refused() {
        assert!(Wanted::of(vec![one("hf_1", "a", "aa", 1), one("hf_2", "b", "aa", 1)]).is_err());
        assert!(Wanted::of(vec![one("hf_1", "a", "aa", 1), one("hf_2", "a", "bb", 1)]).is_ok());
    }
}
