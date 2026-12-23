//! The tasks repo's git: a batch of changes is pulled before, each change
//! committed, then the batch pulled and pushed together. Output is captured,
//! so a verb's stdout is its own and the dashboard's terminal stays clean; a
//! failure carries what git said.
//!
//! Taskania processes share the checkout, so each locks the repo from its first
//! pull to its push. Nothing else that touches the repo takes the lock.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Git<'a> {
    root: &'a Path,
    /// Told each time one of the batch's git commands finishes, whether it
    /// succeeded or not.
    ran: &'a dyn Fn(),
    /// The directories one of which exists while a rebase is open.
    rebase_dirs: Vec<PathBuf>,
    /// Dropping it lets the next process in; so does dying.
    _lock: File,
}

impl<'a> Git<'a> {
    /// The repo, waiting for whoever holds it. `ran` hears neither this nor a
    /// failed pull's cleanup: they are not part of the batch.
    pub fn lock(root: &'a Path, ran: &'a dyn Fn()) -> Result<Git<'a>, String> {
        let cannot = |e: String| format!("error: cannot lock {}: {e}", root.display());
        // A linked worktree has its own rebase state but shares the lock.
        let paths = run(
            root,
            &[
                "rev-parse",
                "--git-common-dir",
                "--git-path",
                "rebase-merge",
                "--git-path",
                "rebase-apply",
            ],
        )
        .map_err(cannot)?;
        let mut paths = paths.lines().map(|p| root.join(p));
        let file = paths.next().unwrap_or_default().join("taskania.lock");
        let lock = File::options()
            .create(true)
            .append(true)
            .open(&file)
            .and_then(|f| f.lock().map(|()| f))
            .map_err(|e| cannot(format!("{}: {e}", file.display())))?;
        let git = Git {
            root,
            ran,
            rebase_dirs: paths.collect(),
            _lock: lock,
        };
        git.refuse_mid_rebase()?;
        Ok(git)
    }

    /// Catch up before a change. A failure is no reason not to make it: the
    /// pull after the commit tries again. Only a rebase still open is, when
    /// the cleanup failed too.
    pub fn pull(&self) -> Result<(), String> {
        let _ = self.pull_rebase();
        self.refuse_mid_rebase()
    }

    /// Commit everything changed under the root.
    pub fn commit(&self, message: &str) -> Result<(), String> {
        self.run(&["add", "-A"])?;
        self.run(&["commit", "-m", message])
    }

    /// Push what was committed, on top of whatever landed meanwhile.
    pub fn push(&self) -> Result<(), String> {
        self.pull_rebase()?;
        self.run(&["push"])
    }

    /// A conflict leaves the checkout mid-rebase, off its branch, where the
    /// next commit would be lost: put it back. But not a rebase someone opened
    /// by hand since `lock` checked.
    fn pull_rebase(&self) -> Result<(), String> {
        let theirs = self.rebasing();
        let pulled = self.run(&["pull", "--rebase"]);
        if pulled.is_err() && !theirs {
            let _ = run(self.root, &["rebase", "--abort"]);
        }
        pulled
    }

    /// A commit would land in the middle of an open rebase, amid conflicts
    /// someone is resolving by hand.
    fn refuse_mid_rebase(&self) -> Result<(), String> {
        if self.rebasing() {
            return Err(format!(
                "error: a rebase is in progress in {}; finish it by hand, then retry",
                self.root.display()
            ));
        }
        Ok(())
    }

    fn rebasing(&self) -> bool {
        self.rebase_dirs.iter().any(|d| d.exists())
    }

    fn run(&self, args: &[&str]) -> Result<(), String> {
        let done = run(self.root, args);
        (self.ran)();
        done.map(drop)
    }
}

/// Run git in `root`: its stdout, or what it said when it failed.
fn run(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("error: cannot run git: {e}"))?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
    if out.status.success() {
        return Ok(text(&out.stdout));
    }
    // `git commit` with nothing to commit says so on stdout.
    let said = [&out.stderr, &out.stdout]
        .into_iter()
        .map(|b| text(b))
        .find(|s| !s.is_empty());
    Err(said.unwrap_or_else(|| format!("error: git {} failed ({})", args[0], out.status)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TasksRepo;

    const OPEN_REBASE: [&str; 5] = [
        "-c",
        "sequence.editor=echo break >",
        "rebase",
        "-i",
        "HEAD~",
    ];

    fn refused(result: Result<(), String>) -> bool {
        result.is_err_and(|e| e.starts_with("error: a rebase is in progress"))
    }

    #[test]
    fn a_failed_pull_leaves_a_rebase_it_did_not_open() {
        let r = TasksRepo::new(&["proj"]);
        let root = r.root();
        r.seed("proj", "todo", "N001-x.md", "");
        let git = Git::lock(&root, &|| {}).unwrap();
        crate::testutil::git(&root, &OPEN_REBASE);
        assert!(refused(git.pull()));
        assert!(git.push().is_err());
        assert!(root.join(".git/rebase-merge").exists());
    }

    #[test]
    fn a_linked_worktree_has_its_own_rebase_and_a_subdirectory_its_repos() {
        let r = TasksRepo::new(&["proj"]);
        let root = r.root();
        r.seed("proj", "todo", "N001-x.md", "");
        let linked = root.with_file_name("linked");
        let linked_arg = linked.to_str().unwrap();
        crate::testutil::git(&root, &["worktree", "add", "-qb", "side", linked_arg]);
        let nested = root.join("proj");
        let lock = |dir: &Path| Git::lock(dir, &|| {}).map(drop);

        crate::testutil::git(&linked, &OPEN_REBASE);
        assert!(refused(lock(&linked)));
        assert_eq!(lock(&nested), Ok(()));

        crate::testutil::git(&root, &OPEN_REBASE);
        assert!(refused(lock(&nested)));
    }
}
