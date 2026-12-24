//! The store against a hostile workspace: links and swaps, special files, the cap, what is
//! left out, and the speed of a checkpoint when little changed.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use breacher_contracts::{CheckpointId, SandboxError};

use super::*;

/// `<tmp>/ws` (the workspace), `<tmp>/outside` (must never change or leak), `<tmp>/store`.
struct Scratch {
    base: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().join(format!(
            "breacher-checkpoint-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("ws")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        std::fs::write(base.join("outside/id_ed25519"), "SECRET-KEY-MATERIAL\n").unwrap();
        Self { base: base.canonicalize().unwrap() }
    }

    fn ws(&self) -> PathBuf {
        self.base.join("ws")
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.ws().join(rel)
    }

    fn outside(&self) -> PathBuf {
        self.base.join("outside")
    }

    fn store(&self, cap: u64) -> Checkpoints {
        Checkpoints::new(&self.ws(), &CheckpointConfig { dir: self.base.join("store").join("run-1"), cap }).unwrap()
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.at(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.at(rel)).unwrap()
    }

    /// Every blob in the store, as text.
    fn blobs(&self) -> Vec<String> {
        fn walk(dir: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.push(String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned());
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.base.join("store").join("run-1").join("objects"), &mut out);
        out
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // Directories a test locked must be unlocked to be removed.
            let _ = std::process::Command::new("chmod").args(["-R", "u+rwx"]).arg(&self.base).status();
        }
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// The bound while copying, on its own: a file that grew after its size was read (here, a
/// `Meta` that says it is empty) gets past the check before reading, so only the bound while
/// streaming stops it.
#[test]
fn a_file_that_grows_after_its_size_was_read_is_cut_off_while_copied() {
    let s = Scratch::new();
    std::fs::File::create(s.at("grown")).unwrap().set_len(4 * 1024 * 1024).unwrap();
    let checkpoints = s.store(1024 * 1024);
    let mut guard = checkpoints.store.lock().unwrap();
    let store = guard.as_mut().unwrap();
    let root = Arc::new(Dir::open_root(&s.ws()).unwrap());
    let (name, mut meta) = root.list().unwrap().into_iter().find(|(name, _)| name == "grown").unwrap();
    meta.size = 0;
    for keep in [Keep::Store, Keep::Peek] {
        let mut walk = Walk {
            store: &mut *store,
            keep,
            added: Vec::new(),
            peeked: HashMap::new(),
            known: HashMap::new(),
            started: SystemTime::now(),
            unread: Vec::new(),
            read: Vec::new(),
        };
        // A thread reading it whole gives up on it past [`SMALL`].
        let file = Unread { dir: root.clone(), name: name.clone(), meta, path: b"grown".to_vec() };
        assert!(matches!(look(&Mutex::new(&mut walk), &file), Ok(Looked::Big)));
        match (keep, walk.big_file(&root, &name, meta, b"grown")) {
            (Keep::Store, Err(Failure::Cap(why))) => assert!(why.contains("`grown`"), "{why}"),
            (Keep::Peek, Ok(Some(Node::Unreadable { size, .. }))) => {
                assert!(size > 1024 * 1024 && size < 2 * 1024 * 1024, "stopped just past the cap: {size}");
            }
            (_, other) => panic!("{other:?}"),
        }
    }
    let temp = s.base.join("store").join("run-1").join("tmp");
    assert_eq!(std::fs::read_dir(temp).unwrap().count(), 0, "the partial copy was deleted");
    assert!(s.blobs().is_empty(), "and nothing kept");
}

fn find<'d>(diff: &'d WorkspaceDiff, path: &str) -> &'d FileChange {
    diff.changes.iter().find(|c| c.path == path).unwrap_or_else(|| panic!("{path} not in {diff:#?}"))
}

#[tokio::test]
async fn unchanged_workspaces_give_the_same_checkpoint_and_changes_a_new_one() {
    let s = Scratch::new();
    s.write("a.txt", "a\n");
    let store = s.store(DEFAULT_CAP);
    let one = store.checkpoint().await.unwrap();
    assert_eq!(store.checkpoint().await.unwrap(), one, "nothing changed");
    s.write("a.txt", "b\n");
    let two = store.checkpoint().await.unwrap();
    assert_ne!(two, one);
    let diff = store.diff(&one, Some(&two)).await.unwrap();
    assert!(find(&diff, "a.txt").diff.as_deref().unwrap().contains("+b"));
}

#[tokio::test]
async fn ids_of_another_store_are_not_this_ones() {
    let s = Scratch::new();
    let store = s.store(DEFAULT_CAP);
    store.checkpoint().await.unwrap();
    for id in ["other-run.0", "run-1.7", "run-1", "run-1.x", ""] {
        let id = CheckpointId::new(id);
        assert!(matches!(store.restore(&id).await, Err(SandboxError::NoCheckpoint(_))), "{id}");
    }
}

#[tokio::test]
async fn the_store_is_private_and_goes_with_the_sandbox() {
    let s = Scratch::new();
    let dir = s.base.join("store").join("run-1");
    let store = s.store(DEFAULT_CAP);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    }
    drop(store);
    assert!(!dir.exists(), "the store is removed with the sandbox");
}

#[tokio::test]
async fn past_the_cap_a_checkpoint_is_refused_and_keeps_nothing() {
    let s = Scratch::new();
    s.write("small.txt", "1234");
    let store = s.store(10);
    let first = store.checkpoint().await.unwrap();
    s.write("big.txt", &"x".repeat(100));
    let refused = store.checkpoint().await;
    assert!(matches!(&refused, Err(SandboxError::LimitExceeded(why)) if why.contains("full")), "{refused:?}");
    assert_eq!(s.blobs(), vec!["1234".to_string()], "the refused checkpoint's blobs are gone");
    // The earlier checkpoint still restores.
    store.restore(&first).await.unwrap();
    assert!(!s.at("big.txt").exists());
}

