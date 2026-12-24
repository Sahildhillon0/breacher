//! Git on the host, in a repository the agent can write (D-150).
//!
//! A repository's `.git` is inside the workspace, so whatever it configures is the agent's word:
//! a filter, a merge or diff driver, a hook, `gpg.program` or an included file would run the
//! agent's program outside the sandbox. Naming the bad keys and reading the configuration first
//! isn't enough: a job in the sandbox can change it between the look and the run. So:
//!
//! * [`Repo::read`] and [`Repo::write`] run git on the repository itself, only for branches and
//!   worktree records. Such commands never touch a file's contents, and what else could run a
//!   program there has a fixed name, set on the command line, which wins over the repository;
//! * everything that reads or writes files (checkout, status, add, commit, diff, merge) runs in a
//!   [`Contents`]: a git directory of the host's own, which borrows the repository's objects and
//!   a copy of its index, with a configuration written from the user's own settings and the
//!   harmless ones of the repository. The repository's configuration is never read there.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::worktree::real;

/// Set on every run: these win over the repository's configuration, so nothing by these names
/// runs a program or starts something on its own.
/// Point hooks at the OS null device so none run — and so nothing (e.g. `git lfs`) can write a
/// hook into the work tree. On Windows `/dev/null` is a *relative* path, which git-lfs would
/// materialise as a literal `dev/null/` directory of hook files; `NUL` is the real null device.
#[cfg(not(windows))]
const NO_HOOKS: &str = "core.hooksPath=/dev/null";
#[cfg(windows)]
const NO_HOOKS: &str = "core.hooksPath=NUL";

const PINNED: [&str; 9] = [
    "core.fsmonitor=false",
    NO_HOOKS,
    // Hooks in the configuration (git 2.54): every event a command on the repository itself has.
    "hook.reference-transaction.enabled=false",
    "hook.post-checkout.enabled=false",
    "hook.post-index-change.enabled=false",
    // Never a clean-up: a `Contents` doesn't know the repository's branches, so it would throw
    // away their commits.
    "gc.auto=0",
    "maintenance.auto=false",
    // A submodule is a repository of its own, with a configuration of its own.
    "submodule.recurse=false",
    // A stash kept in a `Contents` would go with it.
    "merge.autoStash=false",
];

/// The variables that point git at another repository; Breacher may have been started with them.
const POINTERS: [&str; 11] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_PREFIX",
    "GIT_REFERENCE_BACKEND",
];

/// What git gets of a CI run's environment: what it needs to run, and where the user's own
/// configuration is. Without that it doesn't know what the user ignores, which folders they call
/// safe or their filters. The provider's key and every `GIT_*` stay out.
const CI_ENV: [&str; 10] =
    ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "HOME", "XDG_CONFIG_HOME", "USERPROFILE", "HOMEDRIVE", "HOMEPATH"];

/// The settings a [`Contents`] takes from the repository: how files are written and compared,
/// and who commits. None names a program; any other is left out.
const HARMLESS: [&str; 44] = [
    "author.email",
    "author.name",
    "commit.gpgsign",
    "committer.email",
    "committer.name",
    "core.abbrev",
    "core.autocrlf",
    "core.bigfilethreshold",
    "core.checkroundtripencoding",
    "core.checkstat",
    "core.eol",
    "core.excludesfile",
    "core.filemode",
    "core.ignorecase",
    "core.longpaths",
    "core.precomposeunicode",
    "core.quotepath",
    "core.safecrlf",
    "core.sparsecheckout",
    "core.sparsecheckoutcone",
    "core.symlinks",
    "core.trustctime",
    "core.whitespace",
    "diff.algorithm",
    "diff.context",
    "diff.indentheuristic",
    "diff.interhunkcontext",
    "diff.mnemonicprefix",
    "diff.noprefix",
    "diff.renamelimit",
    "diff.renames",
    "extensions.compatobjectformat",
    "extensions.objectformat",
    "gpg.format",
    "index.sparse",
    "index.version",
    "merge.conflictstyle",
    "merge.directoryrenames",
    "merge.renamelimit",
    "merge.renames",
    "merge.renormalize",
    "user.email",
    "user.name",
    "user.signingkey",
];

/// Drivers a repository may set itself: what `git lfs install --local` writes, and `true`, the
/// usual way to say "keep ours".
const KNOWN_DRIVERS: [(&str, &str); 5] = [
    ("clean", "git-lfs clean -- %f"),
    ("smudge", "git-lfs smudge -- %f"),
    ("smudge", "git-lfs smudge --skip -- %f"),
    ("process", "git-lfs filter-process"),
    ("process", "git-lfs filter-process --skip"),
];

