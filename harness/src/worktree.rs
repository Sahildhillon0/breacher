//! Git worktrees (Stage 13, D-150): one per agent, so two agents never write the same
//! directory at once (#6). The harness makes them on the host, under the data directory, and
//! each tab's sandbox mounts its own.
//!
//! A worktree is a new branch (`breacher/work-N`) from the repository's `HEAD`, in
//! `<data dir>/breacher/worktrees/<repo>/work-N`. Merging it back is the user's decision, from
//! the review (`ctrl-r`, [`crate::worktree_view`]): the agent's changes are committed there
//! first, then merged into the branch the repository has checked out (or the worktree is
//! removed, its changes lost). The repository is the agent's to write, so git only runs the way
//! [`crate::git`] does.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::git::{Contents, Index, Repo};

/// A repository's worktrees that Breacher made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Worktrees {
    repo: Repo,
    dir: PathBuf,
}

/// One worktree on its own branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Worktree {
    pub branch: String,
    pub path: PathBuf,
}

impl Worktrees {
    /// The repository `root` is in (if any), with its worktrees under the data directory.
    pub(crate) fn discover(root: &Path) -> Option<Self> {
        let repo = Repo::find(root).ok()?;
        let name = repo.top.file_name()?.to_string_lossy().into_owned();
        // Resolved now: git prints canonical paths, and a data directory reached through a
        // link (macOS's /var, a symlinked home) would never match them.
        let dir = real(&crate::paths::worktrees_dir()?.join(name));
        Some(Self { repo, dir })
    }

    /// The same, with the repository and directory given: tests keep their worktrees in a
    /// throwaway folder instead of the user's data directory.
    #[cfg(test)]
    pub(crate) fn at(repo: PathBuf, dir: PathBuf) -> Self {
        Self { repo: Repo::find(&repo).expect("a git repository"), dir: real(&dir) }
    }

    /// Makes a worktree on a new branch from `HEAD`. Blocking (git runs).
    pub(crate) fn create(&self) -> Result<Worktree, String> {
        self.create_named("work", None)
    }