#[tokio::test]
async fn gitignore_hides_nothing_and_build_output_is_left_out() {
    let s = Scratch::new();
    s.write(".gitignore", "src/\n*.rs\n");
    s.write("src/lib.rs", "pub fn keep() {}\n");
    s.write("target/debug/big", "build output\n");
    s.write("deep/node_modules/x/index.js", "dep\n");
    let store = s.store(DEFAULT_CAP);
    let before = store.checkpoint().await.unwrap();
    std::fs::remove_dir_all(s.at("src")).unwrap();
    s.write("target/debug/new", "rebuilt\n");
    let diff = store.diff(&before, None).await.unwrap();
    assert!(find(&diff, "src/lib.rs").after.is_none(), "an ignored path is still covered");
    assert_eq!(diff.not_covered, vec!["deep/node_modules/".to_string(), "target/".to_string()]);
    assert!(diff.changes.iter().all(|c| !c.path.starts_with("target")), "{diff:#?}");
    let undone = store.restore(&before).await.unwrap();
    assert!(!undone.not_covered.is_empty());
    assert_eq!(s.read("src/lib.rs"), "pub fn keep() {}\n");
    assert_eq!(s.read("target/debug/new"), "rebuilt\n", "what isn't covered is left as it is");
    assert!(!s.blobs().iter().any(|b| b.contains("build output") || b == "dep\n"), "left out of the store");
}

/// Lets files' times pass out of the window in which they are read again whatever they say.
async fn settle_times() {
    tokio::time::sleep(RACY + Duration::from_millis(100)).await;
}

fn protect(store: &Checkpoints, rules: &[&str]) {
    store.set_protected(crate::protect::Rules::new(rules.iter().map(|rule| (*rule).to_string()).collect()));
}

#[tokio::test]
async fn many_files_read_at_once_keep_their_contents_and_the_cap() {
    let s = Scratch::new();
    // More than one batch, in several directories, one content twenty times.
    for n in 0..600 {
        s.write(&format!("d{}/f{n}.txt", n % 9), &format!("file {n}\n"));
        if n % 30 == 0 {
            s.write(&format!("same/{n}.txt"), "the same\n");
        }
    }
    let store = s.store(DEFAULT_CAP);
    let before = store.checkpoint().await.unwrap();
    assert_eq!(s.blobs().len(), 601, "equal contents are stored once");
    for n in 0..600 {
        s.write(&format!("d{}/f{n}.txt", n % 9), "changed\n");
    }
    assert_eq!(store.restore(&before).await.unwrap().changes.len(), 600);
    for n in 0..600 {
        assert_eq!(s.read(&format!("d{}/f{n}.txt", n % 9)), format!("file {n}\n"));
    }
    drop(store);
    // One byte too little for all of it: refused, and nothing is left.
    let needed = (0..600).map(|n| format!("file {n}\n").len() as u64).sum::<u64>() + 9;
    let store = s.store(needed - 1);
    assert!(matches!(store.checkpoint().await, Err(SandboxError::LimitExceeded(_))));
    assert!(s.blobs().is_empty());
    drop(store);
    s.store(needed).checkpoint().await.expect("exactly the cap fits");
}

/// A workspace over the cap was copied up to the cap, and deleted again, before every action.
#[tokio::test]
async fn a_refused_checkpoint_is_refused_again_without_copying_until_it_could_fit() {
    let s = Scratch::new();
    let mib = |fill: &str| fill.repeat(1024 * 1024 + 1);
    for name in ["a", "b", "c", "d"] {
        s.write(name, &mib(name));
    }
    let store = s.store(3 * 1024 * 1024);
    let copies = || store.store.lock().unwrap().as_ref().unwrap().temp;
    let first = store.checkpoint().await;
    assert!(matches!(first, Err(SandboxError::LimitExceeded(_))), "{first:?}");
    let copied = copies();
    assert!(copied > 0);
    s.write("small.txt", "an edit\n");
    for _ in 0..3 {
        assert_eq!(store.checkpoint().await, first, "the same words");
    }
    assert_eq!(copies(), copied, "nothing was copied again");
    std::fs::remove_file(s.at("a")).unwrap();
    std::fs::remove_file(s.at("b")).unwrap();
    store.checkpoint().await.expect("it fits now");
}

/// Sizes alone would refuse this one for ever: it only fits because its files are the same.
#[tokio::test]
async fn a_workspace_that_shrank_after_a_refusal_is_tried_again() {
    let s = Scratch::new();
    for n in 0..8 {
        s.write(&format!("same/{n}"), &"s".repeat(500));
        s.write(&format!("other/{n}"), &n.to_string().repeat(100));
    }
    let store = s.store(1000);
    assert!(matches!(store.checkpoint().await, Err(SandboxError::LimitExceeded(_))));
    std::fs::remove_dir_all(s.at("other")).unwrap();
    store.checkpoint().await.expect("500 bytes, eight times");
}

#[test]
fn a_copy_that_fails_partway_leaves_nothing_in_the_store() {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("a bad sector"))
        }
    }
    let s = Scratch::new();
    s.write("f", "x");
    let checkpoints = s.store(DEFAULT_CAP);
    let mut guard = checkpoints.store.lock().unwrap();
    let (_, opened) = Dir::open_root(&s.ws()).unwrap().open_file(OsStr::new("f")).unwrap();
    let mut walk = Walk {
        store: guard.as_mut().unwrap(),
        keep: Keep::Store,
        added: Vec::new(),
        peeked: HashMap::new(),
        known: HashMap::new(),
        started: SystemTime::now(),
        unread: Vec::new(),
        read: Vec::new(),
    };
    let failed = walk.copy((&[7u8; 100_000][..]).chain(Broken), opened, b"f");
    assert!(matches!(&failed, Err(Failure::Io(why)) if why.contains("a bad sector")), "{failed:?}");
    let temp = s.base.join("store").join("run-1").join("tmp");
    assert_eq!(std::fs::read_dir(temp).unwrap().count(), 0, "the partial copy was deleted");
}