/// The branch a [`Contents`] is on, whatever the repository's is called.
const BRANCH: &str = "refs/heads/breacher";

/// A repository, its directories found once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repo {
    /// The top of its working tree.
    pub(crate) top: PathBuf,
    /// Its git directory: `HEAD` and the index.
    pub(crate) git_dir: PathBuf,
    /// The one its worktrees share: branches, objects and worktree records.
    pub(crate) common: PathBuf,
    /// Run git with almost no environment, only [`CI_ENV`].
    bare_env: bool,
}

/// One setting, in the order git reads them.
struct Setting {
    /// From the user's or the machine's configuration, not the repository's.
    trusted: bool,
    key: Vec<u8>,
    value: Option<Vec<u8>>,
}

/// A key's section, subsection (none in a two-part key) and name.
type Parts<'a> = (&'a [u8], Option<&'a [u8]>, &'a [u8]);

impl Setting {
    fn parts(&self) -> Option<Parts<'_>> {
        let first = self.key.iter().position(|b| *b == b'.')?;
        let last = self.key.iter().rposition(|b| *b == b'.')?;
        let middle = (first < last).then(|| &self.key[first + 1..last]);
        Some((&self.key[..first], middle, &self.key[last + 1..]))
    }
}

impl Repo {
    /// The repository `root` is in, or why there is none.
    pub(crate) fn find(root: &Path) -> Result<Self, String> {
        Self::look(root, false)
    }

    /// The same for a CI run: git gets no more of the environment than [`CI_ENV`].
    pub(crate) fn find_for_ci(root: &Path) -> Result<Self, String> {
        Self::look(root, true)
    }

    fn look(root: &Path, bare_env: bool) -> Result<Self, String> {
        let mut cmd = command(bare_env);
        cmd.current_dir(root).args(["rev-parse", "--show-toplevel", "--absolute-git-dir", "--git-common-dir"]);
        let said = text(output(&mut cmd)?);
        let mut lines = said.lines();
        let (Some(top), Some(git_dir), Some(common)) = (lines.next(), lines.next(), lines.next()) else {
            return Err(format!("{} isn't in a git working tree", root.display()));
        };
        // `core.worktree` can name any folder, another project included: the top is where the
        // `.git` is, or this isn't a repository to work in.
        let at = real(root);
        let nearest = at.ancestors().find(|dir| dir.join(".git").symlink_metadata().is_ok());
        let top = real(Path::new(top));
        if nearest != Some(top.as_path()) {
            return Err(format!("the repository {} is in says its files are elsewhere", root.display()));
        }
        Ok(Self { top, git_dir: real(Path::new(git_dir)), common: real(&root.join(common)), bare_env })
    }

    /// Git on the repository itself, as the worktree whose git directory is `git_dir`.
    fn own(&self, git_dir: &Path) -> Command {
        let mut cmd = command(self.bare_env);
        cmd.current_dir(&self.top)
            .env("GIT_DIR", git_dir)
            .env("GIT_COMMON_DIR", &self.common)
            .env("GIT_WORK_TREE", &self.top);
        cmd
    }

    /// Reads branches, commits or worktree records. Never for a command that reads files.
    pub(crate) fn read(&self, git_dir: &Path, args: &[&str]) -> Result<String, String> {
        output(self.own(git_dir).args(args)).map(text)
    }

    /// Writes branches or worktree records. Never for a command that reads or writes files.
    pub(crate) fn write(&self, git_dir: &Path, args: &[&str]) -> Result<String, String> {
        // Git appends to these through a link, so to any file of the user's.
        for name in ["HEAD", "logs", "logs/HEAD"] {
            let path = git_dir.join(name);
            if path.symlink_metadata().is_ok_and(|found| found.file_type().is_symlink()) {
                return Err(format!("{} is a link, so git could write outside the repository", path.display()));
            }
        }
        let mut cmd = self.own(git_dir);
        // Git 2.54 has hooks in the configuration but no switch for an event yet: there each is
        // turned off by its name.
        let mut count = std::env::var("GIT_CONFIG_COUNT").ok().and_then(|n| n.parse::<usize>().ok()).unwrap_or(0);
        for setting in self.settings()? {
            if let Some((b"hook", Some(name), b"command")) = setting.parts() {
                cmd.env(format!("GIT_CONFIG_KEY_{count}"), format!("hook.{}.enabled", String::from_utf8_lossy(name)));
                cmd.env(format!("GIT_CONFIG_VALUE_{count}"), "false");
                count += 1;
                cmd.env("GIT_CONFIG_COUNT", count.to_string());
            }
        }
        output(cmd.args(args)).map(text)
    }

