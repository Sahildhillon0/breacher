//! Worker places (D-201): where a subagent that may edit works. Each worker gets a git
//! worktree of the lead's repository on its own `breacher/worker-N` branch, under the data
//! directory, and a place rooted there like the lead's - sandboxed when the lead is, on the
//! host when it isn't - the same machinery a worktree tab uses ([`crate::worktree`],
//! [`crate::workplace`]). The lead reviews and merges the branch like any worktree (`ctrl-r`,
//! [`crate::worktree_view`]).

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use breacher_contracts::{ProjectPolicy, WorkerError, WorkerLease, WorkerPlace, WorkerWork, Workers, WorkspaceInfo};

use crate::place::Place;
use crate::workplace::Workplace;
use crate::worktree::{Busy, Worktree, Worktrees};

/// How long a worker's sandbox gets to answer before the worker fails to start.
const SANDBOX_START: Duration = Duration::from_secs(30);

/// How long an unused worktree is tried to be removed: a process that just ended can still hold
/// its folder for a moment (Windows).
const REMOVE_TRIES: u32 = 20;
const REMOVE_WAIT: Duration = Duration::from_millis(100);

/// The harness's [`Workers`]: worktrees and sandboxes of the lead's workspace (D-201).
#[derive(Debug)]
pub(crate) struct WorkerPlaces {
    /// The lead's workspace: each worker's worktree branches from it and keeps its name.
    base: WorkspaceInfo,
    /// Its repository's worktrees under the data directory; none when it isn't a git
    /// repository or there is no data directory.
    trees: Option<Worktrees>,
    /// The worktree the lead itself works in, which its workers then branch from.
    lead: Option<Worktree>,
    /// The lead's policy as it is now: its protected paths are kept in a worker's sandbox too.
    policy: Arc<Mutex<ProjectPolicy>>,
    /// Held while a worker picks and takes its branch name, so two workers started together
    /// never race for the same `breacher/worker-N`.
    making: Arc<Mutex<()>>,
    /// Whether the lead is isolated: a worker is then sandboxed too, and one working beside the
    /// user's files without isolation gives its workers no sandbox either.
    sandboxed: bool,
    /// The in-memory sandbox, for tests that need no real isolation.
    #[cfg(test)]
    fake: bool,
}

impl WorkerPlaces {
    /// The workers of a session working on `base` in `lead`, isolated as it is.
    pub(crate) fn discover(base: &WorkspaceInfo, lead: &Workplace) -> Self {
        // A tab in a worktree: its `.git` is the agent's to replace, so the repository it was
        // made from is used, where the review finds the workers' branches too.
        let (trees, own) = match lead.worktree.clone() {
            Some((trees, own)) => (Some(trees), Some(own)),
            None => (Worktrees::discover(&base.root), None),
        };
        Self {
            base: base.clone(),
            trees,
            lead: own,
            policy: lead.shared_policy(),
            making: Arc::default(),
            sandboxed: lead.place.sandboxed(),
            #[cfg(test)]
            fake: false,
        }
    }

    /// Whether a worker can have a worktree of its own here: outside a git repository none can.
    pub(crate) fn possible(&self) -> bool {
        self.trees.is_some()
    }

    /// The same with chosen worktrees and the in-memory sandbox, for tests.
    #[cfg(test)]
    fn for_tests(base: &WorkspaceInfo, trees: Option<Worktrees>) -> Self {
        Self {
            base: base.clone(),
            trees,
            lead: None,
            policy: Arc::default(),
            making: Arc::default(),
            sandboxed: true,
            fake: true,
        }
    }

    /// The place one worker works in: the lead's kind of place, rooted at the worker's worktree.
    fn place(&self) -> Place {
        if self.sandboxed { Place::SandboxHere } else { Place::Here }
    }
}