#[tokio::test]
async fn a_restore_goes_on_past_a_file_it_cannot_put_back() {
    let s = Scratch::new();
    s.write("dir/a.txt", "old\n");
    s.write("dir/b.txt", "old\n");
    s.write("z.txt", "old\n");
    #[cfg(unix)]
    std::fs::set_permissions(s.at("dir"), std::os::unix::fs::PermissionsExt::from_mode(0o750)).unwrap();
    let store = s.store(DEFAULT_CAP);
    store.checkpoint().await.unwrap();
    s.write("dir/a.txt", "new\n");
    s.write("dir/b.txt", "new\n");
    s.write("z.txt", "new\n");
    let ws = s.ws();
    let failed = store
        .run(move |store| {
            // A checkpoint whose `dir/a.txt` is no longer in the store.
            let mut target = store.taken[0].tree.as_ref().clone();
            let Some(Node::Dir { tree, .. }) = target.get_mut(OsStr::new("dir")) else { panic!("dir") };
            let lost = Node::File { hash: [0; 32], size: 4, mode: 0o644 };
            Arc::make_mut(tree).insert("a.txt".into(), lost);
            let (now, _) = store.snapshot(Keep::Peek)?;
            let mut undo = Undo::new(crate::protect::Rules::default(), Worktrees::default(), None);
            store.restore_dir(&mut undo, &Dir::open_root(&ws).unwrap(), &target, Some(&now.tree), &[], 0)?;
            Ok(undo.failed)
        })
        .await
        .unwrap();
    assert!(failed.len() == 1 && failed[0].contains("`dir/a.txt`"), "{failed:?}");
    assert_eq!((s.read("dir/b.txt"), s.read("z.txt")), ("old\n".into(), "old\n".into()), "the rest went back");
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(s.at("dir")).unwrap().permissions()) & 0o777,
        0o750
    );
}

/// The second look found the file unchanged since the first, and so without contents to show.
#[tokio::test]
async fn the_text_diff_is_there_every_time_it_is_asked_for() {
    let s = Scratch::new();
    s.write("a.txt", "old\n");
    let store = s.store(DEFAULT_CAP);
    let before = store.checkpoint().await.unwrap();
    s.write("a.txt", "new\n");
    settle_times().await;
    for look in 0..3 {
        let diff = store.diff(&before, None).await.unwrap();
        assert!(find(&diff, "a.txt").diff.as_deref().is_some_and(|d| d.contains("+new")), "look {look}: {diff:?}");
    }
}

#[tokio::test]
async fn build_output_inside_a_renamed_directory_survives_an_undo() {
    let s = Scratch::new();
    s.write("backend/app.py", "app\n");
    s.write("backend/.venv/bin/python", "python\n");
    let store = s.store(DEFAULT_CAP);
    let before = store.checkpoint().await.unwrap();
    std::fs::rename(s.at("backend"), s.at("api")).unwrap();
    s.write("api/new/deep.py", "new\n");
    let undone = store.restore(&before).await.unwrap();
    assert_eq!(s.read("backend/app.py"), "app\n");
    assert!(!s.at("api/app.py").exists() && !s.at("api/new").exists(), "what is covered goes");
    assert_eq!(s.read("api/.venv/bin/python"), "python\n", "it is in no checkpoint, so nothing could bring it back");
    assert!(undone.not_covered.contains(&"api/.venv/".to_string()), "{undone:?}");
    assert!(undone.changes.iter().all(|c| c.path != "api"), "the directory stays: {undone:?}");
}

#[tokio::test]
async fn a_protected_file_inside_a_renamed_directory_survives_an_undo() {
    let s = Scratch::new();
    s.write("web/yarn.lock", "locked\n");
    s.write("web/index.js", "index\n");
    let store = s.store(DEFAULT_CAP);
    protect(&store, &["**/yarn.lock"]);
    let before = store.checkpoint().await.unwrap();
    std::fs::rename(s.at("web"), s.at("frontend")).unwrap();
    let undone = store.restore(&before).await.unwrap();
    assert_eq!(s.read("web/index.js"), "index\n");
    assert_eq!(s.read("frontend/yarn.lock"), "locked\n");
    assert!(!s.at("frontend/index.js").exists());
    assert!(undone.not_covered.iter().any(|left| left.contains("protected")), "{undone:?}");
}

