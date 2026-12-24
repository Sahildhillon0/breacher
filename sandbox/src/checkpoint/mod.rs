//! Workspace checkpoints (D-070, D-071): a small content-addressed store of our own, on the
//! host, outside the workspace and never mounted into the sandbox.
//!
//! * **Blobs** (file contents) are files named by their SHA-256 under `objects/`, written once:
//!   a file that didn't change costs nothing in the next checkpoint.
//! * **Trees** (what each directory holds: files with their hash and mode, directories, links
//!   with their target, never followed) are kept in memory. A checkpoint is the root tree;
//!   directories that didn't change share their tree with the checkpoint before.
//! * **Unchanged files are not read again:** a file whose device, inode, size, mtime and ctime
//!   match the last snapshot keeps its hash. The ctime is there because a command can set the
//!   mtime back (`touch -d`) but not the ctime. A file changed within the last two seconds
//!   isn't trusted that way, since a change in the same clock tick wouldn't show.
//! * **Files are read by a few threads**, a batch at a time ([`READERS`]); big ones one after
//!   another. The walk itself, the cap and the rollback are one thread's.
//! * **Left out** (not covered): directories with a fixed set of names that hold rebuilt
//!   things (`target`, `node_modules`, …; [`EXCLUDED`]) at any depth, and special files
//!   (FIFOs, sockets, devices), which are never opened. Nothing in the workspace decides what is
//!   left out: `.gitignore` is not read, so the agent can't use it to hide a file from a
//!   checkpoint. Restoring leaves what isn't covered as it is, inside a directory it removes
//!   too: that directory then stays, for what it holds. So do protected paths, and the records,
//!   branches and commits of the repository's git worktrees ([`Worktrees`]).
//! * **In use:** a file another Windows program holds so that it can't be read is recorded as
//!   such, not covered, instead of stopping the checkpoint.
//! * **The cap:** the blobs of one store may not pass `cap` bytes. A checkpoint that would is
//!   refused ([`SandboxError::LimitExceeded`]), and nothing of it is kept. The next ones are
//!   refused from the files' sizes alone, until they could fit.
//! * **Restoring goes on past what it can't change** (a file in use), and names it at the end.
//!   Only a directory swapped for a link while it works stops it.
//!
//! The workspace is the agent's, so every entry is treated as hostile: see `unix.rs` for how
//! nothing is followed or opened that shouldn't be. Restoring removes what shouldn't be there
//! (a link stands where a directory was: the link goes, and the directory is made again) and
//! writes files as new files renamed into place.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use breacher_contracts::{CheckpointId, EntryState, FileChange, SandboxError, WorkspaceDiff};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;

use sys::Dir;

/// Directory names whose contents checkpoints leave out, wherever they are: build output and
/// installed dependencies, which are rebuilt rather than restored. Fixed here; nothing in the
/// workspace changes it.
pub const EXCLUDED: [&str; 14] = [
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".gradle",
    ".next",
    ".nuxt",
    ".turbo",
    ".parcel-cache",
];

/// The default size cap of one store: 2 GiB of file contents.
pub const DEFAULT_CAP: u64 = 2 * 1024 * 1024 * 1024;
/// File contents kept in memory for the diff against "now", per file.
const PEEK_CAP: u64 = 256 * 1024;
/// The text diffs of one [`WorkspaceDiff`], in all; past it, changes are listed without one.
const DIFFS_CAP: usize = 1024 * 1024;
/// A file changed this recently is hashed again next time, whatever its metadata says.
const RACY: Duration = Duration::from_secs(2);
/// How deep a snapshot goes. A workspace nested deeper can't be checkpointed (it says so), and
/// is not looked into when showing how things are now. It bounds the snapshot's recursion (and
/// the restore's and the diff's, which follow the snapshots) and the descriptors it holds.
pub(crate) const MAX_DEPTH: usize = 256;
/// How deep removing a tree goes, past [`MAX_DEPTH`], before it moves what is below up beside
/// it for a later round: so removing a tree of any depth holds a bounded number of descriptors,
/// and its recursion is bounded too.
const REMOVE_DEPTH: usize = 64;
/// Files up to this size are read whole by one of the reading threads, and written to the store
/// once their hash says they are new. Bigger ones are copied while they are read, one at a time.
const SMALL: u64 = 1024 * 1024;
/// The most threads that read files at once.
const READERS: usize = 8;
/// The failures a restore names; past it, only their number.
const FAILURES_SHOWN: usize = 10;
/// What a restore leaves of a file or link, and why.
const IN_USE: &str = "in use by another program";
/// A file in the store, rewritten at every checkpoint: a store whose `alive` is old belongs to
/// a Breacher that ended without removing it.
pub const ALIVE: &str = "alive";

/// Where a sandbox keeps its checkpoints, and how much they may hold. The harness chooses it.
#[derive(Debug, Clone)]
pub struct CheckpointConfig {
    /// The store's directory. It must not exist yet; it is created (0700) and removed when the
    /// sandbox is dropped. Its name prefixes every checkpoint id, so ids from another store
    /// are never taken for this one's.
    pub dir: PathBuf,
    /// The most bytes of file contents the store may hold.
    pub cap: u64,
}

// ---- What a snapshot records ----

/// What a directory entry is, from its metadata (links not followed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Dir,
    Symlink,
    /// A FIFO, socket or device: never opened, not covered.
    Other,
}

/// What says a file is unchanged without reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Key {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) size: u64,
    pub(crate) mtime: i128,
    pub(crate) ctime: i128,
}

/// An entry's metadata.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Meta {
    pub(crate) kind: Kind,
    pub(crate) mode: u32,
    pub(crate) size: u64,
    pub(crate) key: Key,
}

type Hash = [u8; 32];
type Tree = BTreeMap<OsString, Node>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    File {
        hash: Hash,
        size: u64,
        mode: u32,
    },
    Dir {
        mode: u32,
        tree: Arc<Tree>,
    },
    Symlink {
        target: Vec<u8>,
        /// Made as a link to a directory. Always false on Unix, where links have no kind.
        dir: bool,
    },
    /// A FIFO, socket or device: only that it was there, so a restore leaves it.
    Special,
    /// A file another program held so that it couldn't be read (Windows): not covered.
    InUse {
        mode: u32,
        size: u64,
    },
    /// A directory whose contents are left out ([`EXCLUDED`]).
    Skipped {
        mode: u32,
    },
    /// A file or directory that wasn't read while looking at how things are now: its owner
    /// took away the rights, a file bigger than the store's cap, or a directory past
    /// [`MAX_DEPTH`]. Never in a checkpoint: a checkpoint fails instead.
    Unreadable {
        kind: Kind,
        mode: u32,
        size: u64,
    },
}

impl Node {
    fn kind(&self) -> Kind {
        match self {
            Self::File { .. } | Self::InUse { .. } => Kind::File,
            Self::Special => Kind::Other,
            Self::Dir { .. } | Self::Skipped { .. } => Kind::Dir,
            Self::Symlink { .. } => Kind::Symlink,
            Self::Unreadable { kind, .. } => *kind,
        }
    }

    fn state(&self) -> EntryState {
        match self {
            Self::File { hash, size, mode } => EntryState::File { size: *size, mode: *mode, hash: hex(hash) },
            Self::Dir { mode, .. } | Self::Skipped { mode } => EntryState::Dir { mode: *mode },
            Self::Symlink { target, .. } => {
                EntryState::Symlink { target: String::from_utf8_lossy(target).into_owned() }
            }
            Self::Special => EntryState::File { size: 0, mode: 0, hash: "(a special file)".into() },
            Self::InUse { mode, size } => EntryState::File { size: *size, mode: *mode, hash: format!("({IN_USE})") },
            Self::Unreadable { kind: Kind::Dir, mode, .. } => EntryState::Dir { mode: *mode },
            Self::Unreadable { mode, size, .. } => {
                EntryState::File { size: *size, mode: *mode, hash: "(unreadable)".into() }
            }
        }
    }
}