#[async_trait]
impl Workers for WorkerPlaces {
    async fn worker(&self) -> Result<WorkerPlace, WorkerError> {
        let Some(trees) = self.trees.clone() else {
            return Err(WorkerError(format!(
                "{} isn't a git repository (or there is no data directory), so a worker can't have a worktree of its own",
                self.base.root.display()
            )));
        };
        let base = self.base.clone();
        let making = Arc::clone(&self.making);
        let lead = self.lead.clone();
        // The lead's kind of place: sandboxed when it is, beside the files when it isn't.
        let self_place = self.place();
        #[cfg(test)]
        let fake = self.fake;
        let mut place = tokio::task::spawn_blocking(move || {
            // The branch name is picked by looking, then taken: one worker at a time.
            let one = making.lock().unwrap_or_else(PoisonError::into_inner);
            let worktree = trees.create_named("worker", lead.as_ref()).map_err(WorkerError)?;
            drop(one);
            let workspace = WorkspaceInfo { name: base.name, root: worktree.path.clone() };
            // From here on the worktree goes when nothing was done in it, whatever happens: a
            // worktree is no use without its sandbox.
            let lease = Lease::new(trees, worktree, making).map_err(WorkerError)?;
            #[cfg(test)]
            if fake {
                return Ok::<_, WorkerError>(WorkerPlace {
                    sandbox: Arc::new(breacher_sandbox::fake::FakeSandbox::default()),
                    workspace,
                    lease: Some(Box::new(lease)),
                });
            }
            match Workplace::for_worker(self_place, &workspace) {
                Ok(place) => Ok(WorkerPlace { sandbox: place.sandbox, workspace, lease: Some(Box::new(lease)) }),
                Err(why) => {
                    lease.0.give_back();
                    Err(WorkerError(why))
                }
            }
        })
        .await
        .map_err(|err| WorkerError(format!("making a worker place failed: {err}")))??;
        if let Err(err) = self.start(&place).await {
            // No sandbox, no worker: the worktree and its branch go too, never left behind.
            let lease = place.lease.take();
            drop(place);
            if let Some(lease) = lease {
                lease.release().await;
            }
            return Err(err);
        }
        Ok(place)
    }
}

impl WorkerPlaces {
    /// Starts a worker's sandbox, with the lead's protected paths from its first command on.
    async fn start(&self, place: &WorkerPlace) -> Result<(), WorkerError> {
        let protect: Vec<String> = {
            let policy = self.policy.lock().unwrap_or_else(PoisonError::into_inner);
            policy.protect.iter().map(|rule| rule.pattern.clone()).collect()
        };
        if !protect.is_empty() {
            place.sandbox.protect(protect).await.map_err(|err| {
                WorkerError(format!("the worker's sandbox can't keep the policy's protected paths: {err}"))
            })?;
        }
        match tokio::time::timeout(SANDBOX_START, place.sandbox.health()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(WorkerError(format!("the worker's sandbox did not start: {err}"))),
            Err(_) => Err(WorkerError("the worker's sandbox did not answer in time".into())),
        }
    }
}

/// A worker's worktree, given back when the worker is over: removed when nothing was done in
/// it, else kept for the review.
struct Lease(Arc<Leased>);

struct Leased {
    trees: Worktrees,
    worktree: Worktree,
    /// The commit it was made on.
    start: String,
    making: Arc<Mutex<()>>,
    /// Keeps the review from merging or removing it meanwhile; none once it is given back.
    busy: Mutex<Option<Busy>>,
}

impl Lease {
    /// Blocking.
    fn new(trees: Worktrees, worktree: Worktree, making: Arc<Mutex<()>>) -> Result<Self, String> {
        let start = trees.head(&worktree).inspect_err(|_| {
            let _ = trees.remove(&worktree);
        })?;
        let busy = Mutex::new(Some(Busy::new(&worktree)));
        Ok(Self(Arc::new(Leased { trees, worktree, start, making, busy })))
    }
}

impl Leased {
    /// Removes the worktree if nothing was done in it, or says what was; none the second time.
    /// Blocking.
    fn give_back(&self) -> Option<WorkerWork> {
        self.busy.lock().unwrap_or_else(PoisonError::into_inner).take()?;
        let _one = self.making.lock().unwrap_or_else(PoisonError::into_inner);
        let branch = self.worktree.branch.clone();
        match self.trees.unused(&self.worktree, &self.start) {
            Ok(true) => {}
            Ok(false) => return Some(WorkerWork { branch, changes: self.trees.stat(&self.worktree) }),
            Err(why) => return Some(WorkerWork { branch, changes: format!("its changes can't be told ({why})") }),
        }
        for left in (0..REMOVE_TRIES).rev() {
            match self.trees.remove(&self.worktree) {
                Ok(_) if !self.worktree.path.exists() => break,
                said if left == 0 => tracing::warn!("an unused worktree stays: {said:?}"),
                _ => std::thread::sleep(REMOVE_WAIT),
            }
        }
        None
    }
}

#[async_trait]
impl WorkerLease for Lease {
    async fn release(self: Box<Self>) -> Option<WorkerWork> {
        let leased = self.0.clone();
        tokio::task::spawn_blocking(move || leased.give_back()).await.ok().flatten()
    }
}

