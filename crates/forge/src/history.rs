//! Linux's history: a git repository to take changes from.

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
        let text = self.git(&["diff-tree", "-p", "--no-color", "--no-ext-diff", "--no-renames", "--full-index", "--root", &id])?;
        Ok(Patch { commit: Commit { id, title, needed: false }, text })
    }

    /// The commits after the release `release` and before `patch` that change the same files.
    ///
    /// # Errors
    ///
    /// When the release is not in the repository.
    pub fn before(&self, patch: &Patch, release: &str) -> Result<Vec<Patch>> {
        let range = format!("v{release}..{}^", patch.commit.id);
        let files = files_in(&patch.text);
        let mut args = vec!["rev-list", "--reverse", "--no-merges", &range, "--"];
        args.extend(files.iter().map(String::as_str));
        self.git(&args)?.lines().map(|id| self.patch(id)).collect()
    }
}