/// One checkpoint: the root's mode and what it held.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    mode: u32,
    tree: Arc<Tree>,
}

fn hex(hash: &Hash) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

fn excluded(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| EXCLUDED.contains(&name))
}

/// A workspace-relative path for people: `/`-separated, lossy where a name isn't UTF-8.
fn shown(rel: &[u8]) -> String {
    String::from_utf8_lossy(rel).into_owned()
}

fn child(rel: &[u8], name: &OsStr) -> Vec<u8> {
    let mut out = rel.to_vec();
    if !out.is_empty() {
        out.push(b'/');
    }
    out.extend(sys::name_bytes(name));
    out
}

/// Why a checkpoint or restore stopped.
#[derive(Debug)]
enum Failure {
    /// The store's cap.
    Cap(String),
    /// Something else took a directory's place while it was worked on: never go on through it.
    Swapped(String),
    /// Anything else, in words.
    Io(String),
}

impl From<Failure> for SandboxError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Cap(why) => SandboxError::LimitExceeded(why),
            Failure::Swapped(why) | Failure::Io(why) => SandboxError::Other(why),
        }
    }
}

fn io_at(what: &str, rel: &[u8], err: &io::Error) -> Failure {
    let path = if rel.is_empty() { "the workspace".to_string() } else { format!("`{}`", shown(rel)) };
    Failure::Io(format!("{what} {path}: {err}"))
}

/// Why a directory couldn't be opened: swapped for something else, or an ordinary error.
fn open_at(what: &str, rel: &[u8], err: &io::Error) -> Failure {
    match io_at(what, rel, err) {
        Failure::Io(why) if err.kind() != io::ErrorKind::NotFound && vanished(err) => Failure::Swapped(why),
        failure => failure,
    }
}

// ---- The store ----

struct Store {
    workspace: PathBuf,
    dir: PathBuf,
    /// Where the store is in the workspace, should it be inside it (the user's home directory
    /// holds both): neither snapshotted nor restored over.
    inside: Option<Vec<u8>>,
    /// Prefixes every checkpoint id.
    tag: String,
    cap: u64,
    used: u64,
    blobs: HashSet<Hash>,
    taken: Vec<Snapshot>,
    /// What the last snapshot learnt: path → (metadata, hash).
    known: HashMap<Vec<u8>, (Key, Hash)>,
    /// The last checkpoint was refused for the cap: the next ones are too, without copying
    /// anything, until they could fit.
    refused: Option<Refused>,
    temp: u64,
    /// Paths a restore leaves as they are (#5).
    protected: crate::protect::Rules,
}

/// A checkpoint the cap refused.
#[derive(Debug)]
struct Refused {
    why: String,
    /// The bytes the workspace's files took then, stored or not.
    size: u64,
}

/// What a snapshot does with the contents it reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// Stores them as blobs: a checkpoint.
    Store,
    /// Only hashes them, keeping small ones in memory for a diff: how things are now.
    Peek,
}

/// One snapshot in progress.
struct Walk<'s> {
    store: &'s mut Store,
    keep: Keep,
    /// Blobs this snapshot added, removed again if it fails.
    added: Vec<(Hash, u64)>,
    peeked: HashMap<Hash, Vec<u8>>,
    known: HashMap<Vec<u8>, (Key, Hash)>,
    started: SystemTime,
    /// Files listed but not read yet, and what came of the ones before them, in order.
    unread: Vec<Unread>,
    read: Vec<Option<Node>>,
}

/// A file a snapshot still has to look at.
struct Unread {
    dir: Arc<Dir>,
    name: OsString,
    meta: Meta,
    path: Vec<u8>,
}

/// A directory's entries as the walk leaves them: files are filled in once they are read.
type Drafts = Vec<(OsString, Draft)>;

enum Draft {
    Done(Node),
    /// The nth file read.
    File(usize),
    Dir {
        mode: u32,
        entries: Drafts,
    },
}

/// What a reading thread made of a file.
enum Looked {
    /// Its node, or `None` when it vanished.
    Node(Option<Node>),
    /// Too big to be read whole.
    Big,
}

impl Store {
    fn blob_path(&self, hash: &Hash) -> PathBuf {
        let hex = hex(hash);
        self.dir.join("objects").join(&hex[..2]).join(&hex[2..])
    }

    fn id(&self, n: usize) -> CheckpointId {
        CheckpointId::new(format!("{}.{n}", self.tag))
    }

