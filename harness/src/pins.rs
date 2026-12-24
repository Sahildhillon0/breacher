//! Accounts pinned to workspaces (D-105): sessions started in a pinned directory use its account,
//! whatever the default is. Kept in `<data dir>/breacher/pins.json`, the user's own file, never in
//! the workspace: a file the agent can write must not choose the account that pays. Not in the
//! keychain registry either, whose entries are kept small for Windows (D-089) and would fill up
//! with one path per workspace.
//!
//! The file maps the directory Breacher was started in (absolute, as given) to `provider:account`. On
//! Windows another spelling of the directory finds its pin too: the same folder can be typed in
//! any case, and a pin missed would bill another account without a word.
//! A missing file is no pins; a file that can't be read is an error, never "no pins". Writes go
//! to a private temporary file that replaces the old one, so a crash leaves one or the other.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use breacher_contracts::AccountRef;
use serde::{Deserialize, Serialize};

use crate::paths::same_directory;

/// The file's format.
const VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    version: u32,
    /// Directory → `provider:account`.
    pins: BTreeMap<String, String>,
}

/// The pins file.
#[derive(Debug, Clone)]
pub(crate) struct Pins {
    path: PathBuf,
}

impl Pins {
    pub(crate) fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// The account pinned to `dir`, if any.
    pub(crate) fn get(&self, dir: &Path) -> Result<Option<AccountRef>, String> {
        let file = self.read()?;
        let pinned = file.pins.get(&key(dir)).or_else(|| {
            file.pins.iter().find(|(pinned, _)| same_directory(Path::new(pinned), dir)).map(|(_, account)| account)
        });
        let Some(account) = pinned else { return Ok(None) };
        account
            .parse()
            .map(Some)
            .map_err(|_| format!("{} pins `{account}`, which isn't an account", self.path.display()))
    }

    /// Pins `account` to `dir`, or (with `None`) unpins it.
    pub(crate) fn set(&self, dir: &Path, account: Option<&AccountRef>) -> Result<(), String> {
        let mut file = self.read()?;
        // Every spelling of it, or an old one would still hold once this one is unpinned.
        file.pins.retain(|pinned, _| !same_directory(Path::new(pinned), dir));
        if let Some(account) = account {
            file.pins.insert(key(dir), account.to_string());
        }
        self.write(&file)
    }

    /// The account was renamed: its pins follow it.
    pub(crate) fn renamed(&self, from: &AccountRef, to: &AccountRef) -> Result<(), String> {
        self.change(|pinned| (pinned == &from.to_string()).then(|| Some(to.to_string())))
    }

    /// The account was removed: its pins go with it. How many there were.
    pub(crate) fn forget(&self, account: &AccountRef) -> Result<usize, String> {
        let before = self.read()?.pins.len();
        self.change(|pinned| (pinned == &account.to_string()).then_some(None))?;
        Ok(before - self.read()?.pins.len())
    }

    /// Rewrites each pin `edit` has an answer for: `Some(new)` repins, `None` unpins.
    fn change(&self, edit: impl Fn(&String) -> Option<Option<String>>) -> Result<(), String> {
        let mut file = self.read()?;
        let mut changed = false;
        file.pins = std::mem::take(&mut file.pins)
            .into_iter()
            .filter_map(|(dir, pinned)| match edit(&pinned) {
                None => Some((dir, pinned)),
                Some(new) => {
                    changed = true;
                    new.map(|new| (dir, new))
                }
            })
            .collect();
        if changed { self.write(&file) } else { Ok(()) }
    }

    fn read(&self) -> Result<File, String> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(File::default()),
            Err(err) => return Err(format!("couldn't read {}: {err}", self.path.display())),
        };
        let file: File = serde_json::from_str(&text)
            .map_err(|err| format!("{} isn't a pins file Breacher can read: {err}", self.path.display()))?;
        if file.version != VERSION {
            return Err(format!("{} is from another version of Breacher", self.path.display()));
        }
        Ok(file)
    }

    fn write(&self, file: &File) -> Result<(), String> {
        let failed = |err: std::io::Error| format!("couldn't save {}: {err}", self.path.display());
        let dir = self.path.parent().ok_or_else(|| format!("{} has no folder", self.path.display()))?;
        std::fs::create_dir_all(dir).map_err(failed)?;
        let file = File { version: VERSION, pins: file.pins.clone() };
        let json = serde_json::to_vec_pretty(&file).map_err(|err| err.to_string())?;
        let temp = dir.join(format!(".pins.{}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let written = options.open(&temp).and_then(|mut out| {
            out.write_all(&json)?;
            out.sync_all()
        });
        if let Err(err) = written.and_then(|()| std::fs::rename(&temp, &self.path)) {
            let _ = std::fs::remove_file(&temp);
            return Err(failed(err));
        }
        Ok(())
    }
}

/// The key for a directory: its path as text.
fn key(dir: &Path) -> String {
    dir.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("breacher-pins-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("pins.json")
    }

    #[test]
    fn a_pin_is_kept_follows_a_rename_and_goes_with_its_account() {
        let pins = Pins::at(scratch("follow"));
        let (here, there) = (Path::new("/work/a"), Path::new("/work/b"));
        let work = AccountRef::new("gemini", "work");
        assert_eq!(pins.get(here).unwrap(), None, "no file is no pins");
        pins.set(here, Some(&work)).unwrap();
        pins.set(there, Some(&work)).unwrap();
        assert_eq!(Pins::at(pins.path.clone()).get(here).unwrap(), Some(work.clone()), "kept on disk");

        let renamed = AccountRef::new("gemini", "job");
        pins.renamed(&work, &renamed).unwrap();
        assert_eq!(pins.get(here).unwrap(), Some(renamed.clone()));

        pins.set(there, None).unwrap();
        assert_eq!(pins.get(there).unwrap(), None);
        assert_eq!(pins.forget(&renamed).unwrap(), 1);
        assert_eq!(pins.get(here).unwrap(), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_pin_holds_however_the_directory_is_spelled() {
        let pins = Pins::at(scratch("spelled"));
        let (work, home) = (AccountRef::new("gemini", "work"), AccountRef::new("gemini", "home"));
        let (typed, other) = (Path::new(r"C:\x\Proj"), Path::new(r"c:\x\proj"));
        pins.set(typed, Some(&work)).unwrap();
        assert_eq!(pins.get(other).unwrap(), Some(work));
        // One pin a directory: a new one replaces the old spelling's, and unpinning leaves none.
        pins.set(other, Some(&home)).unwrap();
        assert_eq!(pins.get(typed).unwrap(), Some(home));
        pins.set(typed, None).unwrap();
        assert_eq!((pins.get(typed).unwrap(), pins.get(other).unwrap()), (None, None));
    }

    #[test]
    fn an_unreadable_file_is_an_error_never_no_pins() {
        let path = scratch("bad");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        let err = Pins::at(path.clone()).get(Path::new("/w")).unwrap_err();
        assert!(err.contains("isn't a pins file"), "{err}");
        std::fs::write(&path, r#"{"version":1,"pins":{"/w":"nope"}}"#).unwrap();
        assert!(Pins::at(path).get(Path::new("/w")).unwrap_err().contains("isn't an account"));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let pins = Pins::at(scratch("private"));
        pins.set(Path::new("/w"), Some(&AccountRef::new("openai", "default"))).unwrap();
        assert_eq!(std::fs::metadata(&pins.path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