impl Drop for Lease {
    /// An interrupted worker: the same, on a thread of its own, since git takes a while.
    fn drop(&mut self) {
        if self.0.busy.lock().unwrap_or_else(PoisonError::into_inner).is_some() {
            let leased = self.0.clone();
            std::thread::spawn(move || leased.give_back());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::*;

    /// A throwaway git repository with one commit, removed when dropped.
    struct Repo(PathBuf);

    impl Repo {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("breacher-worker-{name}-{}", std::process::id()));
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
                run_git(repo.path(), args);
            }
            std::fs::write(repo.path().join("file.txt"), "one\n").unwrap();
            run_git(repo.path(), &["add", "-A"]);
            run_git(repo.path(), &["commit", "-q", "-m", "first"]);
            repo
        }

        fn path(&self) -> &Path {
            &self.0
        }

        /// Where this test repository's worktrees go (a sibling, as in Breacher).
        fn worktrees_dir(&self) -> PathBuf {
            self.0.with_extension("worktrees")
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
            let _ = std::fs::remove_dir_all(self.worktrees_dir());
        }
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git").arg("-C").arg(dir).args(args).status().unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// Ends a worker as the controller does: its sandbox first, then the lease.
    async fn release(mut place: WorkerPlace) -> Option<WorkerWork> {
        let lease = place.lease.take().expect("a lease");
        drop(place);
        lease.release().await
    }

    fn git_available() -> bool {
        Command::new("git").arg("--version").output().is_ok()
    }

    #[tokio::test]
    async fn two_workers_get_two_worktrees_on_their_own_branches() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("two");
        let base = crate::wiring::workspace(repo.path());
        let trees = Worktrees::at(repo.path().to_path_buf(), repo.worktrees_dir());
        let workers = WorkerPlaces::for_tests(&base, Some(trees.clone()));

        let first = workers.worker().await.expect("the first worker");
        let second = workers.worker().await.expect("the second worker");