    fn find(&self, id: &CheckpointId) -> Result<&Snapshot, SandboxError> {
        id.as_str()
            .strip_prefix(&self.tag)
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|n| n.parse::<usize>().ok())
            .and_then(|n| self.taken.get(n))
            .ok_or_else(|| SandboxError::NoCheckpoint(id.clone()))
    }

    /// Reads the workspace as it is now.
    fn snapshot(&mut self, keep: Keep) -> Result<(Snapshot, HashMap<Hash, Vec<u8>>), Failure> {
        let root = Dir::open_root(&self.workspace).map_err(|err| io_at("can't open", b"", &err))?;
        let mode = root.meta().map_err(|err| io_at("can't read", b"", &err))?.mode;
        let previous = self.taken.last().map(|s| s.tree.clone());
        let mut walk = Walk {
            store: self,
            keep,
            added: Vec::new(),
            peeked: HashMap::new(),
            known: HashMap::new(),
            started: SystemTime::now(),
            unread: Vec::new(),
            read: Vec::new(),
        };
        let walked = walk.tree(&Arc::new(root), &[], 0).and_then(|entries| walk.read_batch().map(|()| entries));
        match walked {
            Ok(entries) => {
                let Walk { known, peeked, mut read, .. } = walk;
                self.known = known;
                Ok((Snapshot { mode, tree: settle(entries, previous.as_ref(), &mut read) }, peeked))
            }
            Err(failure) => {
                for (hash, size) in std::mem::take(&mut walk.added) {
                    let _ = std::fs::remove_file(walk.store.blob_path(&hash));
                    walk.store.blobs.remove(&hash);
                    walk.store.used -= size;
                }
                Err(failure)
            }
        }
    }

    fn checkpoint(&mut self) -> Result<CheckpointId, Failure> {
        if let Some(refused) = &self.refused {
            // Copying up to the cap again, only to delete it all, would cost every action
            // gigabytes. Sizes can't show which contents are stored already, so a workspace that
            // shrank a good deal is tried even when its sizes say it won't fit.
            let (size, new) = self.sizes();
            let shrank = refused.size.saturating_sub(size) >= (self.cap / 16).max(1);
            if self.used.saturating_add(new) > self.cap && !shrank {
                return Err(Failure::Cap(refused.why.clone()));
            }
        }
        let (snapshot, _) = match self.snapshot(Keep::Store) {
            Err(Failure::Cap(why)) => {
                self.refused = Some(Refused { why: why.clone(), size: self.sizes().0 });
                return Err(Failure::Cap(why));
            }
            taken => taken?,
        };
        self.refused = None;
        if let Some(last) = self.taken.last() {
            if *last == snapshot {
                return Ok(self.id(self.taken.len() - 1));
            }
        }
        self.taken.push(snapshot);
        Ok(self.id(self.taken.len() - 1))
    }

    /// The bytes of the workspace's covered files, all of them and those not known to be stored,
    /// from their metadata alone. What can't be listed counts as nothing.
    fn sizes(&self) -> (u64, u64) {
        let Ok(root) = Dir::open_root(&self.workspace) else { return (0, 0) };
        let mut sum = (0, 0);
        self.add_sizes(&root, &[], 0, &mut sum);
        sum
    }

    fn add_sizes(&self, dir: &Dir, rel: &[u8], depth: usize, sum: &mut (u64, u64)) {
        for (name, meta) in dir.list().unwrap_or_default() {
            match meta.kind {
                Kind::File => {
                    sum.0 = sum.0.saturating_add(meta.size);
                    let known = self.known.get(&child(rel, &name));
                    if !known.is_some_and(|(key, hash)| *key == meta.key && self.blobs.contains(hash)) {
                        sum.1 = sum.1.saturating_add(meta.size);
                    }
                }
                Kind::Dir if depth + 1 < MAX_DEPTH && !excluded(&name) => {
                    let path = child(rel, &name);
                    if self.inside.as_ref() == Some(&path) {
                        continue;
                    }
                    if let Ok(sub) = dir.open_dir(&name) {
                        self.add_sizes(&sub, &path, depth + 1, sum);
                    }
                }
                _ => {}
            }
        }
    }

    /// Says the store is in use (see [`ALIVE`]).
    fn alive(&self) {
        let _ = std::fs::write(self.dir.join(ALIVE), std::process::id().to_string());
    }

    fn blob(&self, hash: &Hash) -> Option<Vec<u8>> {
        std::fs::read(self.blob_path(hash)).ok()
    }

    /// What changed from `before` to `after`; `peeked` holds contents of `after` not stored.
    fn diff(&self, before: &Snapshot, after: &Snapshot, peeked: &HashMap<Hash, Vec<u8>>) -> WorkspaceDiff {
        let mut changes = Vec::new();
        let mut budget = DIFFS_CAP;
        let content = |hash: &Hash, size: u64| -> Option<Vec<u8>> {
            if size > PEEK_CAP {
                return None;
            }
            peeked.get(hash).cloned().or_else(|| self.blob(hash))
        };
        compare(&before.tree, &after.tree, &[], &mut |path, b, a| {
            let mut diff = None;
            if let (Some(Node::File { hash: h0, size: s0, .. }), Some(Node::File { hash: h1, size: s1, .. })) = (b, a) {
                if h0 != h1 && budget > 0 {
                    if let (Some(old), Some(new)) = (content(h0, *s0), content(h1, *s1)) {
                        if !old.contains(&0) && !new.contains(&0) {
                            let text = crate::patch::unified(&shown(path), &old, &new);
                            budget = budget.saturating_sub(text.len());
                            diff = Some(text);
                        }
                    }
                }
            }
            changes.push(FileChange { path: shown(path), before: b.map(Node::state), after: a.map(Node::state), diff });
        });
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        let mut left = BTreeSet::new();
        not_covered(&before.tree, None, &[], &mut left);
        not_covered(&after.tree, Some(&before.tree), &[], &mut left);
        WorkspaceDiff { changes, not_covered: left.into_iter().collect() }
    }

    /// How things are now, what changed since `target`, and the git worktrees that a restore of
    /// it would leave alone, already taken out of the changes.
    fn since(&mut self, target: &Snapshot) -> Result<(Snapshot, WorkspaceDiff, Worktrees), Failure> {
        let (now, peeked) = self.snapshot(Keep::Peek)?;
        let mut diff = self.diff(target, &now, &peeked);
        let root = Dir::open_root(&self.workspace).map_err(|err| io_at("can't open", b"", &err))?;
        let worktrees = Worktrees::read(&root, &target.tree);
        worktrees.leave(&mut diff);
        Ok((now, diff, worktrees))
    }

    fn restore(&mut self, id: &CheckpointId) -> Result<WorkspaceDiff, SandboxError> {
        let target = self.find(id)?.clone();
        let (now, mut undone, worktrees) = self.since(&target)?;
        // Every blob it needs must still be there before anything is touched.
        let mut missing = !self.dir.join("objects").is_dir();
        compare(&target.tree, &now.tree, &[], &mut |_, before, _| {
            if let Some(Node::File { hash, .. }) = before {
                missing |= !self.blob_path(hash).is_file();
            }
        });
        if missing {
            return Err(SandboxError::NoCheckpoint(id.clone()));
        }
        // The workspace may fit again.
        self.refused = None;
        // Protected paths are left as they are, and the undo says so (#5).
        if !self.protected.is_empty() {
            let mut left = Vec::new();
            undone.changes.retain(|change| match self.protected.covering(&change.path) {
                Some(rule) => {
                    left.push(format!("{rule} (protected by the project policy)"));
                    false
                }
                None => true,
            });
            say_left(&mut undone, left);
            if self.protected.covering("").is_some() {
                return Ok(undone);
            }
        }
        let root = Dir::open_root(&self.workspace).map_err(|err| io_at("can't open", b"", &err))?;
        // Owner rights while working; the recorded mode at the end.
        root.set_mode(target.mode | 0o700).map_err(|err| io_at("can't change", b"", &err))?;
        let mut undo = Undo::new(self.protected.clone(), worktrees, self.inside.clone());
        let result = undo
            .keep_packed_branches(&root, &target.tree, &now.tree)
            .and_then(|()| self.restore_dir(&mut undo, &root, &target.tree, Some(&now.tree), &[], 0));
        root.set_mode(target.mode).map_err(|err| io_at("can't change", b"", &err))?;
        result.map_err(|failure| {
            let (Failure::Cap(why) | Failure::Swapped(why) | Failure::Io(why)) = failure;
            SandboxError::Other(format!("the restore stopped partway, so the workspace is partly restored: {why}"))
        })?;
        if !undo.failed.is_empty() {
            let more = undo.failed.len().saturating_sub(FAILURES_SHOWN);
            undo.failed.truncate(FAILURES_SHOWN);
            let more = if more > 0 { format!("; and {more} more") } else { String::new() };
            return Err(SandboxError::Other(format!(
                "the workspace is partly restored, everything but this: {}{more}",
                undo.failed.join("; ")
            )));
        }
        undone.changes.retain(|change| !undo.kept.contains(&change.path));
        say_left(&mut undone, undo.left);
        Ok(undone)
    }

    /// Puts `dir` back as `target`. What fails is noted in `undo` and the rest goes on; an `Err`
    /// is a directory swapped for something else meanwhile, which stops the restore.
    fn restore_dir(
        &mut self,
        undo: &mut Undo,
        dir: &Dir,
        target: &Tree,
        now: Option<&Tree>,
        rel: &[u8],
        depth: usize,
    ) -> Result<(), Failure> {
        let Some(entries) = undo.attempt(dir.list().map_err(|err| io_at("can't list", rel, &err)))? else {
            return Ok(());
        };
        // What shouldn't be here goes: not in the checkpoint, or not the same kind of thing.
        let mut blocked = HashSet::new();
        for (name, meta) in entries {
            let path = child(rel, &name);
            let node = target.get(&name);
            if undo.leaves(&path)
                || node.is_some_and(|node| matches!(node, Node::InUse { .. }) || node.kind() == meta.kind)
            {
                continue;
            }
            let removed = if node.is_none() && undo.stays(&path, &name, meta.kind) {
                Removed::Kept
            } else {
                undo.remove(dir, &name, &meta, &path, depth)?
            };
            if node.is_some() && removed != Removed::Gone {
                if removed == Removed::Kept {
                    undo.failed.push(format!(
                        "can't put back `{}`: the directory in its place holds what a restore leaves alone",
                        shown(&path)
                    ));
                }
                blocked.insert(name);
            }
        }
        for (name, node) in target {
            let path = child(rel, name);
            if undo.leaves(&path) || blocked.contains(name) {
                continue;
            }
            let was = now.and_then(|now| now.get(name));
            match node {
                Node::Dir { mode, tree } => {
                    let opened = open_or_make(dir, name, &path).and_then(|sub| {
                        sub.set_mode(0o700).map_err(|err| io_at("can't change", &path, &err))?;
                        Ok(sub)
                    });
                    let Some(sub) = undo.attempt(opened)? else { continue };
                    let was = match was {
                        Some(Node::Dir { tree, .. }) => Some(tree.as_ref()),
                        _ => None,
                    };
                    let filled = self.restore_dir(undo, &sub, tree, was, &path, depth + 1);
                    // Also when it stopped: the directory must not stay open to its owner only.
                    undo.attempt(sub.set_mode(*mode).map_err(|err| io_at("can't change", &path, &err)))?;
                    filled?;
                }
                Node::Special | Node::InUse { .. } | Node::Unreadable { .. } => {}
                Node::Skipped { mode } => {
                    if !matches!(was, Some(Node::Skipped { .. })) {
                        if let Ok(sub) = open_or_make(dir, name, &path) {
                            let _ = sub.set_mode(*mode);
                        }
                    }
                }
                Node::File { hash, mode, .. } => {
                    // One in use is left as it is: replacing it would fail.
                    if was != Some(node) && !matches!(was, Some(Node::InUse { .. })) {
                        let written = self.write_file(dir, name, hash, *mode, &path);
                        undo.attempt(written)?;
                    }
                }
                Node::Symlink { target, dir: to_dir } => {
                    if was != Some(node) {
                        let linked = self.write_link(undo, dir, name, target, *to_dir, &path);
                        undo.attempt(linked)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Makes a link under a new name beside `name`, then puts it in `name`'s place.
    fn write_link(
        &mut self,
        undo: &mut Undo,
        dir: &Dir,
        name: &OsStr,
        target: &[u8],
        to_dir: bool,
        path: &[u8],
    ) -> Result<(), Failure> {
        let (temp, ()) = match self.fresh(|temp| dir.symlink(target, to_dir, temp)) {
            Err(err) if sys::needs_privilege(&err) => {
                undo.kept.insert(shown(path));
                undo.left.push(format!("{} (a link: making one needs Windows' Developer Mode)", shown(path)));
                return Ok(());
            }
            made => made.map_err(|err| io_at("can't make the link", path, &err))?,
        };
        if let Err(err) = dir.replace_link(&temp, name) {
            let _ = dir.remove(&temp, false);
            return Err(io_at("can't put back", path, &err));
        }
        Ok(())
    }

    /// Writes a stored blob as a new file beside `name`, then renames it over `name`.
    fn write_file(&mut self, dir: &Dir, name: &OsStr, hash: &Hash, mode: u32, path: &[u8]) -> Result<(), Failure> {
        let mut source = std::fs::File::open(self.blob_path(hash))
            .map_err(|err| io_at("the store lost the contents of", path, &err))?;
        let (temp, mut file) = self.fresh(|temp| dir.create(temp)).map_err(|err| io_at("can't write", path, &err))?;
        let written = io::copy(&mut source, &mut file)
            .and_then(|_| file.flush())
            .and_then(|()| sys::set_file_mode(&file, mode))
            .and_then(|()| {
                drop(file);
                dir.rename(&temp, name)
            });
        if let Err(err) = written {
            let _ = dir.remove(&temp, false);
            return Err(io_at("can't put back", path, &err));
        }
        Ok(())
    }

    /// Makes something under a new temporary name beside its target. A name that is taken
    /// (the agent may have put a file there) is skipped for the next.
    fn fresh<T>(&mut self, mut make: impl FnMut(&OsStr) -> io::Result<T>) -> io::Result<(OsString, T)> {
        let mut tries = 0;
        loop {
            self.temp += 1;
            let name = OsString::from(format!(".breacher-restore-{}-{}", std::process::id(), self.temp));
            match make(&name) {
                Ok(made) => return Ok((name, made)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists && tries < 16 => tries += 1,
                Err(err) => return Err(err),
            }
        }
    }
}

/// The workspace-relative path of the store at `dir`, if it is in `workspace`.
fn inside(workspace: &Path, dir: &Path) -> Option<Vec<u8>> {
    let (workspace, dir) = (workspace.canonicalize().ok()?, dir.canonicalize().ok()?);
    Some(dir.strip_prefix(workspace).ok()?.iter().fold(Vec::new(), |path, name| child(&path, name)))
}

fn open_or_make(dir: &Dir, name: &OsStr, path: &[u8]) -> Result<Dir, Failure> {
    match dir.open_dir(name) {
        Ok(sub) => Ok(sub),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            dir.make_dir(name).map_err(|err| match io_at("can't make", path, &err) {
                // Made by something else just now.
                Failure::Io(why) if err.kind() == io::ErrorKind::AlreadyExists => Failure::Swapped(why),
                failure => failure,
            })?;
            dir.open_dir(name).map_err(|err| open_at("can't open", path, &err))
        }
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            dir.unlock(name).map_err(|err| open_at("can't open", path, &err))?;
            dir.open_dir(name).map_err(|err| open_at("can't open", path, &err))
        }
        // A link (or anything else) where a directory should be, put there since the entries
        // were listed: stop rather than follow it.
        Err(err) => Err(open_at("can't open", path, &err)),
    }
}

/// Adds `left` to what an undo says it left as it was.
fn say_left(undone: &mut WorkspaceDiff, left: Vec<String>) {
    undone.not_covered.extend(left);
    undone.not_covered.sort();
    undone.not_covered.dedup();
}

/// One restore in progress: what it must leave, and what became of it.
struct Undo {
    protected: crate::protect::Rules,
    worktrees: Worktrees,
    /// [`Store::inside`].
    store: Option<Vec<u8>>,
    /// What couldn't be removed or put back, in words.
    failed: Vec<String>,
    /// Changed paths that stay as they are after all: directories made since that hold something
    /// left alone, and links that can't be made.
    kept: HashSet<String>,
    /// What else to say was left as it is.
    left: Vec<String>,
    /// Numbers the names of trees moved up.
    moved: u64,
}

/// What became of an entry to remove, the worst last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Removed {
    Gone,
    /// It is, or holds, something a restore leaves alone.
    Kept,
    /// It couldn't be removed, or not all of it ([`Undo::failed`] says why).
    Failed,
}

/// A tree being removed from `top`.
struct Removal<'d> {
    top: &'d Dir,
    /// Trees moved up into `top`, to remove next.
    rounds: Vec<OsString>,
    /// Whether paths are still followed, so what must be left is recognised. Past [`MAX_DEPTH`]
    /// a snapshot sees nothing, and neither does this.
    covered: bool,
}

impl Undo {
    fn new(protected: crate::protect::Rules, worktrees: Worktrees, store: Option<Vec<u8>>) -> Self {
        Self { protected, worktrees, store, failed: Vec::new(), kept: HashSet::new(), left: Vec::new(), moved: 0 }
    }

    /// Notes an ordinary failure and gives `None`, so the rest goes on.
    fn attempt<T>(&mut self, result: Result<T, Failure>) -> Result<Option<T>, Failure> {
        match result {
            Ok(done) => Ok(Some(done)),
            Err(Failure::Io(why)) => {
                self.failed.push(why);
                Ok(None)
            }
            Err(failure) => Err(failure),
        }
    }

    /// Whether the restore must not touch `path` at all.
    fn leaves(&self, path: &[u8]) -> bool {
        self.store.as_deref() == Some(path)
            || self.worktrees.own(path)
            || !self.protected.is_empty() && self.protected.covering(&String::from_utf8_lossy(path)).is_some()
    }

    /// Gives each worktree branch that is only in `.git/packed-refs` a file of its own, before that
    /// file goes back to what it held at the checkpoint: git packs branches by itself (an automatic
    /// `gc`), and the branch would be lost, or lose the commits made since.
    fn keep_packed_branches(&mut self, root: &Dir, target: &Tree, now: &Tree) -> Result<(), Failure> {
        let path = b".git/packed-refs";
        let is = packed_refs(now);
        // One that stays as it is still holds them.
        if self.worktrees.branches.is_empty()
            || is == packed_refs(target)
            || matches!(is, None | Some(Node::InUse { .. }))
            || self.leaves(path)
        {
            return Ok(());
        }
        let read = root
            .open_dir(OsStr::new(".git"))
            .and_then(|git| Ok((git.open_file(OsStr::new("packed-refs"))?.0, git)))
            .and_then(|(file, git)| Ok((self.worktrees.packed(file)?, git)))
            .map_err(|err| io_at("can't look for the branches of git worktrees in", path, &err));
        let Some((packed, git)) = self.attempt(read)? else { return Ok(()) };
        for (branch, commit) in packed {
            match write_branch(&git, &branch, &commit) {
                // With the commit, so that it can be made again.
                Err(Failure::Io(why)) => self.failed.push(format!("{why} (a git worktree's branch, at {commit})")),
                written => written?,
            }
        }
        Ok(())
    }

    /// Whether an entry that isn't in the checkpoint stays: left out of checkpoints, so its
    /// contents couldn't be put back, or something a git worktree needs.
    fn stays(&self, path: &[u8], name: &OsStr, kind: Kind) -> bool {
        kind == Kind::Dir && excluded(name) || self.worktrees.need(path)
    }

    /// Removes an entry, and everything in it for a directory but what must be left, without
    /// following anything, at any depth: a directory past [`MAX_DEPTH`] is moved up beside the
    /// tree (under a new name in `dir`) and removed in a later round, so neither the recursion
    /// nor the descriptors held grow with the tree's depth, and every directory is still opened
    /// about once.
    fn remove(&mut self, dir: &Dir, name: &OsStr, meta: &Meta, path: &[u8], depth: usize) -> Result<Removed, Failure> {
        if meta.kind != Kind::Dir {
            return Ok(self.unlink(dir, name, false, path));
        }
        let mut at = Removal { top: dir, rounds: Vec::new(), covered: true };
        let mut removed = self.remove_dir(&mut at, dir, name, meta.mode, path, MAX_DEPTH.saturating_sub(depth))?;
        at.covered = false;
        while let Some(next) = at.rounds.pop() {
            removed = removed.max(self.remove_dir(&mut at, dir, &next, 0o700, path, REMOVE_DEPTH)?);
        }
        Ok(removed)
    }

    /// Removes one name: anything but a directory, or an empty one.
    fn unlink(&mut self, dir: &Dir, name: &OsStr, is_dir: bool, path: &[u8]) -> Removed {
        match dir.remove(name, is_dir) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => self.cannot_remove(path, &err),
            _ => Removed::Gone,
        }
    }

    fn cannot_remove(&mut self, path: &[u8], err: &io::Error) -> Removed {
        self.failed.push(format!("can't remove `{}`: {err}", shown(path)));
        Removed::Failed
    }

    /// Removes the directory `name` in `parent` with everything in it, going `levels` deep at
    /// most; see [`Undo::remove`].
    fn remove_dir(
        &mut self,
        at: &mut Removal,
        parent: &Dir,
        name: &OsStr,
        mode: u32,
        path: &[u8],
        levels: usize,
    ) -> Result<Removed, Failure> {
        let opened = match parent.open_dir(name) {
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                parent.unlock(name).and_then(|()| parent.open_dir(name))
            }
            opened => opened,
        };
        let sub = match opened {
            Ok(sub) => sub,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Removed::Gone),
            Err(err) => match open_at("can't remove", path, &err) {
                Failure::Swapped(why) => return Err(Failure::Swapped(why)),
                _ => return Ok(self.cannot_remove(path, &err)),
            },
        };
        let entries = match sub.set_mode(0o700).and_then(|()| sub.list()) {
            Ok(entries) => entries,
            Err(err) => return Ok(self.cannot_remove(path, &err)),
        };
        let mut removed = Removed::Gone;
        for (inner, meta) in entries {
            let below = if at.covered { child(path, &inner) } else { path.to_vec() };
            removed = removed.max(if at.covered && (self.leaves(&below) || self.stays(&below, &inner, meta.kind)) {
                Removed::Kept
            } else if meta.kind != Kind::Dir {
                self.unlink(&sub, &inner, false, &below)
            } else if levels > 1 {
                self.remove_dir(at, &sub, &inner, meta.mode, &below, levels - 1)?
            } else {
                self.move_up(at, &sub, &inner, &below)
            });
        }
        if removed == Removed::Gone {
            return Ok(self.unlink(parent, name, true, path));
        }
        let _ = sub.set_mode(mode);
        if removed == Removed::Kept {
            self.kept.insert(shown(path));
        }
        Ok(removed)
    }

    /// Too deep to hold on to: up beside the tree, for the next round.
    fn move_up(&mut self, at: &mut Removal, sub: &Dir, inner: &OsStr, path: &[u8]) -> Removed {
        let moved = loop {
            self.moved += 1;
            let name = OsString::from(format!(".breacher-remove-{}-{}", std::process::id(), self.moved));
            match at.top.has(&name) {
                Ok(true) => {}
                Ok(false) => break sub.rename_into(inner, at.top, &name).map(|()| name),
                Err(err) => break Err(err),
            }
        };
        match moved {
            Ok(name) => {
                at.rounds.push(name);
                Removed::Gone
            }
            Err(err) => self.cannot_remove(path, &err),
        }
    }
}

