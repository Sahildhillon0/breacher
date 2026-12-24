//! CI artifacts are separate from both the history database and the checkout's index.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use breacher_contracts::{AccountUsage, Event, SessionRecord, Timestamp, Verdict};
use breacher_controller::scrub::{Found, Scrubber};
use serde_json::Value;

use super::Run;
use crate::git::{Index, Repo, SafeConfig};
use crate::{audit, safe};

/// The most characters of git's own words in an error.
const WHY_CAP: usize = 500;

pub(super) struct Files {
    events: Box<dyn Write>,
    audit: File,
    patch: File,
    summary: File,
    exclude: Vec<PathBuf>,
    scrubber: Arc<Scrubber>,
}

fn create(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.write(true).create_new(true).open(path)
}

impl Files {
    pub(super) fn open(args: &Run, scrubber: Arc<Scrubber>) -> io::Result<Self> {
        fs::create_dir_all(&args.output)?;
        let mut exclude = Vec::new();
        let mut open = |path: &Path| -> io::Result<File> {
            let file = create(path)?;
            exclude.push(path.canonicalize()?);
            Ok(file)
        };
        Ok(Self {
            events: match &args.events {
                Some(path) => Box::new(open(path)?),
                None => Box::new(io::stdout()),
            },
            audit: open(&args.output.join("audit.jsonl"))?,
            patch: open(&args.output.join("changes.patch"))?,
            summary: open(&args.output.join("summary.md"))?,
            exclude,
            scrubber,
        })
    }

    pub(super) fn event(&mut self, event: &Event) -> io::Result<()> {
        // Proposals and prompt reasons can quote raw model output.
        let mut value = serde_json::to_value(event)?;
        clean(&mut value, &self.scrubber);
        writeln!(self.events, "{value}")?;
        self.events.flush()
    }

    pub(super) fn finish(
        mut self,
        record: &SessionRecord,
        usage: Option<&[AccountUsage]>,
        status: ExitCode,
    ) -> Result<(), String> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|e| e.to_string())?;
        let timestamp = Timestamp(u64::try_from(now.as_millis()).map_err(|e| e.to_string())?);
        let export = audit::build(record, usage, timestamp);
        audit::verify(&export.jsonl).map_err(|e| e.to_string())?;
        self.audit.write_all(export.jsonl.as_bytes()).map_err(|e| e.to_string())?;
        // Without a patch the summary still says what was done and spent.
        let (patch, no_patch) = match diff(&record.info.workspace.root, &self.exclude, &self.scrubber) {
            Ok(patch) => (patch, None),
            Err(why) => (Patch::default(), Some(why)),
        };
        self.patch.write_all(&patch.bytes).map_err(|e| e.to_string())?;
        let denied = record.actions.iter().filter(|a| matches!(a.verdict, Verdict::Deny(_))).count();
        let blocked = !patch.found.is_empty();
        let result = if no_patch.is_some() {
            "failed: no patch"
        } else if blocked {
            "failed: possible secrets in patch"
        } else if status == ExitCode::SUCCESS {
            "completed"
        } else if status == ExitCode::from(3) {
            "stopped before it was done"
        } else {
            "failed"
        };
        // No model-controlled Markdown, mentions or remote images in PR comments.
        writeln!(
            self.summary,
            "## Breacher CI: {result}\n\n{} actions, {denied} denied. Patch: {} bytes, {} redactions.\n\n\
             Audit: {} records. SHA-256 head: `{}`",
            record.actions.len(),
            patch.bytes.len(),
            patch.found.len(),
            export.records,
            export.head
        )
        .map_err(|e| e.to_string())?;
        if let Some(why) = no_patch {
            // Git can quote what a file or a setting holds.
            let why: String = safe::line(&self.scrubber.scrub(&why).text).chars().take(WHY_CAP).collect();
            return Err(format!("the patch could not be made: {why}"));
        }
        if blocked {
            return Err("patch contains possible secrets; refusing publication".into());
        }
        Ok(())
    }
}