    /// The settings in force, included files' too. Listing them runs nothing.
    fn settings(&self) -> Result<Vec<Setting>, String> {
        let out = output(self.own(&self.git_dir).args(["config", "--show-scope", "-z", "--list"]))?;
        let mut parts = out.split(|b| *b == 0);
        let mut settings = Vec::new();
        while let (Some(scope), Some(entry)) = (parts.next(), parts.next()) {
            // Settings on the command line and in the environment reach every run by themselves.
            if scope == b"command" {
                continue;
            }
            let (key, value) = match entry.iter().position(|b| *b == b'\n') {
                Some(at) => (entry[..at].to_vec(), Some(entry[at + 1..].to_vec())),
                None => (entry.to_vec(), None),
            };
            settings.push(Setting { trusted: scope == b"system" || scope == b"global", key, value });
        }
        Ok(settings)
    }

    /// The configuration of a [`Contents`]: the user's own settings, then the repository's
    /// harmless ones. A driver of the repository's that rewrites files is refused, not left out:
    /// without it a file it encrypts or stores elsewhere would be committed as it is. Merge
    /// drivers only matter when `merging`.
    pub(crate) fn safe_config(&self, merging: bool) -> Result<SafeConfig, String> {
        let settings = self.settings()?;
        let mut out = Vec::new();
        let mut trusted: HashMap<&[u8], &[u8]> = HashMap::new();
        let mut version = 0;
        for setting in &settings {
            let Some((section, sub, name)) = setting.parts() else { continue };
            let value = setting.value.as_deref().unwrap_or_default();
            let keep = if setting.trusted {
                trusted.insert(&setting.key, value);
                // Already followed, the repository's own, or a program on its own schedule.
                !matches!(section, b"include" | b"includeif" | b"hook" | b"extensions")
                    && !matches!(&setting.key[..], b"core.worktree" | b"core.bare" | b"core.repositoryformatversion")
            } else {
                let driver = match (section, sub) {
                    (b"filter", Some(_)) => matches!(name, b"clean" | b"smudge" | b"process"),
                    (b"merge", Some(_)) => name == b"driver",
                    _ => false,
                };
                let known = trusted.get(&setting.key[..]).is_some_and(|own| *own == value)
                    || section == b"merge" && value == b"true"
                    || section == b"filter"
                        && KNOWN_DRIVERS.iter().any(|(n, v)| n.as_bytes() == name && v.as_bytes() == value);
                if driver && !known && !value.is_empty() && (merging || section == b"filter") {
                    return Err(format!(
                        "this repository's git configuration sets `{}`, a program git would run outside the \
                         sandbox. If it is yours, set it in your own configuration instead (`git config --global`)",
                        String::from_utf8_lossy(&setting.key)
                    ));
                }
                driver && known
                    || setting.key == b"filter.lfs.required"
                    || HARMLESS.iter().any(|key| key.as_bytes() == setting.key)
            };
            if keep {
                version = version.max(u8::from(section == b"extensions"));
                put(&mut out, (section, sub, name), setting.value.as_deref());
            }
        }
        // Git LFS keeps its files beside the repository, not in a folder that is thrown away.
        if !trusted.contains_key(&b"lfs.storage"[..]) {
            let storage = self.common.join("lfs").to_string_lossy().replace('\\', "/");
            put(&mut out, (b"lfs", None, b"storage"), Some(storage.as_bytes()));
        }
        put(&mut out, (b"core", None, b"repositoryformatversion"), Some(version.to_string().as_bytes()));
        put(&mut out, (b"core", None, b"splitindex"), Some(b"false"));
        Ok(SafeConfig(out))
    }

