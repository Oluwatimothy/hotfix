//! Linux's history: a git repository to take changes from.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use hotfix_fix::Commit;

use crate::{Patch, files_in};

/// A git repository with the kernel's history in it, such as a clone of the stable tree.
pub struct History(PathBuf);

impl History {
    #[must_use]
    pub fn at(repository: &Path) -> Self {
        Self(repository.to_owned())
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let output = Command::new("git").arg("-C").arg(&self.0).args(args).output().context("git does not start")?;
        let said = String::from_utf8_lossy(&output.stderr);
        ensure!(output.status.success(), "git {}: {}", args.join(" "), said.trim());
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// The commits in a range such as `v6.18.66..v6.18.71`, the first one first.
    ///
    /// # Errors
    ///
    /// When git does not know the range.
    pub fn range(&self, range: &str) -> Result<Vec<String>> {
        let list = self.git(&["rev-list", "--reverse", "--no-merges", range, "--"])?;
        Ok(list.lines().map(ToOwned::to_owned).collect())
    }

    /// One commit.
    ///
    /// # Errors
    ///
    /// When git does not know it.
    pub fn patch(&self, commit: &str) -> Result<Patch> {
        let id = self.git(&["rev-parse", "--verify", "--end-of-options", &format!("{commit}^{{commit}}")])?.trim().to_owned();
        let title = self.git(&["show", "--no-patch", "--format=%s", &id])?.trim().to_owned();
        let text =
            self.git(&["diff-tree", "-p", "--no-color", "--no-ext-diff", "--no-renames", "--full-index", "--root", &id])?;
        Ok(Patch { commit: Commit { id, title, needed: false }, text })
    }
}

/// The changes made after a release and before a commit: what the commit may need that the release does not have. A stable
/// tree is not always in the right order, so what came later is looked at too when nothing before will do.
pub struct Since<'history> {
    history: &'history History,
    from: String,
    range: String,
    /// What came after the commit.
    later: String,
    order: HashMap<String, usize>,
}

impl<'history> Since<'history> {
    /// # Errors
    ///
    /// When the release is not in the repository.
    pub fn new(history: &'history History, release: &str, until: &str) -> Result<Self> {
        let from = format!("v{release}");
        let range = format!("{from}..{until}^");
        let order = history.range(&range)?.into_iter().enumerate().map(|(at, id)| (id, at)).collect();
        Ok(Self { history, from, range, later: format!("{until}.."), order })
    }

    fn changing(&self, range: &str, files: &[String]) -> Result<Vec<Patch>> {
        let mut args = vec!["rev-list", "--reverse", "--no-merges", range, "--"];
        args.extend(files.iter().map(String::as_str));
        self.history.git(&args)?.lines().map(|id| self.history.patch(id)).collect()
    }

    /// Those that change any of `files`.
    pub fn to(&self, files: &[String]) -> Result<Vec<Patch>> {
        self.changing(&self.range, files)
    }

    /// Those before `patch`, one of them, that change the same files.
    pub fn before(&self, patch: &Patch) -> Result<Vec<Patch>> {
        self.changing(&format!("{}..{}^", self.from, patch.commit.id), &files_in(&patch.text))
    }

    /// The first change that wrote one of `names` into a file, and is not in `already`.
    pub fn that_brought(&self, names: &[String], already: &[Patch]) -> Result<Option<Patch>> {
        for (range, name) in [&self.range, &self.later].into_iter().flat_map(|range| names.iter().map(move |name| (range, name)))
        {
            let list = self.history.git(&[
                "log",
                "--reverse",
                "--no-merges",
                "--format=%H",
                &format!("-S{name}"),
                range,
                "--",
                "*.h",
                "*.c",
            ])?;
            for id in list.lines().filter(|id| already.iter().all(|patch| patch.commit.id != **id)) {
                let patch = self.history.patch(id)?;
                if patch.text.lines().any(|line| line.starts_with('+') && line.contains(name.as_str())) {
                    return Ok(Some(patch));
                }
            }
        }
        Ok(None)
    }

    /// `patch` and the `others`, which are there for it, in the order they were made in and each once.
    pub fn in_order<'patch>(&self, others: impl IntoIterator<Item = &'patch Patch>, patch: &Patch) -> Vec<Patch> {
        let place = |patch: &Patch| self.order.get(&patch.commit.id).copied().unwrap_or(usize::MAX);
        let others = others.into_iter().filter(|other| other.commit.id != patch.commit.id).cloned();
        let (mut before, later) = others.partition::<Vec<_>, _>(|other| place(other) < place(patch));
        before.sort_by_key(place);
        let mut all = [before, vec![patch.clone()], later].concat();
        all.dedup_by(|one, other| one.commit.id == other.commit.id);
        all.iter_mut().for_each(|one| one.commit.needed = one.commit.id != patch.commit.id);
        all
    }
}

/// The names a compiler says it does not know, or knows otherwise than they are used.
pub fn unknown_names(error: &str) -> Vec<String> {
    const SAYS: [&str; 6] =
        ["implicit declaration", "undeclared", "has no member named", "unknown type name", "to function", "undefined type"];
    if !SAYS.iter().any(|says| error.contains(says)) {
        return Vec::new();
    }
    let quoted = error.split(['\'', '\u{2018}', '\u{2019}']).skip(1).step_by(2);
    let last_words = quoted.filter_map(|quoted| quoted.rsplit(' ').next());
    let is_name = |word: &&str| !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    /* What has no such member is known: the member is not. It is the last to be named, and the first to look for. */
    let mut names = last_words.filter(is_name).map(ToOwned::to_owned).collect::<Vec<_>>();
    names.reverse();
    names
}

#[cfg(test)]
mod tests {
    use super::unknown_names;

    #[test]
    fn a_compiler_s_words_name_what_is_missing() {
        let says = |error: &str| unknown_names(error).join(" ");
        assert_eq!(
            says("mm/rmap.c:1:2: error: implicit declaration of function 'clamped_end' [-Werror=implicit-function-declaration]"),
            "clamped_end"
        );
        assert_eq!(says("a.c:1:2: error: 'struct sock' has no member named 'sk_new'"), "sk_new sock");
        assert_eq!(says("a.c:1:2: error: 'LIMIT' undeclared (first use in this function)"), "LIMIT");
        assert_eq!(says("a.c:1:2: error: expected ';' before 'return'"), "");
    }
}