fn clean(value: &mut Value, scrubber: &Scrubber) {
    match value {
        Value::String(text) => *text = scrubber.scrub(text).text,
        Value::Array(items) => items.iter_mut().for_each(|item| clean(item, scrubber)),
        Value::Object(map) => map.values_mut().for_each(|v| clean(v, scrubber)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// The repository the patch is made in and the configuration it is made with, or why neither can be
/// had. Asked before the run starts too.
pub(super) fn repo(root: &Path) -> Result<(Repo, SafeConfig), String> {
    let repo = Repo::find_for_ci(root)?;
    let config = repo.safe_config(false)?;
    Ok((repo, config))
}

/// The run's patch, as bytes: a file in another encoding is in it as it is.
#[derive(Default)]
struct Patch {
    bytes: Vec<u8>,
    found: Vec<Found>,
}

/// A throwaway index makes new, non-ignored files visible without staging anything. The
/// repository's configuration never runs a program here ([`crate::git`]).
fn diff(root: &Path, exclude: &[PathBuf], scrubber: &Scrubber) -> Result<Patch, String> {
    let root = root.canonicalize().map_err(|err| err.to_string())?;
    let (repo, config) = repo(&root)?;
    let files = repo.contents(&repo.git_dir, &repo.top, &std::env::temp_dir(), &config, Index::Fresh)?;
    let git = |args: &[&str]| files.output(&root, &args.iter().map(OsStr::new).collect::<Vec<_>>());
    git(&["read-tree", if files.head.is_some() { "HEAD" } else { "--empty" }])?;
    let mut add: Vec<OsString> = ["--intent-to-add", "--", "."].map(OsString::from).into();
    for path in exclude {
        if let Ok(rel) = path.strip_prefix(&root) {
            add.push(format!(":(exclude,literal){}", rel.to_string_lossy().replace('\\', "/")).into());
        }
    }
    files.add(&root, &add.iter().map(OsString::as_os_str).collect::<Vec<_>>())?;
    let render = |mode: &str| {
        git(&["diff", mode, "--no-ext-diff", "--no-textconv", "--no-color", "--ignore-submodules=dirty", "--", "."])
    };
    let bytes = match String::from_utf8(render("--binary")?) {
        Ok(text) if !text.contains("\nGIT binary patch\n") => {
            let clean = scrubber.scrub(&text);
            return Ok(Patch { bytes: clean.text.into_bytes(), found: clean.found });
        }
        Ok(text) => text.into_bytes(),
        // Git takes a file in an older encoding for text, and shows its bytes.
        Err(other) => other.into_bytes(),
    };
    // Git compresses and encodes binary hunks. Inspect the unencoded changes instead;
    // replacing bytes in such a patch would corrupt it, so withhold the whole patch on a hit.
    let raw = render("--text")?;
    let found = scrubber.find(&String::from_utf8_lossy(&raw));
    Ok(Patch { bytes: if found.is_empty() { bytes } else { Vec::new() }, found })
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn the_patch_is_made_without_running_what_the_checkout_configures() {
        let base = std::env::temp_dir().join(format!("breacher-ci-patch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (root, ran) = (base.join("repo"), base.join("ran"));
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        for dir in [&root, &sub] {
            git(dir, &["init", "-q"]);
            for (key, value) in [("user.name", "x"), ("user.email", "x@example.invalid"), ("core.autocrlf", "false")] {
                git(dir, &["config", key, value]);
            }
            fs::write(dir.join("a.txt"), "one\n").unwrap();
            git(dir, &["add", "a.txt"]);
            git(dir, &["commit", "-q", "-m", "first"]);
        }
        git(&root, &["add", "sub"]);
        git(&root, &["commit", "-q", "-m", "a submodule"]);
        fs::write(root.join("a.txt"), "two\n").unwrap();
        fs::write(root.join("b.txt"), "new\n").unwrap();
        fs::write(sub.join("a.txt"), "two\n").unwrap();
        let program = format!("touch '{}'; cat", ran.to_string_lossy().replace('\\', "/"));
        fs::write(root.join(".git/info/attributes"), "* diff=evil filter=evil\n").unwrap();
        fs::write(sub.join(".git/info/attributes"), "* filter=evil\n").unwrap();
        git(&sub, &["config", "filter.evil.clean", &program]);
        for key in ["diff.external", "diff.evil.textconv", "diff.evil.command", "core.fsmonitor"] {
            git(&root, &["config", key, &program]);
        }

        let scrubber = Scrubber::new().unwrap();
        let patch = String::from_utf8(diff(&root, &[], &scrubber).unwrap().bytes).unwrap();
        assert!(patch.contains("+two") && patch.contains("b/b.txt"), "{patch}");
        git(&root, &["config", "filter.evil.clean", &program]);
        let refused = diff(&root, &[], &scrubber).map(drop).expect_err("a filter is refused");
        assert!(refused.contains("filter.evil.clean"), "{refused}");
        assert!(!ran.exists(), "a program of the checkout's ran");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_file_in_an_older_encoding_is_in_the_patch_as_it_is_unless_it_holds_a_secret() {
        let root = std::env::temp_dir().join(format!("breacher-ci-latin1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]);
        for (key, value) in [("user.name", "x"), ("user.email", "x@example.invalid"), ("core.autocrlf", "false")] {
            git(&root, &["config", key, value]);
        }
        fs::write(root.join("a.txt"), b"caf\xe9\n").unwrap();
        git(&root, &["add", "a.txt"]);
        git(&root, &["commit", "-q", "-m", "first"]);
        fs::write(root.join("a.txt"), "café\n").unwrap();
        let scrubber = Scrubber::new().unwrap();
        let patch = diff(&root, &[], &scrubber).unwrap();
        assert!(patch.bytes.windows(6).any(|bytes| bytes == b"-caf\xe9\n"), "{:?}", patch.bytes);
        assert!(String::from_utf8_lossy(&patch.bytes).contains("+café\n") && patch.found.is_empty());
        fs::write(root.join("b.txt"), format!("sk-ant-api03-{}", "x".repeat(40))).unwrap();
        let patch = diff(&root, &[], &scrubber).unwrap();
        assert!(patch.bytes.is_empty() && !patch.found.is_empty(), "withheld whole");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_run_whose_patch_cannot_be_made_still_has_its_summary() {
        use breacher_contracts::{AccountRef, SessionId, SessionInfo, WorkspaceInfo};
        let base = std::env::temp_dir().join(format!("breacher-ci-no-patch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (root, out) = (base.join("plain"), base.join("out"));
        fs::create_dir_all(&root).unwrap();
        // It is no repository, whatever the temporary folder is in.
        fs::write(root.join(".git"), "not one").unwrap();
        assert!(repo(&root).is_err(), "said before the run starts");
        let args = ["--ci", "--task", "x", "--output"].map(String::from).into_iter();
        let run = super::super::parse(args.chain([out.display().to_string()])).unwrap();
        let files = Files::open(&run, Arc::new(Scrubber::new().unwrap())).unwrap();
        let record = SessionRecord {
            info: SessionInfo {
                id: SessionId::new("s1"),
                workspace: WorkspaceInfo { name: "plain".into(), root },
                account: AccountRef::new("scripted", "default"),
                started_at: Timestamp(1),
                first_message: None,
                engagement: None,
            },
            messages: Vec::new(),
            actions: Vec::new(),
        };
        let why = files.finish(&record, Some(&[]), ExitCode::SUCCESS).unwrap_err();
        assert!(why.starts_with("the patch could not be made: "), "{why}");
        let summary = fs::read_to_string(out.join("summary.md")).unwrap();
        assert!(
            summary.starts_with("## Breacher CI: failed: no patch") && summary.contains("SHA-256 head"),
            "{summary}"
        );
        let _ = fs::remove_dir_all(&base);
    }
}
