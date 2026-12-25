//! A built kernel tree, and a second one beside it that a change is made to.
//!
//! The compiler is the one the kernel was built with, in the container virtax pins it in, asked with the words the
//! kernel's own build asked with. Only two are added: each function and each piece of data gets a section of its own,
//! so that what is compared is what they are and not where they landed.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail, ensure};

use crate::refusal::refuse;

/// A source file the kernel was built from, by the object it became.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Unit {
    pub object: String,
    pub source: String,
}

impl Unit {
    /// The name the linker keeps of it.
    pub fn file(&self) -> &str {
        self.source.rsplit('/').next().unwrap_or(&self.source)
    }
}

pub struct Tree {
    /// The kernel as it was built.
    pub built: PathBuf,
    /// The image of virtax's builder.
    builder: String,
    commands: HashMap<Unit, String>,
    /// Which units each file goes into.
    into: HashMap<String, BTreeSet<Unit>>,
}

/// A copy of the tree that a change is made to. Files are shared with the built one until they are changed.
pub struct Changed<'tree> {
    tree: &'tree Tree,
    pub place: tempfile::TempDir,
    applied: Vec<String>,
}

fn run(command: &mut Command) -> Result<Output> {
    command.stdin(Stdio::null()).output().with_context(|| format!("{:?} does not start", command.get_program()))
}

fn said(output: &Output) -> String {
    let text = [&output.stdout[..], &output.stderr[..]].concat();
    String::from_utf8_lossy(&text).trim().to_owned()
}

impl Tree {
    /// Reads the tree `built`, which virtax's `guest/linux/build` made with the image `builder`.
    pub fn read(built: &Path, builder: &str) -> Result<Self> {
        let built = built.canonicalize().with_context(|| format!("{} is not there", built.display()))?;
        let mut tree = Self { built, builder: builder.to_owned(), commands: HashMap::new(), into: HashMap::new() };
        let mut left = vec![tree.built.clone()];
        while let Some(directory) = left.pop() {
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if entry.file_type()?.is_dir() {
                    /* What runs on the builder, and what the kernel's start unpacks, is no part of the kernel. */
                    if directory != tree.built || !matches!(&*name, "tools" | "scripts" | "samples" | "Documentation" | "usr") {
                        left.push(entry.path());
                    }
                } else if name.starts_with('.') && name.ends_with(".o.cmd") {
                    tree.take(&fs::read_to_string(entry.path())?);
                }
            }
        }
        ensure!(!tree.commands.is_empty(), "{} was not built", tree.built.display());
        Ok(tree)
    }

    /// Takes in what the kernel's build kept of one object.
    fn take(&mut self, kept: &str) {
        let Some((object, command)) = kept.lines().next().and_then(|line| line.strip_prefix("savedcmd_")?.split_once(" := ")) else {
            return;
        };
        let source = kept.lines().find_map(|line| line.strip_prefix("source_")?.split_once(" := "));
        let Some((_, source)) = source.filter(|(_, source)| source.ends_with(".c")) else { return };
        if object.contains("/boot/") || object.contains("/vdso/") || object.contains("/realmode/") || object.contains("/purgatory/") {
            return;
        }
        let unit = Unit { object: object.to_owned(), source: source.trim().to_owned() };
        let needs = kept
            .lines()
            .skip_while(|line| !line.starts_with("deps_"))
            .skip(1)
            .take_while(|line| !line.is_empty())
            .map(|line| line.trim().trim_end_matches('\\').trim())
            .filter(|line| !line.is_empty() && !line.starts_with('$') && !line.starts_with('/'));
        for file in needs.chain([unit.source.as_str()]) {
            self.into.entry(clean(file)).or_default().insert(unit.clone());
        }
        let command = command.split(" ; ").next().unwrap_or(command).trim().to_owned();
        self.commands.insert(unit, command);
    }

    /// The units a file goes into.
    pub fn units_of(&self, file: &str) -> BTreeSet<Unit> {
        self.into.get(file).cloned().unwrap_or_default()
    }

    fn command(&self, unit: &Unit, to: &str) -> Result<String> {
        let command = self.commands.get(unit).with_context(|| format!("nothing says how {} was made", unit.object))?;
        let words = command.split(' ').filter(|word| !word.starts_with("-Wp,-MMD")).collect::<Vec<_>>().join(" ");
        let asked = format!(" -c -o {} ", unit.object);
        ensure!(words.contains(&asked), "{} was made in a way that is not known", unit.object);
        Ok(words.replace(&asked, &format!(" -ffunction-sections -fdata-sections -g -Wno-error -c -o {to} ")))
    }

    /// Runs `script` in virtax's builder with `at` in place of the tree and `out` to write to.
    pub fn build(&self, at: &Path, out: &Path, script: &str) -> Result<Output> {
        let out = out.canonicalize()?;
        fs::write(out.join("script"), script)?;
        let volume = |from: &Path, to: &Path, how: &str| format!("{}:{}{how}", from.display(), to.display());
        run(Command::new("docker")
            .args(["run", "--rm", "--network", "none", "--env", "HOME=/tmp", "--user"])
            .arg(String::from_utf8(run(Command::new("sh").args(["-c", "printf %s:%s $(id -u) $(id -g)"]))?.stdout)?)
            .args(["--volume", &volume(at, &self.built, ":ro"), "--volume", &volume(&out, &out, "")])
            .arg("--workdir")
            .arg(&self.built)
            .arg(&self.builder)
            .args(["bash", &out.join("script").display().to_string()]))
    }

    /// Compiles `units` from the source at `at` into `out`, and says where each object is.
    pub fn compile(&self, at: &Path, out: &Path, units: &BTreeSet<Unit>) -> Result<BTreeMap<Unit, PathBuf>> {
        let out = out.canonicalize()?;
        let mut script = String::from("set -u\nrun() { bash -c \"$2\" 2> \"$1.said\" || touch \"$1.failed\"; }\nexport -f run\n");
        script.push_str("xargs -0 -P \"$(nproc)\" -n 2 bash -c 'run \"$@\"' _ < \"${0%/*}/list\"\n");
        let (mut list, mut made) = (Vec::new(), BTreeMap::new());
        for unit in units {
            let to = out.join(format!("{}.o", unit.object.replace('/', "__")));
            let name = to.display().to_string();
            for word in [&name, &self.command(unit, &name)?] {
                list.extend(word.as_bytes());
                list.push(0);
            }
            made.insert(unit.clone(), to);
        }
        fs::write(out.join("list"), list)?;
        let output = self.build(at, &out, &script)?;
        ensure!(output.status.success(), "virtax's builder does not run: {}", said(&output));
        for to in made.values() {
            if Path::new(&format!("{}.failed", to.display())).exists() || !to.exists() {
                let text = fs::read_to_string(format!("{}.said", to.display())).unwrap_or_default();
                let line = text.lines().find(|line| line.contains("error")).unwrap_or("the compiler said nothing");
                refuse!(DoesNotCompile, "{line}");
            }
        }
        Ok(made)
    }

    /// A copy to change, beside the built tree so that the two can share files.
    pub fn copy(&self) -> Result<Changed<'_>> {
        let beside = self.built.parent().context("the tree is at the root")?;
        let place = tempfile::Builder::new().prefix(".forge-").tempdir_in(beside)?;
        let output = run(Command::new("cp").arg("-al").arg(&self.built).arg(place.path().join("tree")))?;
        ensure!(output.status.success(), "the tree cannot be copied: {}", said(&output));
        Ok(Changed { tree: self, place, applied: Vec::new() })
    }
}