/// The user's home directory as the workspace holds the store too.
#[tokio::test]
async fn a_store_inside_the_workspace_is_neither_copied_nor_undone() {
    let s = Scratch::new();
    s.write("a.txt", "one\n");
    let config = CheckpointConfig { dir: s.at("data").join("run-1"), cap: DEFAULT_CAP };
    let store = Checkpoints::new(&s.ws(), &config).unwrap();
    let one = store.checkpoint().await.unwrap();
    assert_eq!(store.checkpoint().await.unwrap(), one, "its own files are no change");
    s.write("a.txt", "two\n");
    let two = store.checkpoint().await.unwrap();
    let undone = store.restore(&one).await.unwrap();
    assert_eq!(undone.changes.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
    store.restore(&two).await.expect("the blobs stored since are still there");
    assert_eq!(s.read("a.txt"), "two\n");
}

/// Another agent's branch and commits live in this repository, though its files don't.
#[tokio::test]
async fn an_undo_leaves_git_worktrees_with_their_branches_and_commits() {
    let s = Scratch::new();
    s.write(".git/HEAD", "ref: refs/heads/main\n");
    s.write(".git/refs/heads/main", "1111\n");
    s.write(".git/objects/11/old", "old\n");
    let store = s.store(DEFAULT_CAP);
    let before = store.checkpoint().await.unwrap();
    s.write(".git/worktrees/work-1/HEAD", "ref: refs/heads/breacher/work-1\n");
    s.write(".git/worktrees/work-1/index", "index\n");
    s.write(".git/refs/heads/breacher/work-1", "2222\n");
    s.write(".git/logs/refs/heads/breacher/work-1", "log\n");
    s.write(".git/objects/22/new", "theirs\n");
    s.write(".git/refs/heads/mine", "3333\n");
    s.write(".git/refs/heads/main", "3333\n");
    std::fs::remove_file(s.at(".git/objects/11/old")).unwrap();
    let view = store.diff(&before, None).await.unwrap();
    let undone = store.restore(&before).await.unwrap();
    for diff in [&view, &undone] {
        let paths: Vec<&str> = diff.changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, [".git/objects/11/old", ".git/refs/heads/main", ".git/refs/heads/mine"]);
        assert!(diff.not_covered.iter().any(|left| left.starts_with(".git/worktrees/work-1/")), "{diff:?}");
    }
    assert_eq!(s.read(".git/worktrees/work-1/index"), "index\n");
    assert_eq!(s.read(".git/refs/heads/breacher/work-1"), "2222\n");
    assert_eq!(s.read(".git/objects/22/new"), "theirs\n");
    assert_eq!(s.read(".git/refs/heads/main"), "1111\n", "the agent's own commits are undone");
    assert!(!s.at(".git/refs/heads/mine").exists());
    assert_eq!(s.read(".git/objects/11/old"), "old\n");

    // A commit made there since a checkpoint that already had the worktree stays too.
    let with = store.checkpoint().await.unwrap();
    s.write(".git/refs/heads/breacher/work-1", "4444\n");
    s.write(".git/objects/44/new", "theirs too\n");
    store.restore(&with).await.unwrap();
    assert_eq!(s.read(".git/refs/heads/breacher/work-1"), "4444\n");
    assert_eq!(s.read(".git/objects/44/new"), "theirs too\n");
}

/// Git packs branches into `.git/packed-refs` by itself, and that file goes back.
#[tokio::test]
async fn an_undo_keeps_a_worktrees_branch_that_git_packed_since() {
    let (first, second, third) = ("1".repeat(40), "2".repeat(40), "3".repeat(40));
    let packed = |commit: &str| {
        format!(
            "# pack-refs with: peeled fully-peeled sorted \n{commit} refs/heads/breacher/work-1\n{commit} refs/tags/v1\n^{commit}\n"
        )
    };
    // What the checkpoint has of the branch: its own file, nothing, or an older commit, packed.
    for (loose, was_packed) in [(true, false), (false, false), (false, true)] {
        let s = Scratch::new();
        s.write(".git/HEAD", "ref: refs/heads/main\n");
        s.write(".git/refs/heads/main", "main\n");
        if loose || was_packed {
            s.write(".git/worktrees/work-1/HEAD", "ref: refs/heads/breacher/work-1\n");
        }
        if loose {
            s.write(".git/refs/heads/breacher/work-1", &format!("{first}\n"));
        }
        if was_packed {
            s.write(".git/packed-refs", &packed(&first));
        }
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        s.write(".git/worktrees/work-1/HEAD", "ref: refs/heads/breacher/work-1\n");
        let _ = std::fs::remove_dir_all(s.at(".git/refs/heads/breacher"));
        s.write(".git/packed-refs", &packed(&second));
        store.restore(&before).await.unwrap();
        assert_eq!(s.at(".git/packed-refs").exists(), was_packed);
        assert_eq!(s.read(".git/refs/heads/breacher/work-1"), format!("{second}\n"), "{loose} {was_packed}");
        assert!(!s.at(".git/refs/tags/v1").exists(), "only worktrees' branches are kept");

        // A file of its own is newer than what is packed.
        s.write(".git/refs/heads/breacher/work-1", &format!("{third}\n"));
        s.write(".git/packed-refs", &packed(&second));
        store.restore(&before).await.unwrap();
        assert_eq!(s.read(".git/refs/heads/breacher/work-1"), format!("{third}\n"));
    }
}

/// The agent can write any name in a worktree's record and in `packed-refs`.
#[tokio::test]
async fn a_worktrees_branch_can_not_name_a_path_outside_the_refs() {
    let s = Scratch::new();
    s.write(".git/HEAD", "ref: refs/heads/main\n");
    s.write(".git/refs/heads/main", "main\n");
    let store = s.store(DEFAULT_CAP);
    let before = store.checkpoint().await.unwrap();
    let (name, commit) = ("refs/heads/../../../../outside/planted", "2".repeat(40));
    s.write(".git/worktrees/work-1/HEAD", &format!("ref: {name}\n"));
    s.write(".git/packed-refs", &format!("{commit} {name}\n"));
    store.restore(&before).await.unwrap();
    assert!(!s.outside().join("planted").exists());
}

/// With no worktrees, all of `.git` goes back, objects too.
#[tokio::test]
async fn an_undo_without_worktrees_takes_git_objects_back() {
    let s = Scratch::new();
    s.write(".git/HEAD", "ref: refs/heads/main\n");
    s.write(".git/objects/11/old", "old\n");
    let store = s.store(DEFAULT_CAP);
    let before = store.checkpoint().await.unwrap();
    s.write(".git/objects/22/new", "new\n");
    store.restore(&before).await.unwrap();
    assert!(!s.at(".git/objects/22").exists());
}

#[cfg(windows)]
mod on_windows {
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::{Command, Stdio};

    use super::*;