/// The git worktrees of the workspace's own repository. Their files are elsewhere, being worked
/// on by another agent or tab, but their records, branches and commits are in this `.git`: a
/// restore that took those back would lose that work, so it leaves them as they are.
#[derive(Debug, Default)]
struct Worktrees {
    /// Their records and branches, workspace-relative.
    paths: Vec<Vec<u8>>,
    names: Vec<String>,
    /// Their branches (`refs/heads/…`), those with a name that is safe to write to.
    branches: Vec<String>,
}

impl Worktrees {
    /// The worktrees `.git` has records of now. The workspace is the agent's, so nothing is
    /// followed, and what a record says is only compared with paths, or checked ([`safe_ref`]).
    fn read(root: &Dir, target: &Tree) -> Self {
        let mut found = Self::default();
        let Ok(records) = root.open_dir(OsStr::new(".git")).and_then(|git| git.open_dir(OsStr::new("worktrees")))
        else {
            return found;
        };
        for (name, meta) in records.list().unwrap_or_default() {
            if meta.kind != Kind::Dir {
                continue;
            }
            let mut head = String::new();
            if let Ok((file, _)) = records.open_dir(&name).and_then(|record| record.open_file(OsStr::new("HEAD"))) {
                let _ = file.take(4096).read_to_string(&mut head);
            }
            if let Some(branch) = head.trim_end().strip_prefix("ref: ").filter(|r| r.starts_with("refs/heads/")) {
                found.paths.push(format!(".git/{branch}").into_bytes());
                found.paths.push(format!(".git/logs/{branch}").into_bytes());
                if safe_ref(branch) {
                    found.branches.push(branch.to_string());
                }
            }
            found.names.push(name.to_string_lossy().into_owned());
            found.paths.push(child(b".git/worktrees", &name));
        }
        if !found.paths.is_empty() && !matches!(target.get(OsStr::new(".git")), Some(Node::Dir { .. })) {
            // The whole repository was made since: worktrees are nothing without it.
            found.paths = vec![b".git".to_vec()];
        }
        found
    }