    /// The working tree `tree` with the git directory `git_dir`, to run commands on its files. The
    /// folder for it is made in `scratch`, which the agent must not be able to write.
    pub(crate) fn contents(
        &self,
        git_dir: &Path,
        tree: &Path,
        scratch: &Path,
        config: &SafeConfig,
        index: Index,
    ) -> Result<Contents<'_>, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let failed = |err: std::io::Error| format!("git can't be set up for {}: {err}", tree.display());
        // The lock git itself takes, before anything is read: the user's own git waits its turn.
        let lock = git_dir.join("index.lock");
        if index == Index::Change {
            OpenOptions::new().write(true).create_new(true).open(&lock).map_err(|err| {
                format!("another git command seems to be running ({} can't be made: {err})", lock.display())
            })?;
        }
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        // Made before the folder is, so everything below is cleaned up whatever fails.
        let mut contents = Contents {
            repo: self,
            dir: scratch.join(format!(".git-{}-{serial}", std::process::id())),
            git_dir: git_dir.to_path_buf(),
            tree: tree.to_path_buf(),
            head: None,
            lock: (index == Index::Change).then_some(lock),
        };
        let dir = &contents.dir;
        // Left by a Breacher that crashed and had this one's pid.
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(scratch).and_then(|()| private_dir(dir)).map_err(failed)?;
        for sub in ["refs/heads", "info"] {
            fs::create_dir_all(dir.join(sub)).map_err(failed)?;
        }
        fs::write(dir.join("config"), &config.0).map_err(failed)?;
        fs::write(dir.join("HEAD"), format!("ref: {BRANCH}\n")).map_err(failed)?;
        for (from, name) in [
            (&self.common, "info/exclude"),
            // Harmless now: a name in it only finds a driver of the user's own.
            (&self.common, "info/attributes"),
            (&self.common, "shallow"),
            (&contents.git_dir, "info/sparse-checkout"),
        ] {
            copy(&from.join(name), &dir.join(name)).map_err(failed)?;
        }
        if index != Index::Fresh {
            copy(&git_dir.join("index"), &dir.join("index")).map_err(failed)?;
            // A split index keeps most of itself in files beside it.
            for entry in fs::read_dir(git_dir).map_err(failed)?.flatten() {
                if entry.file_name().to_string_lossy().starts_with("sharedindex.") {
                    copy(&entry.path(), &dir.join(entry.file_name())).map_err(failed)?;
                }
            }
        }
        if let Ok(head) = self.read(git_dir, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]) {
            fs::write(dir.join(BRANCH), &head).map_err(failed)?;
            contents.head = Some(head.trim().to_string());
        }
        Ok(contents)
    }
}

/// See [`Repo::safe_config`].
pub(crate) struct SafeConfig(Vec<u8>);

/// What a [`Contents`] does with the working tree's index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Index {
    /// Starts without one.
    Fresh,
    /// Looks at a copy.
    Look,
    /// Holds it, for [`Contents::keep`] to put back.
    Change,
}

/// A working tree seen through a git directory of the host's own (see the module's text),
/// removed when dropped.
pub(crate) struct Contents<'r> {
    repo: &'r Repo,
    dir: PathBuf,
    git_dir: PathBuf,
    tree: PathBuf,
    /// The commit `HEAD` was on; none before the first one.
    pub(crate) head: Option<String>,
    /// The index's lock, while it is held.
    lock: Option<PathBuf>,
}

impl Contents<'_> {
    /// Runs git on the files, in the folder `at` of the working tree.
    pub(crate) fn output(&self, at: &Path, args: &[&OsStr]) -> Result<Vec<u8>, String> {
        let mut cmd = command(self.repo.bare_env);
        cmd.current_dir(at)
            .env("GIT_DIR", &self.dir)
            .env("GIT_WORK_TREE", &self.tree)
            .env("GIT_INDEX_FILE", self.dir.join("index"))
            .env("GIT_OBJECT_DIRECTORY", self.repo.common.join("objects"))
            // The user's settings are in the configuration already, as they are for this
            // repository's place (`includeIf`).
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.dir.join("no-other-config"))
            .args(args);
        output(&mut cmd)
    }

    /// The same at the top of the working tree, for text.
    pub(crate) fn run(&self, args: &[&str]) -> Result<String, String> {
        let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        self.output(&self.tree, &args).map(text)
    }

    /// The submodules the index has, from the top of the working tree.
    pub(crate) fn submodules(&self) -> Result<Vec<String>, String> {
        let tracked = self.run(&["ls-files", "--stage", "-z", ":/"])?;
        let path = |entry: &str| Some(entry.strip_prefix("160000 ")?.split_once('\t')?.1.to_string());
        Ok(tracked.split('\0').filter_map(path).collect())
    }

    /// `git add` with `args`, in the folder `at`. Submodules are left out: whatever it is told, it
    /// runs `git status` inside each, with the submodule's own configuration.
    pub(crate) fn add(&self, at: &Path, args: &[&OsStr]) -> Result<(), String> {
        let left_out: Vec<OsString> =
            self.submodules()?.iter().map(|path| format!(":(top,exclude,literal){path}").into()).collect();
        let mut all = vec![OsStr::new("add")];
        all.extend(args);
        all.extend(left_out.iter().map(OsString::as_os_str));
        self.output(at, &all).map(drop)
    }

    /// Stages everything changed, new and gone, and the commit each submodule is on.
    pub(crate) fn add_all(&self) -> Result<(), String> {
        let submodules = self.submodules()?;
        self.add(&self.tree, &["-A", "--", "."].map(OsStr::new))?;
        if !submodules.is_empty() {
            let mut args = vec!["update-index", "--remove", "--"];
            args.extend(submodules.iter().map(String::as_str));
            self.run(&args)?;
        }
        Ok(())
    }

    /// Whether a merge started here is waiting for its conflicts.
    pub(crate) fn merging(&self) -> bool {
        self.dir.join("MERGE_HEAD").exists()
    }

    /// Puts what the commands did into the repository: the commit `HEAD` is on, unless it moved
    /// meanwhile, and the index. `why` is for the reflog.
    pub(crate) fn keep(&mut self, why: &str) -> Result<(), String> {
        let lock = self.lock.take().ok_or("the index isn't held")?;
        let kept = self.put_back(&lock, why);
        if kept.is_err() {
            let _ = fs::remove_file(&lock);
        }
        kept
    }

    fn put_back(&self, lock: &Path, why: &str) -> Result<(), String> {
        let failed = |err: std::io::Error| format!("the index can't be written: {err}");
        copy(&self.dir.join("index"), lock).map_err(failed)?;
        let now = self.run(&["rev-parse", "HEAD"])?;
        let now = now.trim();
        let moved = self.head.as_deref().filter(|before| *before != now);
        if let Some(before) = moved {
            self.repo.write(&self.git_dir, &["update-ref", "-m", why, "HEAD", now, before])?;
        }
        // The rename takes the place of a link, never following it.
        fs::rename(lock, self.git_dir.join("index")).map_err(|err| {
            if let Some(before) = moved {
                let _ = self.repo.write(&self.git_dir, &["update-ref", "-m", "breacher: undone", "HEAD", before, now]);
            }
            failed(err)
        })
    }
}

