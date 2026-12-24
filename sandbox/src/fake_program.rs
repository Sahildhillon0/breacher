//! Programs the tests write and then run.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Writes the shell script `script` to `path`, ready to run.
///
/// A shell does the writing. A process another test starts has a copy of every file this one has
/// open until it execs, and Linux runs no program that is open for writing ("Text file busy"), so
/// a script written here could now and then not be run right after.
pub(crate) fn write(path: &Path, script: &str) {
    let mut shell = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    shell.stdin.take().unwrap().write_all(format!("#!/bin/sh\n{script}\n").as_bytes()).unwrap();
    assert!(shell.wait().unwrap().success(), "{}", path.display());
}