    /// Their branches that `file`, a `packed-refs`, holds, each with its commit.
    fn packed(&self, file: std::fs::File) -> io::Result<Vec<(String, String)>> {
        let mut found = Vec::new();
        for line in io::BufReader::new(file).split(b'\n') {
            let line = line?;
            let Some((commit, name)) = std::str::from_utf8(&line).ok().and_then(|line| line.split_once(' ')) else {
                continue;
            };
            let is_commit = commit.len() >= 40 && commit.bytes().all(|b| b.is_ascii_hexdigit());
            if is_commit && self.branches.iter().any(|branch| branch == name) {
                found.push((name.to_string(), commit.to_string()));
            }
        }
        Ok(found)
    }

    /// Whether `path` is one of their records or branches.
    fn own(&self, path: &[u8]) -> bool {
        self.paths.iter().any(|own| within(own, path))
    }

    /// Whether `path`, made since the checkpoint, may hold their commits. Objects are named by
    /// their contents, so ones nothing needs do no harm; git clears them away itself.
    fn need(&self, path: &[u8]) -> bool {
        !self.paths.is_empty() && within(b".git/objects", path)
    }

    /// Takes what a restore will leave of them out of `diff`, and says so.
    fn leave(&self, diff: &mut WorkspaceDiff) {
        let before = diff.changes.len();
        diff.changes.retain(|change| {
            let path = change.path.as_bytes();
            let added = change.before.is_none();
            let holds = added && self.paths.iter().any(|own| within(path, own));
            !(self.own(path) || holds || added && self.need(path))
        });
        if diff.changes.len() != before {
            let say = |name| format!(".git/worktrees/{name}/ (a git worktree, with its branch and commits)");
            say_left(diff, self.names.iter().map(say).collect());
        }
    }
}