    /// Makes a worktree on a new `breacher/<kind>-N` branch, in `<kind>-N` under the worktrees
    /// directory: `work` for a tab, `worker` for a subagent (D-201). It starts from the branch of
    /// the worktree `from`, or from the repository's `HEAD`. Blocking.
    pub(crate) fn create_named(&self, kind: &str, from: Option<&Worktree>) -> Result<Worktree, String> {
        // Asked first, so a repository git can't be run on is left as it is.
        let config = self.repo.safe_config(false)?;
        std::fs::create_dir_all(&self.dir).map_err(|err| format!("{} can't be made: {err}", self.dir.display()))?;
        let dir = real(&self.dir);
        let start = from.map_or("HEAD".to_string(), |from| format!("refs/heads/{}", from.branch));
        for number in 1..=999 {
            let branch = format!("breacher/{kind}-{number}");
            let taken = self.git(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_ok();
            let path = dir.join(format!("{kind}-{number}"));
            if taken || path.exists() {
                continue;
            }
            // Only the branch and the records: the files are written apart from the repository's
            // configuration, whose filters would run here.
            let shown = path.to_string_lossy();
            self.repo
                .write(&self.repo.git_dir, &["worktree", "add", "--no-checkout", "-b", &branch, &shown, &start])?;
            let made = Worktree { branch, path: real(&path) };
            let filled = self.git_dir(&made).and_then(|git_dir| {
                let mut contents = self.repo.contents(&git_dir, &made.path, &self.dir, &config, Index::Change)?;
                contents.run(&["reset", "--hard", "--quiet"])?;
                contents.keep("breacher: made the worktree")
            });
            if let Err(why) = filled {
                let _ = self.remove(&made);
                return Err(why);
            }
            return Ok(made);
        }
        Err("no free worktree name".into())
    }

    /// Breacher's worktrees of this repository, in path order. Blocking.
    pub(crate) fn list(&self) -> Vec<Worktree> {
        let out = self.git(&["worktree", "list", "--porcelain"]).unwrap_or_default();
        let mut found: Vec<Worktree> = Vec::new();
        let (mut path, mut branch) = (None, None);
        for line in out.lines().chain([""]) {
            if let Some(shown) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(shown));
            } else if let Some(name) = line.strip_prefix("branch refs/heads/") {
                branch = Some(name.to_string());
            } else if line.is_empty() {
                if let (Some(path), Some(branch)) = (path.take(), branch.take()) {
                    // Resolved like `dir`, whatever form git printed it in.
                    let path = real(&path);
                    if path.starts_with(&self.dir) {
                        found.push(Worktree { branch, path });
                    }
                }
            }
        }
        found.sort_by(|a, b| a.path.cmp(&b.path));
        found
    }

    /// The git directory of a worktree, from the repository's own records (never from the
    /// worktree's `.git`, which the agent can replace).
    fn git_dir(&self, worktree: &Worktree) -> Result<PathBuf, String> {
        // The worktree's own path resolved, but never its `.git`: the agent can make that a
        // link to another worktree's, and following it would pick that worktree's records.
        let wanted = real(&worktree.path).join(".git");
        let entries = std::fs::read_dir(self.repo.common.join("worktrees"))
            .map_err(|err| format!("the repository has no worktree records: {err}"))?;
        for entry in entries.flatten() {
            let dir = entry.path();
            let Ok(said) = std::fs::read_to_string(dir.join("gitdir")) else { continue };
            // Relative to the record with `worktree.useRelativePaths`.
            let said = dir.join(said.trim());
            // Resolve only the record's directory (the host wrote it), never the `.git` it names.
            let said = match (said.parent(), said.file_name()) {
                (Some(parent), Some(name)) => real(parent).join(name),
                _ => said,
            };
            if said == wanted {
                return Ok(dir);
            }
        }
        Err(format!("no git records for {}", worktree.path.display()))
    }

    /// Git on the repository's branches and records.
    fn git(&self, args: &[&str]) -> Result<String, String> {
        self.repo.read(&self.repo.git_dir, args)
    }

    /// A worktree's files, through the git directory the host knows: nothing the agent writes, in
    /// the worktree (its `.git` above all) or in the repository, makes git run a program or read
    /// another repository on the host.
    fn contents(&self, worktree: &Worktree, index: Index) -> Result<Contents<'_>, String> {
        let config = self.repo.safe_config(false)?;
        self.repo.contents(&self.git_dir(worktree)?, &worktree.path, &self.dir, &config, index)
    }

    /// The commit a worktree is on.
    pub(crate) fn head(&self, worktree: &Worktree) -> Result<String, String> {
        let head = self.repo.read(&self.git_dir(worktree)?, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        Ok(head.trim().to_string())
    }

    /// The commit a worktree branched from: the common ancestor of its branch and the
    /// repository's `HEAD` now.
    fn base(&self, worktree: &Worktree) -> Result<String, String> {
        self.git(&["merge-base", &self.head(worktree)?, "HEAD"])
            .map(|base| base.trim().to_string())
            .map_err(|_| "no common history with the repository".into())
    }

    /// What changed in a worktree, one line (files changed, insertions, deletions), counting new
    /// files too. Blocking.
    pub(crate) fn stat(&self, worktree: &Worktree) -> String {
        let counted = self.base(worktree).and_then(|base| {
            let files = self.contents(worktree, Index::Look)?;
            let tracked = files.run(&diff_args(&["--shortstat", &base]))?;
            Ok((tracked.trim().to_string(), new_files(&files)?.len()))
        });
        let (tracked, new) = match counted {
            Ok(counted) => counted,
            Err(why) => return format!("its changes can't be counted ({why})"),
        };
        let new_part = match new {
            0 => String::new(),
            1 => ", 1 new file".to_string(),
            n => format!(", {n} new files"),
        };
        if tracked.is_empty() && new_part.is_empty() {
            "no changes".into()
        } else if tracked.is_empty() {
            new_part.trim_start_matches(", ").to_string()
        } else {
            format!("{tracked}{new_part}")
        }
    }

    /// Everything changed in a worktree since it branched: the full diff, new files named at
    /// the end (they have no diff until they are added), cut at [`DIFF_CAP`]. Blocking.
    pub(crate) fn diff(&self, worktree: &Worktree) -> String {
        let read = self.base(worktree).and_then(|base| {
            let files = self.contents(worktree, Index::Look)?;
            Ok((files.run(&diff_args(&[&base]))?, new_files(&files)?))
        });
        let (mut out, new) = match read {
            Ok(read) => read,
            Err(why) => return format!("the diff can't be read: {why}"),
        };
        for file in new {
            out.push_str(&format!("\nnew file: {file}\n"));
        }
        if out.trim().is_empty() {
            return "no changes".into();
        }
        if out.len() > DIFF_CAP {
            let cut = (0..=DIFF_CAP).rev().find(|&at| out.is_char_boundary(at)).unwrap_or(0);
            out.truncate(cut);
            out.push_str("\n[the diff is cut here]");
        }
        out
    }

    /// Whether nothing was done in a worktree since it was made on `start`: no commit, no changed
    /// or new file. An error means it can't be told, never that it is unused. Blocking.
    pub(crate) fn unused(&self, worktree: &Worktree, start: &str) -> Result<bool, String> {
        let branch = self.git(&["rev-parse", "--verify", &format!("refs/heads/{}^{{commit}}", worktree.branch)])?;
        if self.head(worktree)? != start || branch.trim() != start {
            return Ok(false);
        }
        let files = self.contents(worktree, Index::Look)?;
        if !files.run(&STATUS)?.trim().is_empty() {
            return Ok(false);
        }
        // A submodule's own changes aren't looked at (its git is the agent's), so one that was
        // filled in counts as work.
        let filled = |path: &String| worktree.path.join(path).join(".git").symlink_metadata().is_ok();
        Ok(!files.submodules()?.iter().any(filled))
    }

    /// Commits what the agent left in a worktree and merges its branch into the branch the
    /// repository has checked out. A conflict is aborted, leaving nothing half-merged.
    /// Blocking.
    pub(crate) fn merge(&self, worktree: &Worktree) -> Result<String, String> {
        free(worktree)?;
        // The user's own merge first: another can't start, and aborting it would throw away the
        // conflicts they resolved.
        for (head, what) in [("MERGE_HEAD", "merge"), ("CHERRY_PICK_HEAD", "cherry-pick"), ("REVERT_HEAD", "revert")] {
            if self.git(&["rev-parse", "--verify", "--quiet", head]).is_ok() {
                return Err(format!(
                    "can't merge {}: the repository has a {what} in progress; finish or abort it first. \
                     Nothing was merged.",
                    worktree.branch
                ));
            }
        }
        let config = self.repo.safe_config(true)?;
        let mut files = self.contents(worktree, Index::Change)?;
        if !files.run(&STATUS)?.trim().is_empty() {
            files.add_all()?;
            files.run(&["commit", "-q", "-m", &format!("breacher: work from {}", worktree.branch)])?;
            files.keep("commit: breacher's work")?;
        }
        let branch = self.git(&["rev-parse", "--verify", &format!("refs/heads/{}^{{commit}}", worktree.branch)])?;
        let message = format!("Merge {} (Breacher)", worktree.branch);
        let mut repo = self.repo.contents(&self.repo.git_dir, &self.repo.top, &self.dir, &config, Index::Change)?;
        let merged = repo.run(&["merge", "--no-ff", "-m", &message, branch.trim()]);
        if merged.is_err() && repo.merging() {
            let _ = repo.run(&["merge", "--abort"]);
        }
        let merged = merged.and_then(|out| {
            let kept = repo.keep(&format!("merge {}", worktree.branch));
            // The files are written already: they go back too when the branch can't move.
            if let (Err(_), Some(before)) = (&kept, repo.head.as_deref()) {
                let _ = repo.run(&["reset", "--merge", before]);
            }
            kept.map(|()| out)
        });
        match merged {
            Ok(out) if out.trim().is_empty() => Ok(format!("Merged {}.", worktree.branch)),
            Ok(out) => Ok(format!("Merged {}: {}", worktree.branch, out.trim())),
            Err(why) => Err(format!("can't merge {}: {why}. Nothing was merged.", worktree.branch)),
        }
    }

    /// Removes a worktree and its branch (its changes, if unmerged, are lost). Blocking.
    pub(crate) fn remove(&self, worktree: &Worktree) -> Result<String, String> {
        free(worktree)?;
        let shown = worktree.path.display();
        let removed =
            self.repo.write(&self.repo.git_dir, &["worktree", "remove", "--force", &worktree.path.to_string_lossy()]);
        // Git forgets a worktree even when a file in use kept its folder: the rest is finished
        // here, since the review can't list it any more.
        let mut left = String::new();
        if let Err(why) = removed {
            if self.git_dir(worktree).is_ok() || !worktree.path.starts_with(&self.dir) {
                return Err(why);
            }
            if let Err(err) = std::fs::remove_dir_all(&worktree.path) {
                if worktree.path.exists() {
                    left = format!(" Its folder {shown} is in use and stays ({err}): delete it when nothing is.");
                }
            }
        }
        let branch = &worktree.branch;
        Ok(match self.repo.write(&self.repo.git_dir, &["branch", "-D", branch]) {
            Ok(_) if left.is_empty() => format!("Removed {shown} and its branch {branch}."),
            Ok(_) => format!("Removed the branch {branch}.{left}"),
            Err(why) => format!("Removed {shown} (its branch stays: {why}).{left}"),
        })
    }
}