        let made = trees.list();
        let branches: Vec<&str> = made.iter().map(|worktree| worktree.branch.as_str()).collect();
        assert_eq!(branches, ["breacher/worker-1", "breacher/worker-2"]);
        assert_eq!(first.workspace.root, made[0].path);
        assert_eq!(second.workspace.root, made[1].path);
        assert_ne!(first.workspace.root, second.workspace.root);
        // The worker's root is the worktree under the worktrees directory, both as git and the
        // harness print them (canonical: a runner's temp folder is a link on macOS, a short
        // name on Windows).
        let under = crate::worktree::real(&repo.worktrees_dir());
        assert!(
            first.workspace.root.starts_with(&under),
            "{} is not under {}",
            first.workspace.root.display(),
            under.display()
        );
        assert_eq!(first.workspace.name, base.name, "the worker keeps the project's name");
        // The place is a sandbox: in this test the harness's in-memory one.
        assert_eq!(first.sandbox.capabilities().backend, "fake");
        assert_eq!(second.sandbox.capabilities().backend, "fake");
        release(first).await;
        release(second).await;
    }

    #[tokio::test]
    async fn a_worker_that_did_nothing_leaves_nothing_and_one_that_worked_leaves_its_branch() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("lease");
        let base = crate::wiring::workspace(repo.path());
        let trees = Worktrees::at(repo.path().to_path_buf(), repo.worktrees_dir());
        let workers = WorkerPlaces::for_tests(&base, Some(trees.clone()));

        let idle = workers.worker().await.unwrap();
        let root = idle.workspace.root.clone();
        assert_eq!(release(idle).await, None);
        assert!(trees.list().is_empty() && !root.exists(), "nothing is left of it");

        // A new file, a changed one and a commit are each work.
        for (n, work) in ["new", "changed", "committed"].into_iter().enumerate() {
            let place = workers.worker().await.unwrap();
            let root = place.workspace.root.clone();
            std::fs::write(root.join(if work == "new" { "new.txt" } else { "file.txt" }), "two\n").unwrap();
            if work == "committed" {
                run_git(&root, &["commit", "-q", "-am", "work"]);
            }
            let left = release(place).await.expect("its work is told");
            assert_eq!(left.branch, format!("breacher/worker-{}", n + 1));
            assert!(left.changes.contains("1 "), "{work}: {}", left.changes);
            assert!(root.exists() && trees.list().len() == n + 1, "{work} is kept");
        }

        // One that can't be checked is kept too.
        let place = workers.worker().await.unwrap();
        let root = place.workspace.root.clone();
        std::fs::write(repo.path().join(".git/worktrees/worker-4/index"), "broken").unwrap();
        let left = release(place).await.expect("said");
        assert!(left.changes.contains("can't be told") && root.exists(), "{}", left.changes);
    }

    #[tokio::test]
    async fn an_interrupted_worker_gives_its_worktree_back_by_itself() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("dropped");
        let base = crate::wiring::workspace(repo.path());
        let trees = Worktrees::at(repo.path().to_path_buf(), repo.worktrees_dir());
        let workers = WorkerPlaces::for_tests(&base, Some(trees.clone()));
        drop(workers.worker().await.unwrap());
        for _ in 0..200 {
            let branch = repo.path().join(".git/refs/heads/breacher/worker-1");
            if trees.list().is_empty() && !branch.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the worktree stays");
    }

    #[tokio::test]
    async fn a_worktree_tabs_workers_branch_from_it_in_the_launch_repository() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let (repo, foreign) = (Repo::new("launch"), Repo::new("foreign"));
        let trees = Worktrees::at(repo.path().to_path_buf(), repo.worktrees_dir());
        let own = trees.create().unwrap();
        std::fs::write(own.path.join("lead.txt"), "the lead's\n").unwrap();
        run_git(&own.path, &["add", "-A"]);
        run_git(&own.path, &["commit", "-q", "-m", "the lead's work"]);
        // The agent puts another repository in its worktree's place.
        std::fs::write(own.path.join(".git"), format!("gitdir: {}\n", foreign.path().join(".git").display())).unwrap();
        let mut lead = Workplace::fake();
        lead.worktree = Some((trees.clone(), own.clone()));
        let mut workers = WorkerPlaces::discover(&crate::wiring::workspace(&own.path), &lead);
        workers.fake = true;

        let worker = workers.worker().await.unwrap();
        assert!(worker.workspace.root.join("lead.txt").exists(), "it starts from the lead's branch");
        let branches: Vec<String> = trees.list().into_iter().map(|worktree| worktree.branch).collect();
        assert_eq!(branches, [own.branch, "breacher/worker-1".into()], "the review finds it");
        release(worker).await;
    }

    #[tokio::test]
    async fn a_workers_place_has_no_checkpoints_and_keeps_the_leads_protected_paths() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        use breacher_contracts::{ActionId, Outcome, SandboxAction};
        let repo = Repo::new("real");
        let trees = Worktrees::at(repo.path().to_path_buf(), repo.worktrees_dir());
        let mut lead = Workplace::fake();
        lead.place = Place::Here;
        lead.worktree = None;
        let mut workers = WorkerPlaces::discover(&crate::wiring::workspace(repo.path()), &lead);
        workers.trees = Some(trees);
        // Accepted after the session started.
        lead.set_policy(ProjectPolicy {
            protect: vec![breacher_contracts::Rule {
                pattern: "file.txt".into(),
                source: breacher_contracts::RuleSource {
                    file: "AGENTS.md".into(),
                    line: 1,
                    origin: breacher_contracts::RuleOrigin::Project,
                },
            }],
            ..ProjectPolicy::default()
        });
        let worker = workers.worker().await.unwrap();
        assert!(!worker.sandbox.capabilities().checkpoints, "nobody could use them");
        let write = SandboxAction::WriteFile { path: "file.txt".into(), content: "changed".into() };
        let said = worker.sandbox.execute(ActionId::new("t"), write).await;
        assert!(!said.is_ok_and(|said| matches!(said.outcome, Outcome::Written { .. })), "the path is protected");
        assert_eq!(std::fs::read_to_string(worker.workspace.root.join("file.txt")).unwrap(), "one\n");
        assert_eq!(release(worker).await, None);
    }

    #[tokio::test]
    async fn a_workspace_that_is_not_a_repository_is_an_error_not_a_panic() {
        let dir = std::env::temp_dir().join(format!("breacher-worker-plain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut lead = Workplace::fake();
        let workers = WorkerPlaces::discover(&crate::wiring::workspace(&dir), &lead);
        assert_eq!(workers.place(), Place::SandboxHere, "an isolated lead gives isolated workers");
        lead.place = Place::Here;
        assert_eq!(
            WorkerPlaces::discover(&crate::wiring::workspace(&dir), &lead).place(),
            Place::Here,
            "and a lead beside the files gives workers beside them"
        );
        let err = workers.worker().await.expect_err("no worktree without a repository");
        assert!(err.to_string().contains("git repository"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