/// What a snapshot has at `.git/packed-refs`.
fn packed_refs(tree: &Tree) -> Option<&Node> {
    match tree.get(OsStr::new(".git")) {
        Some(Node::Dir { tree, .. }) => tree.get(OsStr::new("packed-refs")),
        _ => None,
    }
}

/// Whether a ref's name, which the agent may have written, is a path that stays where it starts:
/// stricter than git, so a branch it refuses is only not recognised.
fn safe_ref(name: &str) -> bool {
    name.split('/').all(|part| {
        !part.is_empty()
            && !part.starts_with('.')
            && !part.ends_with('.')
            && !part.contains(|c: char| c.is_control() || r#"\:*?"<>|~^[ "#.contains(c))
    })
}

/// Writes the ref `branch` ([`safe_ref`]) in `git`, unless it has a file already: that is newer
/// than what is packed.
fn write_branch(git: &Dir, branch: &str, commit: &str) -> Result<(), Failure> {
    let (mut path, mut inner) = (b".git".to_vec(), None);
    let mut parts = branch.split('/').map(OsStr::new).peekable();
    while let Some(name) = parts.next() {
        let dir = inner.as_ref().unwrap_or(git);
        path = child(&path, name);
        let cannot = |err: &io::Error| io_at("can't keep", &path, err);
        if parts.peek().is_some() {
            let made = !dir.has(name).map_err(|err| cannot(&err))?;
            let sub = open_or_make(dir, name, &path)?;
            if made {
                sub.set_mode(0o755).map_err(|err| cannot(&err))?;
            }
            inner = Some(sub);
            continue;
        }
        let mut file = match dir.create(name) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
            made => made.map_err(|err| cannot(&err))?,
        };
        let written = file.write_all(format!("{commit}\n").as_bytes()).and_then(|()| sys::set_file_mode(&file, 0o644));
        if let Err(err) = written {
            drop(file);
            let _ = dir.remove(name, false);
            return Err(cannot(&err));
        }
    }
    Ok(())
}

/// Whether `path` is `dir` or below it.
fn within(dir: &[u8], path: &[u8]) -> bool {
    path.strip_prefix(dir).is_some_and(|rest| rest.first().is_none_or(|first| *first == b'/'))
}

/// What checkpoints leave out in `tree`, for the user. With the checkpoint's `before`, only what
/// restoring that leaves as it is: a special file made since goes, for one.
fn not_covered(tree: &Tree, before: Option<&Tree>, rel: &[u8], out: &mut BTreeSet<String>) {
    for (name, node) in tree {
        let was = before.map(|before| before.get(name));
        match node {
            Node::Dir { tree, .. } => {
                let empty = Tree::new();
                let was = was.map(|was| match was {
                    Some(Node::Dir { tree, .. }) => tree.as_ref(),
                    _ => &empty,
                });
                not_covered(tree, was, &child(rel, name), out);
            }
            Node::Skipped { .. } => {
                out.insert(format!("{}/", shown(&child(rel, name))));
            }
            Node::Special if matches!(was, None | Some(Some(Node::Special))) => {
                out.insert(format!("{} (a special file)", shown(&child(rel, name))));
            }
            Node::InUse { .. } if matches!(was, None | Some(Some(Node::File { .. } | Node::InUse { .. }))) => {
                out.insert(format!("{} ({IN_USE})", shown(&child(rel, name))));
            }
            _ => {}
        }
    }
}

/// Calls `change` for every path that differs between `before` and `after`, with what was
/// there on each side; a directory added or removed comes with everything in it. What a restore
/// leaves as it is ([`not_covered`]) is no change.
fn compare(before: &Tree, after: &Tree, rel: &[u8], change: &mut impl FnMut(&[u8], Option<&Node>, Option<&Node>)) {
    let names: BTreeSet<&OsString> = before.keys().chain(after.keys()).collect();
    for name in names {
        let (b, a) = (before.get(name), after.get(name));
        if b == a {
            continue;
        }
        // A special file can't be put back, so what took its place was only added.
        let b = b.filter(|b| !matches!(b, Node::Special));
        match (b, a) {
            (None, None | Some(Node::Skipped { .. }))
            | (Some(Node::InUse { .. }), _)
            | (Some(Node::File { .. }), Some(Node::InUse { .. })) => continue,
            _ => {}
        }
        let path = child(rel, name);
        match (b, a) {
            (Some(Node::Dir { mode: m0, tree: t0 }), Some(Node::Dir { mode: m1, tree: t1 })) => {
                if m0 != m1 {
                    change(&path, b, a);
                }
                compare(t0, t1, &path, change);
            }
            _ => {
                change(&path, b, a);
                let empty = Tree::new();
                match (b, a) {
                    (Some(Node::Dir { tree, .. }), _) => compare(tree, &empty, &path, change),
                    (_, Some(Node::Dir { tree, .. })) => compare(&empty, tree, &path, change),
                    _ => {}
                }
            }
        }
    }
}

/// Fills in the files read, and shares unchanged directories with the checkpoint before.
fn settle(entries: Drafts, previous: Option<&Arc<Tree>>, read: &mut [Option<Node>]) -> Arc<Tree> {
    let mut tree = Tree::new();
    for (name, draft) in entries {
        let node = match draft {
            Draft::Done(node) => node,
            Draft::File(n) => match read.get_mut(n).and_then(Option::take) {
                Some(node) => node,
                None => continue,
            },
            Draft::Dir { mode, entries } => {
                let before = previous.and_then(|previous| match previous.get(&name) {
                    Some(Node::Dir { tree, .. }) => Some(tree),
                    _ => None,
                });
                Node::Dir { mode, tree: settle(entries, before, read) }
            }
        };
        tree.insert(name, node);
    }
    match previous {
        Some(previous) if **previous == tree => previous.clone(),
        _ => Arc::new(tree),
    }
}