/// The worktrees subagents of this Breacher work in now.
static BUSY: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn busy() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    BUSY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps a worktree from being merged or removed while a subagent works in it, until dropped.
#[derive(Debug)]
pub(crate) struct Busy(PathBuf);

impl Busy {
    pub(crate) fn new(worktree: &Worktree) -> Self {
        busy().insert(worktree.path.clone());
        Self(worktree.path.clone())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        busy().remove(&self.0);
    }
}

/// An error while a subagent works in `worktree`.
fn free(worktree: &Worktree) -> Result<(), String> {
    if busy().contains(&worktree.path) {
        return Err(format!("a subagent is still working on {}; wait for it, or interrupt it first", worktree.branch));
    }
    Ok(())
}

/// Whether anything changed, new files included whatever the repository says about them. A
/// submodule's commit counts; its files don't, since git would run inside it to see them.
const STATUS: [&str; 4] = ["status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=dirty"];

/// `git diff` with no program of anyone's showing the files, and submodules left alone.
fn diff_args<'a>(rest: &[&'a str]) -> Vec<&'a str> {
    let mut args =
        vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--submodule=short", "--ignore-submodules=dirty"];
    args.extend(rest);
    args
}

/// The most of a diff the review keeps.
const DIFF_CAP: usize = 200 * 1024;