/// `./include/linux/x.h` and `arch/x86/kernel/../foo.h` by the name a patch gives them.
fn clean(file: &str) -> String {
    let mut parts = Vec::new();
    for part in file.split('/') {
        match part {
            "." | "" => {}
            ".." if !parts.is_empty() => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// The files a patch changes.
pub fn files_in(patch: &str) -> Vec<String> {
    let mut files = patch
        .lines()
        .filter_map(|line| line.strip_prefix("diff --git a/")?.split_once(" b/"))
        .map(|(file, _)| file.to_owned())
        .collect::<Vec<_>>();
    files.sort();
    files.dedup();
    files
}

impl Changed<'_> {
    pub fn path(&self) -> PathBuf {
        self.place.path().join("tree")
    }

    /// Makes a change to the copy, whole or not at all.
    pub fn apply(&mut self, patch: &str) -> Result<()> {
        let tree = self.path();
        for file in files_in(patch) {
            ensure!(!file.split('/').any(|part| part == ".."), "{file} is outside the kernel");
            /* What is changed here must not change in the built tree, whose file this still is. */
            let (own, shared) = (tree.join(&file), self.tree.built.join(&file));
            if own.exists() && shared.exists() && !self.applied.contains(&file) {
                fs::remove_file(&own)?;
                fs::copy(&shared, &own)?;
            }
            self.applied.push(file);
        }
        let mut stored = tempfile::NamedTempFile::new()?;
        std::io::Write::write_all(&mut stored, patch.as_bytes())?;
        let output = run(Command::new("patch")
            .args(["-p1", "--batch", "--forward", "--fuzz=0", "--no-backup-if-mismatch", "--reject-file=-", "--dry-run", "-i"])
            .arg(stored.path())
            .current_dir(&tree))?;
        if !output.status.success() {
            let text = said(&output);
            let failed = text.lines().filter(|line| line.contains("FAILED") || line.contains("can't find")).collect::<Vec<_>>();
            refuse!(DoesNotApply, "{}", if failed.is_empty() { text.clone() } else { failed.join("; ") });
        }
        let output = run(Command::new("patch")
            .args(["-p1", "--batch", "--forward", "--fuzz=0", "--no-backup-if-mismatch", "-i"])
            .arg(stored.path())
            .current_dir(&tree))?;
        if !output.status.success() {
            bail!("a change that would apply did not: {}", said(&output));
        }
        Ok(())
    }

    /// The files changed so far.
    pub fn files(&self) -> BTreeSet<String> {
        self.applied.iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_has_one_name() {
        assert_eq!(clean("./include/linux/fs.h"), "include/linux/fs.h");
        assert_eq!(clean("arch/x86/kernel/../mm/x.h"), "arch/x86/mm/x.h");
    }

    #[test]
    fn a_patch_says_what_it_changes() {
        let patch = "diff --git a/net/a.c b/net/a.c\n--- a/net/a.c\n+++ b/net/a.c\ndiff --git a/fs/b.h b/fs/b.h\n";
        assert_eq!(files_in(patch), ["fs/b.h", "net/a.c"]);
    }
}