impl Walk<'_> {
    fn tree(&mut self, dir: &Arc<Dir>, rel: &[u8], depth: usize) -> Result<Drafts, Failure> {
        let entries = dir.list().map_err(|err| io_at("can't list", rel, &err))?;
        let mut drafts = Vec::with_capacity(entries.len());
        for (name, meta) in entries {
            let path = child(rel, &name);
            let draft = match meta.kind {
                Kind::Dir if excluded(&name) => Draft::Done(Node::Skipped { mode: meta.mode }),
                Kind::Dir => {
                    if self.store.inside.as_ref() == Some(&path) {
                        continue;
                    }
                    let unreadable = Draft::Done(Node::Unreadable { kind: Kind::Dir, mode: meta.mode, size: 0 });
                    if depth + 1 >= MAX_DEPTH {
                        if self.keep == Keep::Store {
                            return Err(Failure::Io(format!(
                                "the workspace is nested more than {MAX_DEPTH} directories deep at `{}`, so no \
                                 checkpoint can be taken until that tree is gone",
                                shown(&path)
                            )));
                        }
                        unreadable
                    } else {
                        match dir.open_dir(&name) {
                            Ok(sub) => {
                                Draft::Dir { mode: meta.mode, entries: self.tree(&Arc::new(sub), &path, depth + 1)? }
                            }
                            // Gone or replaced since it was listed.
                            Err(err) if vanished(&err) => continue,
                            Err(err) if self.unreadable(&err) => unreadable,
                            Err(err) => return Err(io_at("can't open", &path, &err)),
                        }
                    }
                }
                Kind::File => match self.unchanged(&path, &meta).filter(|_| sys::LISTED_EXACTLY) {
                    Some(node) => Draft::Done(node),
                    None => {
                        let n = self.read.len() + self.unread.len();
                        self.unread.push(Unread { dir: dir.clone(), name: name.clone(), meta, path });
                        if self.unread.len() >= sys::BATCH {
                            self.read_batch()?;
                        }
                        Draft::File(n)
                    }
                },
                Kind::Symlink => match dir.read_link(&name) {
                    Ok((target, dir)) => Draft::Done(Node::Symlink { target, dir }),
                    Err(err) if vanished(&err) => continue,
                    Err(err) => return Err(io_at("can't read the link", &path, &err)),
                },
                Kind::Other => Draft::Done(Node::Special),
            };
            drafts.push((name, draft));
        }
        Ok(drafts)
    }

    /// A file's node from what the last snapshot learnt, when its metadata is the same.
    fn unchanged(&mut self, path: &[u8], meta: &Meta) -> Option<Node> {
        let (key, hash) = self.store.known.get(path).copied()?;
        // A checkpoint needs the contents stored, and so does the text diff of a small file.
        let enough = self.store.blobs.contains(&hash) || self.keep == Keep::Peek && meta.size > PEEK_CAP;
        if key != meta.key || !enough || racy(&meta.key, self.started) {
            return None;
        }
        self.known.insert(path.to_vec(), (key, hash));
        Some(Node::File { hash, size: meta.size, mode: meta.mode })
    }

    /// Reads the files listed so far, on a few threads; the big ones after them, here.
    fn read_batch(&mut self) -> Result<(), Failure> {
        let batch = std::mem::take(&mut self.unread);
        let readers = batch.len().div_ceil(4).min(READERS);
        let (next, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
        let looked = Mutex::new(Vec::with_capacity(batch.len()));
        let walk = Mutex::new(&mut *self);
        let work = || {
            while !stop.load(Ordering::Relaxed) {
                let n = next.fetch_add(1, Ordering::Relaxed);
                let Some(file) = batch.get(n) else { break };
                let what = look(&walk, file);
                stop.fetch_or(what.is_err(), Ordering::Relaxed);
                looked.lock().unwrap_or_else(PoisonError::into_inner).push((n, what));
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..readers {
                // One that can't be started leaves more to the others.
                let _ = std::thread::Builder::new().spawn_scoped(scope, work);
            }
            work();
        });
        let mut looked = looked.into_inner().unwrap_or_else(PoisonError::into_inner);
        looked.sort_unstable_by_key(|(n, _)| *n);
        // Any failure ends the snapshot, so past this every file was looked at.
        let looked = looked.into_iter().map(|(_, what)| what).collect::<Result<Vec<_>, _>>()?;
        for (file, what) in batch.iter().zip(looked) {
            let node = match what {
                Looked::Node(node) => node,
                Looked::Big => self.big_file(&file.dir, &file.name, file.meta, &file.path)?,
            };
            self.read.push(node);
        }
        Ok(())
    }

    /// What a file that couldn't be opened or read becomes: `None` when it vanished.
    fn not_read(&self, err: &io::Error, meta: &Meta, path: &[u8]) -> Result<Option<Node>, Failure> {
        if vanished(err) {
            Ok(None)
        } else if sys::in_use(err) {
            Ok(Some(Node::InUse { mode: meta.mode, size: meta.size }))
        } else if self.unreadable(err) {
            Ok(Some(Node::Unreadable { kind: Kind::File, mode: meta.mode, size: meta.size }))
        } else {
            Err(io_at("can't read", path, err))
        }
    }

    fn too_big(&self, size: u64) -> bool {
        match self.keep {
            Keep::Store => self.store.used.saturating_add(size) > self.store.cap,
            Keep::Peek => size > self.store.cap,
        }
    }

    /// Reads a file of any size, copying it into the store as it goes for a checkpoint.
    fn big_file(&mut self, dir: &Dir, name: &OsStr, meta: Meta, path: &[u8]) -> Result<Option<Node>, Failure> {
        // The cap is checked before anything is read: a sparse file costs a command nothing,
        // and its every byte would otherwise be copied before being refused.
        if self.too_big(meta.size) {
            return match self.keep {
                Keep::Store => Err(self.full(path)),
                Keep::Peek => Ok(Some(Node::Unreadable { kind: Kind::File, mode: meta.mode, size: meta.size })),
            };
        }
        match dir.open_file(name) {
            Ok((file, opened)) => self.copy(file, opened, path),
            Err(err) => self.not_read(&err, &meta, path),
        }
    }

    fn copy(&mut self, mut file: impl Read, opened: Meta, path: &[u8]) -> Result<Option<Node>, Failure> {
        let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
        let mut temp = match self.keep {
            Keep::Store => Some(self.temp_blob().map_err(|err| io_at("the store can't take", path, &err))?),
            Keep::Peek => None,
        };
        let mut size = 0u64;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return self.not_read(&err, &opened, path),
            };
            size += n as u64;
            // It may grow while it is read.
            if self.too_big(size) {
                return match self.keep {
                    Keep::Store => Err(self.full(path)),
                    Keep::Peek => Ok(Some(Node::Unreadable { kind: Kind::File, mode: opened.mode, size })),
                };
            }
            sha2::Digest::update(&mut hasher, &buf[..n]);
            if let Some(temp) = temp.as_mut() {
                temp.write_all(&buf[..n]).map_err(|err| io_at("the store can't take", path, &err))?;
            }
        }
        let hash: Hash = sha2::Digest::finalize(hasher).into();
        if let Some(temp) = temp {
            if let Some(blob) = self.claim(hash, size, path)? {
                temp.keep_as(&blob).map_err(|err| io_at("the store can't take", path, &err))?;
            }
        }
        Ok(Some(self.learnt(hash, size, &opened, path)))
    }

    /// The node of a file just read, remembered for the next snapshot.
    fn learnt(&mut self, hash: Hash, size: u64, opened: &Meta, path: &[u8]) -> Node {
        if !racy(&opened.key, self.started) {
            self.known.insert(path.to_vec(), (opened.key, hash));
        }
        Node::File { hash, size, mode: opened.mode }
    }

    /// Makes room for contents of `size` bytes, and says where to write them; `None` when they
    /// are stored already. A snapshot that fails takes it back.
    fn claim(&mut self, hash: Hash, size: u64, path: &[u8]) -> Result<Option<PathBuf>, Failure> {
        if self.store.blobs.contains(&hash) {
            return Ok(None);
        }
        if self.too_big(size) {
            return Err(self.full(path));
        }
        self.store.blobs.insert(hash);
        self.store.used += size;
        self.added.push((hash, size));
        Ok(Some(self.store.blob_path(&hash)))
    }

    fn full(&self, path: &[u8]) -> Failure {
        Failure::Cap(format!(
            "the checkpoint store for this session is full ({} MiB): `{}` and what came before it don't fit",
            self.store.cap / (1024 * 1024),
            shown(path)
        ))
    }

    /// Whether `err` means an entry can't be read, and this snapshot only looks (a checkpoint
    /// must read everything, or fail).
    fn unreadable(&self, err: &io::Error) -> bool {
        self.keep == Keep::Peek && err.kind() == io::ErrorKind::PermissionDenied
    }

    fn temp_blob(&mut self) -> io::Result<Temp> {
        self.store.temp += 1;
        let path = self.store.dir.join("tmp").join(self.store.temp.to_string());
        let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
        Ok(Temp { path, file: Some(file) })
    }
}