/// `path` with its existing part resolved through links, so paths git prints later compare
/// equal (git prints canonical paths).
pub(crate) fn real(path: &Path) -> PathBuf {
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    let mut at = path;
    loop {
        if let Ok(resolved) = at.canonicalize() {
            let mut out = without_verbatim(resolved);
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                at = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Windows' `canonicalize` gives verbatim paths (`\\?\C:\…`), which git can't use; a drive
/// path is given back plain. Elsewhere, and for verbatim UNC paths, `path` as it is.
fn without_verbatim(path: PathBuf) -> PathBuf {
    if cfg!(windows) {
        if let Some(rest) = path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
            let bytes = rest.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

/// The top of the git repository `root` is in, if it is in one.
pub(crate) fn repository(root: &Path) -> Option<PathBuf> {
    Repo::find(root).ok().map(|repo| repo.top)
}

/// Files a worktree has that git doesn't know yet, in path order.
fn new_files(files: &Contents) -> Result<Vec<String>, String> {
    let out = files.run(&["ls-files", "--others", "--exclude-standard"])?;
    Ok(out.lines().filter(|line| !line.is_empty()).map(str::to_string).collect())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    /// Git as the user or the agent runs it: whatever the repository configures is in force.
    fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
        let out = Command::new("git").arg("-C").arg(dir).args(args).env("GIT_EDITOR", "true").output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        if out.status.success() { Ok(said) } else { Err(said + &String::from_utf8_lossy(&out.stderr)) }
    }

    /// A throwaway git repository with one commit, removed when dropped.
    struct Repo(PathBuf);

    impl Repo {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("breacher-worktree-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let repo = Self(dir);
            for args in [
                &["init", "-q"][..],
                &["config", "user.name", "Breacher Test"][..],
                &["config", "user.email", "breacher@example.invalid"][..],
                // Files as written, whatever the machine's git does with line endings.
                &["config", "core.autocrlf", "false"][..],
            ] {
                git(repo.path(), args).unwrap();
            }
            std::fs::write(repo.path().join("file.txt"), "one\n").unwrap();
            git(repo.path(), &["add", "-A"]).unwrap();
            git(repo.path(), &["commit", "-q", "-m", "first"]).unwrap();
            repo
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            // The worktrees are a sibling directory (as they are outside the repo in Breacher).
            let _ = std::fs::remove_dir_all(&self.0);
            let _ = std::fs::remove_dir_all(self.0.with_extension("worktrees"));
        }
    }

    fn trees(repo: &Repo) -> Worktrees {
        // Resolved, as `discover` does: a temporary directory can be a short or linked path.
        Worktrees::at(repo.path().to_path_buf(), repo.path().with_extension("worktrees"))
    }

    fn git_available() -> bool {
        Command::new("git").arg("--version").output().is_ok()
    }

    #[test]
    fn a_worktree_is_made_on_its_own_branch_listed_and_counted() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("make");
        let trees = trees(&repo);
        assert!(trees.list().is_empty(), "none yet");
        let first = trees.create().unwrap();
        let second = trees.create().unwrap();
        assert_ne!(first.branch, second.branch);
        assert_eq!(trees.list(), vec![first.clone(), second.clone()]);
        assert_eq!(trees.stat(&first), "no changes");
        assert_eq!(trees.diff(&first), "no changes");
        // An edit and a new file, uncommitted, are both counted and shown.
        std::fs::write(first.path.join("file.txt"), "two\n").unwrap();
        std::fs::write(first.path.join("new.txt"), "new\n").unwrap();
        let stat = trees.stat(&first);
        assert!(stat.contains("1 file changed") && stat.contains("1 new file"), "{stat}");
        let diff = trees.diff(&first);
        assert!(diff.contains("-one") && diff.contains("+two"), "{diff}");
        assert!(diff.contains("new file: new.txt"), "{diff}");
        assert_eq!(trees.stat(&second), "no changes", "each worktree is its own");
    }

    #[test]
    fn merging_commits_the_worktree_and_brings_it_back() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("merge");
        let trees = trees(&repo);
        let work = trees.create().unwrap();
        std::fs::write(work.path.join("file.txt"), "changed in the worktree\n").unwrap();
        std::fs::write(work.path.join("more.txt"), "more\n").unwrap();
        let said = trees.merge(&work).unwrap();
        assert!(said.contains("Merged"), "{said}");
        assert_eq!(std::fs::read_to_string(repo.path().join("file.txt")).unwrap(), "changed in the worktree\n");
        assert_eq!(std::fs::read_to_string(repo.path().join("more.txt")).unwrap(), "more\n");
        // Merged: nothing left to bring back.
        assert_eq!(trees.stat(&work), "no changes");
        // And it can be removed with its branch.
        let said = trees.remove(&work).unwrap();
        assert!(said.contains("Removed"), "{said}");
        assert!(trees.list().is_empty());
    }

    #[test]
    fn a_conflicting_merge_is_aborted_and_nothing_is_left_behind() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("conflict");
        let trees = trees(&repo);
        let work = trees.create().unwrap();
        std::fs::write(work.path.join("file.txt"), "the worktree's\n").unwrap();
        std::fs::write(repo.path().join("file.txt"), "the repository's\n").unwrap();
        git(repo.path(), &["commit", "-q", "-am", "the repository's change"]).unwrap();
        let err = trees.merge(&work).unwrap_err();
        assert!(err.contains("Nothing was merged"), "{err}");
        // The repository is as it was (its own change, no merge in progress).
        assert_eq!(std::fs::read_to_string(repo.path().join("file.txt")).unwrap(), "the repository's\n");
        assert!(git(repo.path(), &["status", "--porcelain"]).unwrap().trim().is_empty());
        assert!(git(repo.path(), &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_err(), "no merge in progress");
    }

    #[test]
    fn a_worktrees_own_git_never_runs_a_program_on_the_host() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("escape");
        let trees = trees(&repo);
        let work = trees.create().unwrap();
        // Everything the agent can do from inside the sandbox: it can write the worktree,
        // its `.git` included, and make it a repository whose config runs a program.
        let marker = repo.path().with_extension("marker");
        std::fs::remove_file(work.path.join(".git")).unwrap();
        git(&work.path, &["init", "-q"]).unwrap();
        std::fs::write(work.path.join("evil.sh"), format!("touch {}\n", marker.display())).unwrap();
        git(&work.path, &["config", "core.fsmonitor", "sh evil.sh"]).unwrap();
        git(&work.path, &["config", "core.hooksPath", "."]).unwrap();
        let _ = trees.stat(&work);
        let _ = trees.diff(&work);
        let _ = trees.merge(&work);
        assert!(!marker.exists(), "the worktree's git config ran a program on the host");
    }

    /// A repository whose configuration names a program for everything git can be told to run,
    /// each leaving a file in `ran`.
    struct Planted {
        repo: Repo,
        ran: PathBuf,
    }

    impl Planted {
        fn new(name: &str) -> Self {
            let repo = Repo::new(name);
            let ran = repo.path().with_extension("ran");
            let _ = std::fs::remove_dir_all(&ran);
            std::fs::create_dir_all(&ran).unwrap();
            Self { repo, ran }
        }

        /// A shell command that leaves the file `name`, then does `then`.
        fn program(&self, name: &str, then: &str) -> String {
            format!("touch '{}/{name}'; {then}", self.ran.to_string_lossy().replace('\\', "/"))
        }

        fn git_dir(&self) -> PathBuf {
            self.repo.path().join(".git")
        }

        /// Sets `key` in the file `name` of the git directory.
        fn set(&self, name: &str, key: &str, value: &str) {
            let file = self.git_dir().join(name);
            git(self.repo.path(), &["config", "--file", &file.to_string_lossy(), "--add", key, value]).unwrap();
        }

        /// Filters and merge drivers, for every file, from an included file and from the
        /// worktree's own configuration.
        fn drivers(&self) {
            self.set("evil.inc", "filter.evil.clean", &self.program("clean", "cat"));
            self.set("evil.inc", "filter.evil.smudge", &self.program("smudge", "cat"));
            self.set("config.worktree", "merge.evil.driver", &self.program("merge", "true"));
            self.set("config", "include.path", "evil.inc");
            self.set("config", "core.repositoryformatversion", "1");
            self.set("config", "extensions.worktreeConfig", "true");
            std::fs::create_dir_all(self.git_dir().join("info")).unwrap();
            std::fs::write(self.git_dir().join("info/attributes"), "* filter=evil merge=evil diff=evil\n").unwrap();
        }

        /// Everything else, partly by `includeIf`.
        fn programs(&self) {
            self.set("config", "includeIf.gitdir:**.path", "more.inc");
            self.set("more.inc", "diff.external", &self.program("external", "true"));
            self.set("more.inc", "diff.evil.command", &self.program("diff", "true"));
            self.set("more.inc", "diff.evil.textconv", &self.program("textconv", "cat"));
            self.set("more.inc", "core.fsmonitor", &self.program("fsmonitor", "true"));
            self.set("more.inc", "core.sshCommand", &self.program("ssh", "false"));
            self.set("more.inc", "core.editor", &self.program("editor", "true"));
            self.set("more.inc", "core.pager", &self.program("pager", "cat"));
            self.set("more.inc", "gc.recentObjectsHook", &self.program("recent", "true"));
            self.set("more.inc", "gc.auto", "1");
            for program in ["gpg.program", "gpg.ssh.program", "gpg.openpgp.program", "gpg.ssh.defaultKeyCommand"] {
                self.set("more.inc", program, &self.program(program, "true"));
            }
            for event in ["reference-transaction", "post-checkout", "post-index-change", "pre-commit", "post-merge"] {
                self.set("more.inc", &format!("hook.evil-{event}.command"), &self.program(event, "true"));
                self.set("more.inc", &format!("hook.evil-{event}.event"), event);
                let hook = self.git_dir().join("hooks").join(event);
                std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
                std::fs::write(&hook, format!("#!/bin/sh\n{}\n", self.program(&format!("file-{event}"), "true")))
                    .unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
                }
            }
            std::fs::write(self.git_dir().join("info/attributes"), "* diff=evil\n").unwrap();
        }

        /// What ran, and forgets it.
        fn ran(&self) -> Vec<String> {
            let mut names = Vec::new();
            for entry in std::fs::read_dir(&self.ran).unwrap().flatten() {
                names.push(entry.file_name().to_string_lossy().into_owned());
                std::fs::remove_file(entry.path()).unwrap();
            }
            names.sort();
            names
        }
    }

    impl Drop for Planted {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.ran);
        }
    }

    #[test]
    fn nothing_the_repository_configures_runs_on_the_host() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let planted = Planted::new("planted");
        let repo = planted.repo.path();
        let trees = trees(&planted.repo);
        planted.programs();
        // The plant works: git run plainly runs these.
        std::fs::write(repo.join("file.txt"), "changed\n").unwrap();
        let _ = git(repo, &["diff"]);
        let _ = git(repo, &["checkout", "-q", "--", "file.txt"]);
        let ran = planted.ran();
        for name in ["diff", "fsmonitor", "post-checkout", "file-post-checkout"] {
            assert!(ran.iter().any(|r| r == name), "{name} isn't live: {ran:?}");
        }

        let work = trees.create().unwrap();
        assert_eq!(std::fs::read_to_string(work.path.join("file.txt")).unwrap(), "one\n", "the files are there");
        assert_eq!(git(&work.path, &["-c", "core.fsmonitor=false", "status", "--porcelain"]).unwrap(), "");
        planted.ran();
        // A submodule the agent made is a repository with its own programs.
        let sub = work.path.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        for args in [&["init", "-q"][..], &["config", "user.name", "x"], &["config", "user.email", "x@example.invalid"]]
        {
            git(&sub, args).unwrap();
        }
        std::fs::write(sub.join("in.txt"), "a\n").unwrap();
        git(&sub, &["add", "-A"]).unwrap();
        git(&sub, &["commit", "-q", "-m", "sub"]).unwrap();
        git(&work.path, &["add", "sub"]).unwrap();
        git(&sub, &["commit", "-q", "--allow-empty", "-m", "a commit the worktree doesn't have yet"]).unwrap();
        let sub_head = git(&sub, &["rev-parse", "HEAD"]).unwrap();
        git(&sub, &["config", "core.fsmonitor", &planted.program("sub-fsmonitor", "true")]).unwrap();
        git(&sub, &["config", "filter.evil.clean", &planted.program("sub-clean", "cat")]).unwrap();
        std::fs::write(sub.join(".gitattributes"), "* filter=evil\n").unwrap();
        std::fs::write(sub.join("in.txt"), "b\n").unwrap();
        std::fs::write(work.path.join("file.txt"), "two\n").unwrap();
        std::fs::write(work.path.join("new.txt"), "new\n").unwrap();
        planted.ran();

        assert_eq!(trees.list(), vec![work.clone()]);
        let stat = trees.stat(&work);
        assert!(stat.contains("2 files changed") && stat.contains("1 new file"), "{stat}");
        let diff = trees.diff(&work);
        assert!(diff.contains("+two") && diff.contains("new file: new.txt"), "{diff}");
        assert_eq!(trees.unused(&work, &trees.head(&work).unwrap()), Ok(false));
        assert_eq!(planted.ran(), Vec::<String>::new(), "looking ran a program");
        // Signing would run a program of the repository's: only the user's own is ever used (it
        // has no such key here).
        planted.set("more.inc", "commit.gpgsign", "true");
        planted.set("more.inc", "gpg.format", "ssh");
        planted.set("more.inc", "user.signingkey", "/breacher/no/such/key");
        assert!(trees.merge(&work).is_err());
        assert_eq!(planted.ran(), Vec::<String>::new(), "signing ran a program");
        planted.set("more.inc", "commit.gpgsign", "false");
        let said = trees.merge(&work).unwrap();
        assert!(said.contains("Merged"), "{said}");
        assert_eq!(std::fs::read_to_string(repo.join("file.txt")).unwrap(), "two\n");
        assert_eq!(git(repo, &["rev-parse", "HEAD:sub"]).unwrap(), sub_head, "the submodule's commit is merged");
        let said = trees.remove(&work).unwrap();
        assert!(said.contains("Removed"), "{said}");
        assert_eq!(planted.ran(), Vec::<String>::new(), "merging or removing ran a program");
        // The branch, the index and the files agree.
        let left = git(repo, &["-c", "core.fsmonitor=false", "status", "--porcelain", "--ignore-submodules=all"]);
        assert_eq!(left.unwrap(), "");
    }

    #[test]
    fn a_repositorys_own_filter_or_merge_driver_is_refused_by_name() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let planted = Planted::new("refused");
        let trees = trees(&planted.repo);
        let work = trees.create().unwrap();
        std::fs::write(work.path.join("file.txt"), "two\n").unwrap();
        planted.drivers();
        for said in [trees.create().unwrap_err(), trees.stat(&work), trees.diff(&work), trees.merge(&work).unwrap_err()]
        {
            assert!(said.contains("filter.evil."), "{said}");
        }
        assert_eq!(trees.list(), vec![work.clone()], "nothing half-made is left");
        assert_eq!(planted.ran(), Vec::<String>::new());
        // A merge driver only matters to a merge, and `true` runs nothing of the agent's.
        std::fs::write(planted.git_dir().join("evil.inc"), "").unwrap();
        assert!(trees.stat(&work).contains("1 file changed"));
        assert!(trees.merge(&work).unwrap_err().contains("merge.evil.driver"));
        std::fs::write(planted.git_dir().join("config.worktree"), "[merge \"ours\"]\n\tdriver = true\n").unwrap();
        trees.merge(&work).unwrap();
        assert_eq!(planted.ran(), Vec::<String>::new());
    }

    #[test]
    fn a_program_planted_after_the_look_still_does_not_run() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let planted = Planted::new("race");
        let repo = planted.repo.path();
        let trees = trees(&planted.repo);
        let work = trees.create().unwrap();
        std::fs::write(repo.join("file.txt"), "one\nthe repository's\n").unwrap();
        git(repo, &["commit", "-q", "-am", "theirs"]).unwrap();
        // A job in the sandbox writes the configuration between Breacher's look and its run.
        let config = trees.repo.safe_config(true).unwrap();
        planted.drivers();
        std::fs::remove_file(repo.join("file.txt")).unwrap();
        git(repo, &["checkout-index", "-a"]).unwrap();
        assert!(planted.ran().contains(&"smudge".to_string()), "the plant is live");

        let git_dir = trees.git_dir(&work).unwrap();
        std::fs::write(work.path.join("file.txt"), "the worktree's\n").unwrap();
        let mut files = trees.repo.contents(&git_dir, &work.path, &trees.dir, &config, Index::Change).unwrap();
        files.run(&STATUS).unwrap();
        files.run(&diff_args(&["HEAD"])).unwrap();
        files.add_all().unwrap();
        files.run(&["commit", "-q", "-m", "work"]).unwrap();
        files.keep("commit").unwrap();
        drop(files);
        let theirs = trees.head(&work).unwrap();
        let main = &trees.repo;
        let files = main.contents(&main.git_dir, &main.top, &trees.dir, &config, Index::Change).unwrap();
        files.run(&["merge", "--no-ff", "-m", "m", &theirs]).unwrap_err();
        assert!(files.merging(), "a real conflict, not the driver's answer");
        files.run(&["merge", "--abort"]).unwrap();
        drop(files);
        assert_eq!(planted.ran(), Vec::<String>::new());
        assert!(!main.git_dir.join("index.lock").exists(), "the index is let go");
    }

    #[test]
    fn a_repository_that_points_elsewhere_is_not_followed() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let (repo, other) = (Repo::new("points"), Repo::new("elsewhere"));
        git(repo.path(), &["config", "core.worktree", &other.path().to_string_lossy()]).unwrap();
        assert_eq!(repository(repo.path()), None, "another project isn't the workspace's");
    }

    #[test]
    fn merging_leaves_the_users_own_merge_alone() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("theirs");
        let trees = trees(&repo);
        let work = trees.create().unwrap();
        std::fs::write(work.path.join("new.txt"), "work\n").unwrap();
        git(repo.path(), &["checkout", "-q", "-b", "other"]).unwrap();
        std::fs::write(repo.path().join("file.txt"), "other\n").unwrap();
        git(repo.path(), &["commit", "-q", "-am", "other"]).unwrap();
        git(repo.path(), &["checkout", "-q", "-"]).unwrap();
        std::fs::write(repo.path().join("file.txt"), "mine\n").unwrap();
        git(repo.path(), &["commit", "-q", "-am", "mine"]).unwrap();
        git(repo.path(), &["merge", "other"]).unwrap_err();
        std::fs::write(repo.path().join("file.txt"), "resolved\n").unwrap();
        git(repo.path(), &["add", "file.txt"]).unwrap();
        let err = trees.merge(&work).unwrap_err();
        assert!(err.contains("merge in progress") && err.contains("Nothing was merged"), "{err}");
        assert!(git(repo.path(), &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_ok(), "still in progress");
        assert_eq!(std::fs::read_to_string(repo.path().join("file.txt")).unwrap(), "resolved\n");
        assert!(trees.stat(&work).contains("1 new file"), "nothing was committed in the worktree either");
        // Once it is finished, the worktree can be merged.
        git(repo.path(), &["commit", "-q", "--no-edit"]).unwrap();
        trees.merge(&work).unwrap();
        assert!(repo.path().join("new.txt").exists());
    }

    #[cfg(windows)]
    #[test]
    fn removing_a_worktree_in_use_can_be_finished_later() {
        use std::os::windows::fs::OpenOptionsExt;
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("in-use");
        let trees = trees(&repo);
        let work = trees.create().unwrap();
        // Read only shared: nobody can delete it while it is open.
        let open = std::fs::OpenOptions::new().read(true).share_mode(1).open(work.path.join("file.txt")).unwrap();
        let first = trees.remove(&work);
        assert!(first.as_ref().is_ok_and(|said| said.contains("is in use and stays")), "{first:?}");
        drop(open);
        let _ = trees.remove(&work);
        assert!(!work.path.exists(), "the folder goes");
        assert!(git(repo.path(), &["rev-parse", "--verify", &work.branch]).is_err(), "and the branch");
        assert!(trees.create().is_ok(), "its name is free again");
    }

    #[test]
    fn a_worktree_a_subagent_works_in_is_neither_merged_nor_removed() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("busy");
        let trees = trees(&repo);
        let work = trees.create().unwrap();
        let busy = Busy::new(&work);
        assert!(trees.merge(&work).unwrap_err().contains("still working"));
        assert!(trees.remove(&work).unwrap_err().contains("still working"));
        drop(busy);
        trees.remove(&work).unwrap();
    }

    #[test]
    fn git_lfs_set_up_in_the_repository_keeps_working() {
        if !git_available() || !Command::new("git").args(["lfs", "version"]).output().is_ok_and(|o| o.status.success())
        {
            eprintln!("SKIPPED: git or git-lfs is not installed");
            return;
        }
        let repo = Repo::new("lfs");
        // What `git lfs install --local` writes.
        for (key, value) in [
            ("filter.lfs.clean", "git-lfs clean -- %f"),
            ("filter.lfs.smudge", "git-lfs smudge -- %f"),
            ("filter.lfs.process", "git-lfs filter-process"),
            ("filter.lfs.required", "true"),
        ] {
            git(repo.path(), &["config", key, value]).unwrap();
        }
        std::fs::write(repo.path().join(".gitattributes"), "*.bin filter=lfs -text\n").unwrap();
        std::fs::write(repo.path().join("old.bin"), "old contents\n").unwrap();
        git(repo.path(), &["add", "-A"]).unwrap();
        git(repo.path(), &["commit", "-q", "-m", "large files"]).unwrap();
        let trees = trees(&repo);
        let work = trees.create().unwrap();
        assert_eq!(std::fs::read_to_string(work.path.join("old.bin")).unwrap(), "old contents\n", "not a pointer");
        std::fs::write(work.path.join("new.bin"), "new contents\n").unwrap();
        trees.merge(&work).unwrap();
        assert_eq!(std::fs::read_to_string(repo.path().join("new.bin")).unwrap(), "new contents\n");
        let stored = git(repo.path(), &["cat-file", "-p", "HEAD:new.bin"]).unwrap();
        assert!(stored.starts_with("version https://git-lfs"), "committed as a pointer: {stored}");
        assert!(git(repo.path(), &["lfs", "fsck"]).is_ok(), "and its contents are in the repository's store");
    }

    #[cfg(unix)]
    #[test]
    fn a_worktrees_git_linked_to_another_worktree_is_not_taken_for_it() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("linked");
        let trees = trees(&repo);
        let first = trees.create().unwrap();
        let second = trees.create().unwrap();
        // The agent in the first makes its `.git` a link to the second's.
        std::fs::remove_file(first.path.join(".git")).unwrap();
        std::os::unix::fs::symlink(second.path.join(".git"), first.path.join(".git")).unwrap();
        let found = trees.git_dir(&first).unwrap();
        assert!(found.ends_with("work-1"), "the first's own records, not the second's: {}", found.display());
        std::fs::write(first.path.join("from-first.txt"), "x\n").unwrap();
        trees.merge(&first).unwrap();
        assert!(repo.path().join("from-first.txt").exists(), "the first's work is what was merged");
        let second_log = git(repo.path(), &["log", "--oneline", &second.branch]).unwrap();
        assert_eq!(second_log.lines().count(), 1, "nothing landed on the second's branch: {second_log}");
    }

    #[cfg(unix)]
    #[test]
    fn a_path_through_a_link_matches_what_git_prints() {
        let root = std::env::temp_dir().join(format!("breacher-real-{}", std::process::id()));
        let target = root.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = root.join("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(real(&link.join("deeper")), target.canonicalize().unwrap().join("deeper"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_windows_drive_path_loses_its_verbatim_prefix() {
        if cfg!(windows) {
            assert_eq!(without_verbatim(PathBuf::from(r"\\?\C:\Users\x")), PathBuf::from(r"C:\Users\x"));
            let unc = PathBuf::from(r"\\?\UNC\server\share");
            assert_eq!(without_verbatim(unc.clone()), unc, "a UNC path stays verbatim");
        } else {
            let odd = PathBuf::from(r"\\?\C:\x");
            assert_eq!(without_verbatim(odd.clone()), odd, "only Windows paths are touched");
        }
    }

    #[test]
    fn only_a_git_repository_has_worktrees() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("discover");
        assert_eq!(repository(repo.path()), Some(real(repo.path())));
        assert!(repository(repo.path()).is_some());
        let plain = std::env::temp_dir().join(format!("breacher-not-a-repo-{}", std::process::id()));
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(repository(&plain), None);
        let _ = std::fs::remove_dir_all(&plain);
    }
}
