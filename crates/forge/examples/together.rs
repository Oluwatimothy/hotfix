//! Makes the fixes that a sweep left into ones that can all be in force at the same time: those that change the same source
//! file become one, of all their commits in their order. What does not go together with the rest is left out, and named.
//!
//! together TREE BUILDER REPOSITORY RANGE FIXES OUT JOBS

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, bail, ensure};
use hotfix_fix::{Fix, Key, Manifest};
use hotfix_forge::{Forge, History};

/// Fixes that are to be one: by which commits, and what files that changes.
#[derive(Clone, Debug, Default)]
struct Group {
    /// The commits of each, those it needs included.
    of: Vec<BTreeSet<String>>,
    files: BTreeSet<String>,
}

fn files(manifest: &Manifest) -> BTreeSet<String> {
    manifest.functions.iter().map(|function| function.file.clone()).collect()
}

/// Puts those together that have a file in common.
fn merge(groups: Vec<Group>) -> Vec<Group> {
    let mut merged = Vec::<Group>::new();
    for mut group in groups {
        let (same, others) = merged.into_iter().partition::<Vec<_>, _>(|other| !other.files.is_disjoint(&group.files));
        merged = others;
        for other in same {
            group.of.extend(other.of);
            group.files.extend(other.files);
        }
        merged.push(group);
    }
    merged
}

/// Fixes that went together, and the one that they became.
type Made = Option<(Vec<BTreeSet<String>>, Fix)>;

struct Together<'all> {
    forge: &'all Forge,
    history: &'all History,
    order: HashMap<String, usize>,
}

impl Together<'_> {
    fn forge(&self, of: &[BTreeSet<String>]) -> Result<Fix> {
        let mut commits = of.iter().flatten().collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>();
        commits.sort_by_key(|commit| self.order.get(*commit));
        let patches = commits.iter().map(|commit| self.history.patch(commit)).collect::<Result<Vec<_>>>()?;
        let last = patches.last().context("there is nothing to make a fix of")?;
        self.forge.forge(&last.commit.title, &patches, None)
    }

    /// One fix of as many of a group as go together, and why the others do not.
    fn most_of(&self, group: &Group) -> (Made, Vec<String>) {
        let whole = match self.forge(&group.of) {
            Ok(fix) => return (Some((group.of.clone(), fix)), Vec::new()),
            Err(error) => error,
        };
        if group.of.len() == 1 {
            return (None, vec![format!("{:?}: {whole:#}", group.of[0])]);
        }
        let (mut best, mut left_out) = (Made::None, Vec::new());
        for one in &group.of {
            let mut of = best.as_ref().map(|(of, _)| of.clone()).unwrap_or_default();
            of.push(one.clone());
            match self.forge(&of) {
                Ok(fix) => best = Some((of, fix)),
                Err(error) => left_out.push(format!("{one:?}: {error:#}")),
            }
        }
        (best, left_out)
    }
}

fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let [tree, builder, repository, range, fixes, out, jobs] = &args[..] else { bail!("see the source for how to use this") };
    let forge = Forge::open(tree.as_ref(), builder)?;
    let history = History::at(repository.as_ref());
    let order = history.range(range)?.into_iter().enumerate().map(|(at, commit)| (commit, at)).collect::<HashMap<_, _>>();
    let key = Key::from_bytes([7; 32]);
    let mut groups = Vec::new();
    for entry in std::fs::read_dir(fixes)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "hotfix") {
            let manifest = Fix::open(&std::fs::read(&path)?, &key.trust())?.manifest;
            let commits = manifest.commits.iter().map(|commit| commit.id.clone()).collect::<BTreeSet<_>>();
            ensure!(commits.iter().all(|commit| order.contains_key(commit)), "{} needs what is not in {range}", path.display());
            groups.push(Group { files: files(&manifest), of: vec![commits] });
        }
    }
    let count = groups.len();
    let together = Together { forge: &forge, history: &history, order };
    let (mut done, mut todo) = (BTreeMap::<BTreeSet<String>, Fix>::new(), merge(groups));
    let left_out = Mutex::new(Vec::new());
    /* All of them in one may change a file that none of them does alone, so this goes on until nothing overlaps. */
    while !todo.is_empty() {
        let (next, made) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
        std::thread::scope(|scope| {
            for _ in 0..jobs.parse().unwrap_or(1) {
                scope.spawn(|| {
                    while let Some(group) = todo.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let (fix, why) = together.most_of(group);
                        left_out.lock().unwrap_or_else(PoisonError::into_inner).extend(why);
                        made.lock().unwrap_or_else(PoisonError::into_inner).extend(fix);
                    }
                });
            }
        });
        let mut all = Vec::new();
        for (of, fix) in made.into_inner().unwrap_or_else(PoisonError::into_inner) {
            all.push(Group { of, files: files(&fix.manifest) });
            done.insert(files(&fix.manifest), fix);
        }
        all.extend(done.iter().map(|(files, fix)| Group {
            of: vec![fix.manifest.commits.iter().map(|commit| commit.id.clone()).collect()],
            files: files.clone(),
        }));
        todo = merge(all).into_iter().filter(|group| !done.contains_key(&group.files)).collect();
        done.retain(|files, _| todo.iter().all(|group| group.files.is_disjoint(files)));
        eprintln!("{} fixes done, {} to be made again of ones that overlap", done.len(), todo.len());
    }
    std::fs::create_dir_all(out)?;
    let commits = done.values().flat_map(|fix| &fix.manifest.commits).map(|commit| &commit.id).collect::<BTreeSet<_>>().len();
    let functions = done.values().map(|fix| fix.manifest.functions.len()).sum::<usize>();
    for fix in done.values() {
        std::fs::write(Path::new(out).join(format!("{}.hotfix", fix.manifest.id)), fix.seal(&key)?)?;
    }
    println!("{count} fixes became {}, of {commits} commits, for {functions} functions", done.len());
    for why in left_out.into_inner().unwrap_or_else(PoisonError::into_inner) {
        println!("left out {why}");
    }
    Ok(())
}