/// Looks at one file, on a reading thread: unchanged, or read whole and stored. `walk` is held
/// only between the slow parts.
fn look(walk: &Mutex<&mut Walk>, file: &Unread) -> Result<Looked, Failure> {
    let hold = || walk.lock().unwrap_or_else(PoisonError::into_inner);
    let Unread { dir, name, path, .. } = file;
    let mut meta = file.meta;
    if !sys::LISTED_EXACTLY && hold().store.known.contains_key(path) {
        meta = match dir.meta_of(name) {
            Ok(meta) => meta,
            Err(err) => return hold().not_read(&err, &meta, path).map(Looked::Node),
        };
        if let Some(node) = hold().unchanged(path, &meta) {
            return Ok(Looked::Node(Some(node)));
        }
    }
    if meta.size > SMALL {
        return Ok(Looked::Big);
    }
    let mut contents = Vec::with_capacity(meta.size as usize + 1);
    let opened = match dir.open_file(name) {
        // One byte more, to see that it grew.
        Ok((file, opened)) => file.take(SMALL + 1).read_to_end(&mut contents).map(|_| opened),
        Err(err) => Err(err),
    };
    let opened = match opened {
        Ok(opened) => opened,
        Err(err) => return hold().not_read(&err, &meta, path).map(Looked::Node),
    };
    let size = contents.len() as u64;
    if size > SMALL {
        return Ok(Looked::Big);
    }
    let hash: Hash = <sha2::Sha256 as sha2::Digest>::digest(&contents).into();
    let mut held = hold();
    match held.keep {
        Keep::Store => {
            if let Some(blob) = held.claim(hash, size, path)? {
                drop(held);
                write_blob(&blob, &contents).map_err(|err| io_at("the store can't take", path, &err))?;
                held = hold();
            }
        }
        Keep::Peek if held.too_big(size) => {
            let node = Node::Unreadable { kind: Kind::File, mode: opened.mode, size };
            return Ok(Looked::Node(Some(node)));
        }
        Keep::Peek => {
            if size <= PEEK_CAP && !held.store.blobs.contains(&hash) {
                held.peeked.insert(hash, contents);
            }
        }
    }
    Ok(Looked::Node(Some(held.learnt(hash, size, &opened, path))))
}

/// Does `write`, making the blob's directory first if it isn't there yet.
fn in_objects(blob: &Path, mut write: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    match (write(), blob.parent()) {
        (Err(err), Some(dir)) if err.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir)?;
            write()
        }
        (done, _) => done,
    }
}

fn write_blob(blob: &Path, contents: &[u8]) -> io::Result<()> {
    in_objects(blob, || std::fs::write(blob, contents))
}

/// A copy being made in the store's `tmp`, deleted unless it is kept.
struct Temp {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl Temp {
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.as_mut().map_or(Ok(()), |file| file.write_all(bytes))
    }

    /// Moves it into the store as `blob`.
    fn keep_as(mut self, blob: &Path) -> io::Result<()> {
        // Closed first, or Windows wouldn't move it. Dropping it then finds nothing to delete.
        self.file = None;
        in_objects(blob, || std::fs::rename(&self.path, blob))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        self.file = None;
        let _ = std::fs::remove_file(&self.path);
    }
}

/// An entry that disappeared or changed kind between being listed and being opened.
fn vanished(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        use rustix::io::Errno;
        let raw = err.raw_os_error();
        if raw == Some(Errno::LOOP.raw_os_error()) || raw == Some(Errno::NOTDIR.raw_os_error()) {
            return true;
        }
    }
    matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidInput)
}

/// Whether a file changed so recently that equal metadata doesn't prove equal contents.
fn racy(key: &Key, now: SystemTime) -> bool {
    let now = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i128);
    let window = RACY.as_nanos() as i128;
    now - key.mtime < window || now - key.ctime < window
}

// ---- The backends' handle ----

/// The checkpoints of one sandbox's workspace. Work runs on a blocking thread, one operation
/// at a time. Dropping it removes the store.
#[derive(Debug)]
pub(crate) struct Checkpoints {
    store: Arc<Mutex<Option<Store>>>,
    dir: PathBuf,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("dir", &self.dir).field("taken", &self.taken.len()).finish_non_exhaustive()
    }
}

impl Drop for Checkpoints {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Checkpoints {
    /// A new, empty store for `workspace` (a canonical host directory).
    pub(crate) fn new(workspace: &Path, config: &CheckpointConfig) -> Result<Self, SandboxError> {
        let unavailable =
            |err: io::Error| SandboxError::Unavailable(format!("the checkpoint store {}: {err}", config.dir.display()));
        if let Some(parent) = config.dir.parent() {
            std::fs::create_dir_all(parent).map_err(unavailable)?;
        }
        sys::make_private_dir(&config.dir).map_err(unavailable)?;
        std::fs::create_dir(config.dir.join("objects")).map_err(unavailable)?;
        std::fs::create_dir(config.dir.join("tmp")).map_err(unavailable)?;
        let tag = config.dir.file_name().map_or_else(|| "cp".into(), |name| name.to_string_lossy().into_owned());
        let store = Store {
            workspace: workspace.to_path_buf(),
            inside: inside(workspace, &config.dir),
            dir: config.dir.clone(),
            tag,
            cap: config.cap,
            used: 0,
            blobs: HashSet::new(),
            taken: Vec::new(),
            known: HashMap::new(),
            refused: None,
            temp: 0,
            protected: crate::protect::Rules::default(),
        };
        store.alive();
        Ok(Self { store: Arc::new(Mutex::new(Some(store))), dir: config.dir.clone() })
    }

    /// The paths a restore must leave as they are from now on.
    pub(crate) fn set_protected(&self, rules: crate::protect::Rules) {
        let mut guard = self.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(store) = guard.as_mut() {
            store.protected = rules;
        }
    }

    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Store) -> Result<T, SandboxError> + Send + 'static,
    ) -> Result<T, SandboxError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match guard.as_mut() {
                Some(store) => work(store),
                None => Err(SandboxError::Unavailable("the checkpoint store is closed".into())),
            }
        })
        .await
        .map_err(|err| SandboxError::Other(format!("the checkpoint store failed: {err}")))?
    }

    pub(crate) async fn checkpoint(&self) -> Result<CheckpointId, SandboxError> {
        self.run(|store| {
            store.alive();
            store.checkpoint().map_err(SandboxError::from)
        })
        .await
    }

    pub(crate) async fn restore(&self, id: &CheckpointId) -> Result<WorkspaceDiff, SandboxError> {
        let id = id.clone();
        self.run(move |store| store.restore(&id)).await
    }

    pub(crate) async fn diff(
        &self,
        from: &CheckpointId,
        to: Option<&CheckpointId>,
    ) -> Result<WorkspaceDiff, SandboxError> {
        let (from, to) = (from.clone(), to.cloned());
        self.run(move |store| {
            let before = store.find(&from)?.clone();
            match to {
                Some(to) => {
                    let after = store.find(&to)?.clone();
                    Ok(store.diff(&before, &after, &HashMap::new()))
                }
                None => {
                    let (_, diff, _) = store.since(&before)?;
                    Ok(diff)
                }
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests;