    /// Opens a file so that nobody else can read, write or delete it.
    fn lock(path: &Path) -> std::fs::File {
        std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(path).unwrap()
    }

    /// A junction, which needs no privilege.
    fn junction(link: &Path, to: &Path) {
        let plain = |path: &Path| path.to_str().unwrap().trim_start_matches(r"\\?\").to_string();
        let made = Command::new("cmd").args(["/C", "mklink", "/J", &plain(link), &plain(to)]).output().unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    #[tokio::test]
    async fn a_directory_in_use_does_not_keep_the_rest_from_going_back() {
        let s = Scratch::new();
        s.write("z.txt", "old\n");
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        s.write("aaa/new.txt", "new\n");
        s.write("bbb/new.txt", "new\n");
        s.write("z.txt", "changed\n");
        // A shell standing in the directory, as the user's terminal may.
        let cwd = s.at("aaa").to_str().unwrap().trim_start_matches(r"\\?\").to_string();
        let mut shell = Command::new("cmd")
            .arg("/K")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // It holds the directory once it runs, not from the moment it is made.
        std::io::Read::read_exact(shell.stdout.as_mut().unwrap(), &mut [0]).unwrap();
        let restored = store.restore(&before).await;
        let _ = shell.kill();
        let _ = shell.wait();
        let Err(SandboxError::Other(why)) = restored else { panic!("{restored:?}") };
        assert!(why.contains("partly restored") && why.contains("`aaa`"), "{why}");
        assert!(!why.contains("bbb") && !why.contains("z.txt"), "{why}");
        assert_eq!(s.read("z.txt"), "old\n");
        assert!(!s.at("aaa/new.txt").exists() && !s.at("bbb").exists());
        store.restore(&before).await.expect("once nothing holds it");
        assert!(!s.at("aaa").exists());
    }

    #[tokio::test]
    async fn a_file_in_use_stops_neither_a_checkpoint_nor_an_undo() {
        let s = Scratch::new();
        s.write("a.txt", "old\n");
        s.write("app.mdf", "data\n");
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        s.write("app.mdf", "data, changed\n");
        s.write("a.txt", "new\n");
        let held = lock(&s.at("app.mdf"));
        let left = "app.mdf (in use by another program)".to_string();
        let diff = store.diff(&before, None).await.unwrap();
        assert_eq!(diff.changes.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
        assert_eq!(diff.not_covered, std::slice::from_ref(&left));
        let during = store.checkpoint().await.expect("one file in use doesn't stop it");
        let undone = store.restore(&before).await.unwrap();
        assert_eq!(undone.not_covered, std::slice::from_ref(&left));
        assert_eq!(s.read("a.txt"), "old\n");
        drop(held);
        assert_eq!(s.read("app.mdf"), "data, changed\n", "left as it was");
        // Going to the checkpoint that couldn't read it leaves it alone, whatever it is now.
        s.write("app.mdf", "data, later\n");
        let undone = store.restore(&during).await.unwrap();
        assert_eq!(undone.not_covered, [left]);
        assert_eq!((s.read("a.txt"), s.read("app.mdf")), ("new\n".into(), "data, later\n".into()));
    }

    #[tokio::test]
    async fn an_undo_removes_junctions_and_never_what_they_point_to() {
        let s = Scratch::new();
        s.write("a.txt", "old\n");
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        s.write("a.txt", "new\n");
        s.write("new/inner/x.txt", "x\n");
        junction(&s.at("new/link"), &s.outside());
        junction(&s.at("top"), &s.outside());
        store.restore(&before).await.unwrap();
        assert!(!s.at("new").exists() && std::fs::symlink_metadata(s.at("top")).is_err());
        assert_eq!(s.read("a.txt"), "old\n");
        assert_eq!(std::fs::read_to_string(s.outside().join("id_ed25519")).unwrap(), "SECRET-KEY-MATERIAL\n");
    }

    /// With Developer Mode the link comes back; without it, the undo says so and does the rest.
    #[tokio::test]
    async fn a_directory_link_comes_back_as_one_or_is_named() {
        let s = Scratch::new();
        s.write("a.txt", "old\n");
        s.write("real/file.txt", "inside\n");
        s.write("other/file.txt", "other\n");
        junction(&s.at("gone"), &s.at("real"));
        junction(&s.at("moved"), &s.at("real"));
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        std::fs::remove_dir(s.at("gone")).unwrap();
        std::fs::remove_dir(s.at("moved")).unwrap();
        junction(&s.at("moved"), &s.at("other"));
        s.write("a.txt", "new\n");
        let undone = store.restore(&before).await.unwrap();
        assert_eq!(s.read("a.txt"), "old\n");
        if undone.not_covered.is_empty() {
            assert_eq!(s.read("gone/file.txt"), "inside\n");
            assert_eq!(s.read("moved/file.txt"), "inside\n");
        } else {
            assert_eq!(undone.not_covered.len(), 2, "{undone:?}");
            assert!(undone.changes.iter().all(|c| c.path == "a.txt"), "{undone:?}");
            assert_eq!(s.read("moved/file.txt"), "other\n", "the link there was not lost");
        }
    }
}

#[cfg(unix)]
mod unix_attacks {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use breacher_contracts::EntryState;

    use super::*;

    /// A FIFO (`mknodat` isn't on every Unix).
    fn mkfifo(path: &Path) {
        assert!(std::process::Command::new("mkfifo").arg(path).status().unwrap().success());
    }

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[tokio::test]
    async fn a_snapshot_keeps_a_link_as_a_link_and_never_reads_its_target() {
        let s = Scratch::new();
        symlink(s.outside().join("id_ed25519"), s.at("key")).unwrap();
        symlink(s.outside(), s.at("dir")).unwrap();
        s.write("ok.txt", "fine\n");
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        assert!(!s.blobs().iter().any(|b| b.contains("SECRET")), "a link's target must never enter the store");
        // Swap the link for another; the diff names the targets, never their contents.
        std::fs::remove_file(s.at("key")).unwrap();
        symlink("/etc/passwd", s.at("key")).unwrap();
        let diff = store.diff(&before, None).await.unwrap();
        let key = find(&diff, "key");
        let outside = s.outside().join("id_ed25519").display().to_string();
        assert_eq!(key.before, Some(EntryState::Symlink { target: outside }));
        assert_eq!(key.diff, None);
        assert!(!format!("{diff:?}").contains("SECRET") && !format!("{diff:?}").contains("root:"));
        assert!(diff.changes.iter().all(|c| !c.path.starts_with("dir/")), "a linked directory isn't entered");
    }

    #[tokio::test]
    async fn special_files_are_never_opened() {
        let s = Scratch::new();
        mkfifo(&s.at("fifo"));
        let listener = std::os::unix::net::UnixListener::bind(s.at("sock")).unwrap();
        s.write("ok.txt", "fine\n");
        let store = s.store(DEFAULT_CAP);
        // A FIFO opened for reading with no writer would block forever.
        let taken = tokio::time::timeout(std::time::Duration::from_secs(10), store.checkpoint()).await;
        let id = taken.expect("a FIFO must not hang the snapshot").unwrap();
        let diff = store.diff(&id, None).await.unwrap();
        assert_eq!(diff.not_covered, vec!["fifo (a special file)".to_string(), "sock (a special file)".to_string()]);
        // One made since goes; the ones the checkpoint saw stay.
        mkfifo(&s.at("new-fifo"));
        s.write("ok.txt", "changed\n");
        let diff = store.diff(&id, None).await.unwrap();
        assert!(find(&diff, "new-fifo").before.is_none(), "an undo removes it, so it says so");
        assert!(!diff.not_covered.iter().any(|left| left.contains("new-fifo")));
        let undone = store.restore(&id).await.unwrap();
        assert_eq!(undone.changes.len(), 2, "{undone:?}");
        assert!(!s.at("new-fifo").exists());
        assert!(s.at("fifo").exists() && s.at("sock").exists(), "left as they are");
        assert_eq!(s.read("ok.txt"), "fine\n");
        // One deleted since can't come back, and isn't said to.
        std::fs::remove_file(s.at("fifo")).unwrap();
        assert!(store.restore(&id).await.unwrap().changes.is_empty());
        drop(listener);
    }

    #[tokio::test]
    async fn files_that_change_or_vanish_while_read_dont_break_a_snapshot() {
        let s = Scratch::new();
        for n in 0..200 {
            s.write(&format!("churn/{n}.txt"), "x\n");
        }
        let store = s.store(DEFAULT_CAP);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let churn = {
            let (root, stop) = (s.at("churn"), stop.clone());
            std::thread::spawn(move || {
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let path = root.join(format!("{}.txt", n % 200));
                    let _ = std::fs::remove_file(&path);
                    let _ = std::fs::write(&path, n.to_string());
                    let dir = root.join(format!("d{}", n % 7));
                    let _ = std::fs::create_dir(&dir).or_else(|_| std::fs::remove_dir(&dir));
                    n += 1;
                }
            })
        };
        for _ in 0..30 {
            store.checkpoint().await.expect("a snapshot copes with a changing tree");
        }
        stop.store(true, Ordering::Relaxed);
        churn.join().unwrap();
    }

    #[tokio::test]
    async fn restore_never_writes_through_a_directory_swapped_for_a_link() {
        let s = Scratch::new();
        s.write("src/main.rs", "fn main() {}\n");
        s.write("src/deep/mod.rs", "mod x;\n");
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        // The agent replaces src/ with a link to a directory outside (on the host, `~`).
        std::fs::remove_dir_all(s.at("src")).unwrap();
        symlink(s.outside(), s.at("src")).unwrap();
        store.restore(&before).await.unwrap();
        let outside: Vec<_> = std::fs::read_dir(s.outside()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(outside, vec![std::ffi::OsString::from("id_ed25519")], "nothing was written outside");
        assert!(std::fs::symlink_metadata(s.at("src")).unwrap().is_dir(), "src is a real directory again");
        assert_eq!(s.read("src/deep/mod.rs"), "mod x;\n");
    }

    #[tokio::test]
    async fn restore_never_writes_through_a_file_swapped_for_a_link() {
        let s = Scratch::new();
        s.write("a.txt", "original\n");
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        std::fs::remove_file(s.at("a.txt")).unwrap();
        symlink(s.outside().join("id_ed25519"), s.at("a.txt")).unwrap();
        store.restore(&before).await.unwrap();
        assert_eq!(std::fs::read_to_string(s.outside().join("id_ed25519")).unwrap(), "SECRET-KEY-MATERIAL\n");
        assert!(std::fs::symlink_metadata(s.at("a.txt")).unwrap().is_file());
        assert_eq!(s.read("a.txt"), "original\n");
    }

    #[tokio::test]
    async fn restore_replaces_files_instead_of_writing_into_them() {
        // A hard link the agent made to a workspace file must keep its contents: the file is
        // replaced, not written through.
        let s = Scratch::new();
        s.write("a.txt", "original\n");
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        s.write("a.txt", "changed\n");
        std::fs::hard_link(s.at("a.txt"), s.outside().join("hard")).unwrap();
        store.restore(&before).await.unwrap();
        assert_eq!(s.read("a.txt"), "original\n");
        assert_eq!(std::fs::read_to_string(s.outside().join("hard")).unwrap(), "changed\n");
    }

    #[tokio::test]
    async fn the_directory_opener_refuses_links() {
        let s = Scratch::new();
        symlink(s.outside(), s.at("link")).unwrap();
        let root = Dir::open_root(&s.ws()).unwrap();
        assert!(root.open_dir(OsStr::new("link")).is_err(), "a link is never entered");
        assert!(root.open_file(OsStr::new("link")).is_err(), "a link is never read");
        assert!(open_or_make(&root, OsStr::new("link"), b"link").is_err(), "nor made a directory through");
    }

    #[tokio::test]
    async fn restore_brings_back_modes_and_locked_directories() {
        let s = Scratch::new();
        s.write("bin/run.sh", "echo hi\n");
        s.write("ro/locked.txt", "locked\n");
        std::fs::set_permissions(s.at("bin/run.sh"), PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::set_permissions(s.at("ro"), PermissionsExt::from_mode(0o555)).unwrap();
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        std::fs::set_permissions(s.at("bin/run.sh"), PermissionsExt::from_mode(0o600)).unwrap();
        std::fs::set_permissions(s.at("ro"), PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(s.at("ro/new.txt"), "new\n").unwrap();
        std::fs::set_permissions(s.at("ro"), PermissionsExt::from_mode(0o000)).unwrap();
        let undone = store.restore(&before).await.unwrap();
        assert!(undone.changes.iter().any(|c| c.path == "bin/run.sh"));
        assert_eq!(mode(&s.at("bin/run.sh")), 0o755);
        assert_eq!(mode(&s.at("ro")), 0o555);
        assert!(!s.at("ro/new.txt").exists(), "a file made inside a locked directory is removed");
        assert_eq!(s.read("ro/locked.txt"), "locked\n");
    }

    #[tokio::test]
    async fn restore_removes_what_was_made_since_of_every_kind() {
        let s = Scratch::new();
        s.write("keep.txt", "keep\n");
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        s.write("new/deep/file.txt", "new\n");
        symlink(s.outside(), s.at("new-link")).unwrap();
        mkfifo(&s.at("new-fifo"));
        // A name restore might pick for its temporary files, taken.
        s.write(&format!(".breacher-restore-{}-1", std::process::id()), "squatter\n");
        std::fs::remove_file(s.at("keep.txt")).unwrap();
        store.restore(&before).await.unwrap();
        let mut left: Vec<_> = std::fs::read_dir(s.ws()).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, vec![std::ffi::OsString::from("keep.txt")]);
        assert_eq!(std::fs::read_dir(s.outside()).unwrap().count(), 1, "the link's target is untouched");
    }

    #[tokio::test]
    async fn equal_metadata_with_new_contents_is_still_seen() {
        // A command can put the mtime back after changing a file; the ctime gives it away (and
        // a recent change is hashed again anyway).
        let s = Scratch::new();
        s.write("a.txt", "aaaa");
        let old = rustix::fs::Timespec { tv_sec: 1_000_000_000, tv_nsec: 0 };
        let times = rustix::fs::Timestamps { last_access: old, last_modification: old };
        let ws = std::fs::File::open(s.ws()).unwrap();
        rustix::fs::utimensat(&ws, "a.txt", &times, rustix::fs::AtFlags::empty()).unwrap();
        let store = s.store(DEFAULT_CAP);
        let one = store.checkpoint().await.unwrap();
        std::fs::write(s.at("a.txt"), "bbbb").unwrap();
        rustix::fs::utimensat(&ws, "a.txt", &times, rustix::fs::AtFlags::empty()).unwrap();
        let two = store.checkpoint().await.unwrap();
        assert_ne!(one, two, "the change must be seen");
        store.restore(&one).await.unwrap();
        assert_eq!(s.read("a.txt"), "aaaa");
    }

    /// The review's probe: a sparse file costs a command nothing, but must not make the store
    /// copy it before refusing it.
    #[tokio::test]
    async fn a_sparse_file_past_the_cap_is_refused_before_anything_is_copied() {
        let s = Scratch::new();
        s.write("small.txt", "small\n");
        let big = std::fs::File::create(s.at("big")).unwrap();
        big.set_len(2 * 1024 * 1024 * 1024).unwrap();
        let store = s.store(1024 * 1024);
        let started = std::time::Instant::now();
        let refused = store.checkpoint().await;
        assert!(matches!(&refused, Err(SandboxError::LimitExceeded(why)) if why.contains("`big`")), "{refused:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "refused at once: {:?}", started.elapsed());
        let temp = s.base.join("store").join("run-1").join("tmp");
        assert_eq!(std::fs::read_dir(temp).unwrap().count(), 0, "nothing was copied");
        assert!(s.blobs().is_empty(), "and nothing kept");
        // The undo view still works: the file isn't read, just marked.
        std::fs::remove_file(s.at("big")).unwrap();
        let before = store.checkpoint().await.unwrap();
        let big = std::fs::File::create(s.at("big")).unwrap();
        big.set_len(2 * 1024 * 1024 * 1024).unwrap();
        let started = std::time::Instant::now();
        let diff = store.diff(&before, None).await.unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(find(&diff, "big").before.is_none());
        store.restore(&before).await.unwrap();
        assert!(!s.at("big").exists());
    }

    /// How deep the deepest test trees go. On macOS each directory made or removed costs more the
    /// deeper it is (CI: 5,000 levels took 48 s, where Linux takes 0.1 s), so 100,000 would take
    /// hours there; Linux (and its CI job) runs the review's 100,000, and macOS a depth still
    /// well past [`MAX_DEPTH`] and [`REMOVE_DEPTH`].
    const DEEPEST: usize = if cfg!(target_os = "macos") { 1_000 } else { 100_000 };
    const DEEPER: usize = if cfg!(target_os = "macos") { 1_000 } else { 5_000 };

    /// `d/d/d/…` `levels` deep under `name`, made one level at a time (no path is ever long).
    fn deep(s: &Scratch, name: &str, levels: usize) {
        let mut dir = std::fs::File::open(s.ws()).unwrap();
        let mut name = name.to_string();
        for _ in 0..levels {
            rustix::fs::mkdirat(&dir, name.as_str(), rustix::fs::Mode::from_raw_mode(0o755)).unwrap();
            let next = rustix::fs::openat(
                &dir,
                name.as_str(),
                rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY,
                rustix::fs::Mode::empty(),
            )
            .unwrap();
            dir = std::fs::File::from(next);
            name = "d".into();
        }
        rustix::fs::mkdirat(&dir, "bottom", rustix::fs::Mode::from_raw_mode(0o755)).unwrap();
    }

    /// The review's second probe: 100,000 levels made by a command. Before, the snapshot's
    /// recursion overflowed the blocking thread's stack and aborted Breacher.
    #[tokio::test]
    async fn a_tree_of_any_depth_neither_crashes_nor_blocks_undo() {
        let s = Scratch::new();
        s.write("keep.txt", "keep\n");
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        deep(&s, "deep", DEEPEST);
        // A checkpoint is refused with the reason, at once.
        let refused = store.checkpoint().await;
        assert!(
            matches!(&refused, Err(SandboxError::Other(why)) if why.contains("nested more than 256")),
            "{refused:?}"
        );
        // The undo view shows it, without going all the way down.
        let diff = store.diff(&before, None).await.unwrap();
        assert!(find(&diff, "deep").before.is_none(), "{:?}", &diff.changes[..3]);
        assert!(diff.changes.len() <= MAX_DEPTH + 2, "{}", diff.changes.len());
        // And the undo removes all of it.
        let undone = store.restore(&before).await.unwrap();
        assert!(undone.changes.iter().any(|c| c.path == "deep"));
        assert!(!s.at("deep").exists(), "the deep tree is gone");
        let left: Vec<_> = std::fs::read_dir(s.ws()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("keep.txt")], "no moved pieces are left");
        // Checkpoints work again.
        store.checkpoint().await.unwrap();
    }

    #[tokio::test]
    async fn a_deep_tree_in_a_checkpoint_is_restored_and_a_deeper_one_removed() {
        // Within the limit, a deep tree is kept and put back; past REMOVE_DEPTH it is removed in
        // rounds.
        let s = Scratch::new();
        deep(&s, "kept", 200);
        let store = s.store(DEFAULT_CAP);
        let before = store.checkpoint().await.unwrap();
        std::fs::rename(s.at("kept"), s.at("moved")).unwrap();
        deep(&s, "fresh", DEEPER);
        store.restore(&before).await.unwrap();
        assert!(!s.at("moved").exists() && !s.at("fresh").exists());
        let bottom = (0..199).fold(s.at("kept"), |path, _| path.join("d")).join("bottom");
        assert!(bottom.is_dir(), "the deep tree is back to its bottom");
        assert!(store.diff(&before, None).await.unwrap().is_empty());
    }

    /// The numbers for the PR: `cargo test -p breacher-sandbox --release -- --ignored --nocapture
    /// a_checkpoint_of_ten_thousand_files`.
    #[tokio::test]
    #[ignore = "a timing, run by hand"]
    async fn a_checkpoint_of_ten_thousand_files() {
        let s = Scratch::new();
        for n in 0..10_000 {
            s.write(&format!("d{}/e{}/f{n}.txt", n % 50, n % 7), &format!("file {n}\n").repeat(20));
        }
        let store = s.store(DEFAULT_CAP);
        let time = |label: &str, start: std::time::Instant| println!("{label}: {:?}", start.elapsed());
        let start = std::time::Instant::now();
        store.checkpoint().await.unwrap();
        time("first checkpoint (copies every file)", start);
        // Let the racy window pass, so unchanged files are recognised without reading them.
        std::thread::sleep(RACY + std::time::Duration::from_millis(100));
        store.checkpoint().await.unwrap();
        let start = std::time::Instant::now();
        store.checkpoint().await.unwrap();
        time("unchanged", start);
        s.write("d3/e3/f3.txt", "changed\n");
        let start = std::time::Instant::now();
        store.checkpoint().await.unwrap();
        time("one file changed", start);
    }

    /// A real tree's first checkpoint, for the PR: `BREACHER_TIMING_DIR=<a repo> cargo test -p
    /// breacher-sandbox --release -- --ignored --nocapture a_first_checkpoint_of_a_real_tree`. It
    /// only reads that directory.
    #[tokio::test]
    #[ignore = "a timing, run by hand"]
    async fn a_first_checkpoint_of_a_real_tree() {
        let Some(dir) = std::env::var_os("BREACHER_TIMING_DIR") else { return };
        let s = Scratch::new();
        let store = Checkpoints::new(
            &PathBuf::from(dir).canonicalize().unwrap(),
            &CheckpointConfig { dir: s.base.join("store").join("run-1"), cap: DEFAULT_CAP },
        )
        .unwrap();
        let start = std::time::Instant::now();
        let id = store.checkpoint().await.unwrap();
        println!(
            "first checkpoint: {:?}, {} MiB stored",
            start.elapsed(),
            store_size(&s.base.join("store")) / (1024 * 1024)
        );
        std::thread::sleep(RACY + std::time::Duration::from_millis(100));
        store.checkpoint().await.unwrap();
        let start = std::time::Instant::now();
        store.checkpoint().await.unwrap();
        println!("unchanged: {:?}", start.elapsed());
        let diff = store.diff(&id, None).await.unwrap();
        println!("left out: {:?}", diff.not_covered);
    }

    fn store_size(dir: &Path) -> u64 {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| {
                let meta = std::fs::symlink_metadata(e.path()).unwrap();
                if meta.is_dir() { store_size(&e.path()) } else { meta.len() }
            })
            .sum()
    }
}