impl Drop for Contents<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
        if let Some(lock) = &self.lock {
            let _ = fs::remove_file(lock);
        }
    }
}

/// Copies a file with its time, which git compares the files' own with; nothing when there is
/// none. Not a pipe the agent put there: opening one would wait forever.
fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    let Ok(meta) = fs::metadata(from) else { return Ok(()) };
    if !meta.is_file() {
        return Ok(());
    }
    fs::copy(from, to)?;
    File::options().write(true).open(to)?.set_modified(meta.modified()?)
}

/// Makes a folder only this user can open (on Windows, as its parent is).
fn private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(dir)
    }
    #[cfg(not(unix))]
    fs::create_dir(dir)
}

/// Appends one setting to a configuration file, quoted so that a value can't start another.
fn put(out: &mut Vec<u8>, (section, sub, name): Parts, value: Option<&[u8]>) {
    let quoted = |out: &mut Vec<u8>, text: &[u8]| {
        out.push(b'"');
        for byte in text {
            match byte {
                b'"' | b'\\' => out.extend([b'\\', *byte]),
                b'\n' => out.extend(b"\\n"),
                _ => out.push(*byte),
            }
        }
        out.push(b'"');
    };
    // Git has no way to write a line break in a section's name, so none can be meant.
    if sub.is_some_and(|sub| sub.contains(&b'\n')) {
        return;
    }
    out.push(b'[');
    out.extend(section);
    if let Some(sub) = sub {
        out.push(b' ');
        quoted(out, sub);
    }
    out.extend(b"]\n\t");
    out.extend(name);
    if let Some(value) = value {
        out.extend(b" = ");
        quoted(out, value);
    }
    out.push(b'\n');
}

/// Git with nothing in the environment that points it elsewhere, no prompt, and no way to fetch:
/// a missing object is an error, never a program the repository's remote names.
fn command(bare_env: bool) -> Command {
    let mut cmd = Command::new("git");
    if bare_env {
        cmd.env_clear();
        for name in CI_ENV {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
    }
    for name in POINTERS {
        cmd.env_remove(name);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none");
    for setting in PINNED {
        cmd.args(["-c", setting]);
    }
    cmd
}

/// Runs git, returning its stdout or its error words.
fn output(cmd: &mut Command) -> Result<Vec<u8>, String> {
    let output = cmd.output().map_err(|err| format!("git can't run: {err}"))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let why = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !why.is_empty() {
        return Err(why);
    }
    let args: Vec<OsString> = cmd.get_args().skip(2 * PINNED.len()).map(OsString::from).collect();
    Err(format!("git {} failed", args.join(OsStr::new(" ")).to_string_lossy()))
}

fn text(out: Vec<u8>) -> String {
    String::from_utf8_lossy(&out).into_owned()
}
