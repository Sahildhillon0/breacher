//! The Windows sandbox's decisions as plain data (D-172, D-173), so they are tested on every
//! platform: the command line a command runs with, the environment block, which
//! workspace-relative paths are refused, the AppContainer profile's name, and the Job Object
//! limits. `windows.rs` turns them into Win32 calls; nothing here touches the OS.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

/// One argument quoted so `CommandLineToArgvW` (and the MSVC C runtime) read it back as exactly
/// that one argument: wrapped in quotes when it has a space, tab or quote or is empty, with
/// backslashes doubled before a quote and at the end. A NUL can't be passed at all.
pub(crate) fn quote_arg(arg: &str) -> Result<String, String> {
    if arg.contains('\0') {
        return Err("an argument can't contain a NUL character".into());
    }
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        return Ok(arg.to_string());
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            c => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push(c);
                backslashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    Ok(quoted)
}

/// The arguments that make `cmd.exe` run `command`, in both backends: `/d` skips AutoRun, and
/// `/s /c` strips exactly the outer quotes and runs the rest as written. The command is the agent's
/// shell text, so it is not quoted (`cmd` parses its own line).
///
/// Line breaks around the command go. One inside it is refused: `cmd` would run the first line, drop
/// the others and report that line's success as the command's.
pub(crate) fn shell_args(command: &str) -> Result<String, String> {
    if command.contains('\0') {
        return Err("a command can't contain a NUL character".into());
    }
    let command = command.trim_matches(['\r', '\n']);
    if command.contains(['\r', '\n']) {
        return Err("cmd.exe runs only one line, so nothing was run: join the commands with `&&`, or write them to a \
                    script file and run that"
            .into());
    }
    Ok(format!("/d /s /c \"{command}\""))
}

/// The command line that runs `command` in `cmd.exe` (at `cmd`); see [`shell_args`].
pub(crate) fn shell_line(cmd: &str, command: &str) -> Result<String, String> {
    Ok(format!("{} {}", quote_arg(cmd)?, shell_args(command)?))
}

/// The file Windows runs for `program`: a path, or a name looked up in `path` (a `PATH`). A name
/// without a program's extension is tried with each: npm puts a shell script called `tool`, which
/// Windows can't run, beside `tool.cmd`. A relative `PATH` entry is skipped, since it could name a
/// file of the project.
pub(crate) fn program_file(program: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    const EXTENSIONS: [&str; 3] = ["exe", "cmd", "bat"];
    let named = Path::new(program);
    let runs = named
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| EXTENSIONS.iter().any(|e| extension.eq_ignore_ascii_case(e)));
    let find = |base: PathBuf| {
        if runs {
            return Some(base).filter(|file| file.is_file());
        }
        EXTENSIONS
            .iter()
            .map(|extension| format!("{}.{extension}", base.display()).into())
            .find(|f: &PathBuf| f.is_file())
    };
    if named.components().count() > 1 {
        // A path to a file with another extension, or none, is the user's word that it runs.
        return find(named.to_path_buf()).or_else(|| Some(named.to_path_buf()).filter(|file| file.is_file()));
    }
    std::env::split_paths(path).filter(|dir| dir.is_absolute()).find_map(|dir| find(dir.join(program)))
}

/// A `CREATE_UNICODE_ENVIRONMENT` block: `NAME=value` entries sorted by name ignoring case,
/// each ending in NUL, then one more NUL. A name that is empty or holds `=` or NUL, or a value
/// with NUL, is refused rather than dropped.
pub(crate) fn env_block(vars: &[(String, String)]) -> Result<Vec<u16>, String> {
    let mut sorted: Vec<&(String, String)> = vars.iter().collect();
    sorted.sort_by_key(|(name, _)| name.to_uppercase());
    let mut block = Vec::new();
    for (name, value) in sorted {
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            return Err(format!("the environment variable `{name}` can't be passed to a command"));
        }
        block.extend(format!("{name}={value}").encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// The only variables of the harness's environment a command sees: where Windows and programs
/// are, and what the machine is, as the Linux sandbox's `--clearenv` keeps only `PATH` and a
/// few more. The user's folders are named too: `CreateProcessW` fails for an AppContainer
/// (`ERROR_ENVVAR_NOT_FOUND`) without them, since it points them at the container's own; the
/// container can't open the real ones. Anything else (other providers' API keys, tokens) stays out.
const PASSED_ENV: [&str; 29] = [
    "ALLUSERSPROFILE",
    "APPDATA",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "COMSPEC",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATH",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "PROCESSOR_LEVEL",
    "PROCESSOR_REVISION",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PUBLIC",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "WINDIR",
    "DRIVERDATA",
];

/// The environment a command gets: the harness's variables named in [`PASSED_ENV`] (matched
/// ignoring case, as Windows matches names), never a hidden one, with `TEMP` and `TMP`
/// pointing at `temp`, the one folder outside the workspace the container may write.
pub(crate) fn command_env(vars: Vec<(String, String)>, hidden: &[String], temp: &str) -> Vec<(String, String)> {
    let passed = |name: &str| {
        PASSED_ENV.iter().any(|p| p.eq_ignore_ascii_case(name)) && !hidden.iter().any(|h| h.eq_ignore_ascii_case(name))
    };
    let mut env: Vec<(String, String)> = vars.into_iter().filter(|(name, _)| passed(name)).collect();
    env.push(("TEMP".into(), temp.into()));
    env.push(("TMP".into(), temp.into()));
    env
}

/// Names Windows maps to devices in every directory, with or without an extension.
const DEVICES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];

/// Characters Win32 treats as wildcards or that no file name may hold.
const NOT_IN_NAMES: [char; 7] = ['<', '>', '"', '|', '?', '*', ':'];

/// A workspace-relative path the agent gave, checked against what Windows reads differently
/// from what it looks like: returns it with `/` separators and no `.` or empty parts, or why it
/// is refused. Refused: an absolute path, drive, UNC or `\\?\` path; any `..`; a `:` (a drive
/// or an alternate data stream); a part ending in a dot or space (Win32 drops them, so it names
/// another file); a device name (`NUL`, `COM1.txt`, `conout$`…); an 8.3 short name (`PROGRA~1`,
/// which can alias a long name the rules don't see); a wildcard or control character.
pub(crate) fn check_path(path: &str) -> Result<String, String> {
    if path.starts_with(['/', '\\']) {
        return Err(format!("`{path}` is absolute; paths are relative to the workspace"));
    }
    let mut parts = Vec::new();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => return Err(format!("`{path}` leaves the workspace through `..`")),
            part => {
                check_part(part).map_err(|why| format!("`{path}`: {why}"))?;
                parts.push(part);
            }
        }
    }
    Ok(parts.join("/"))
}

fn check_part(part: &str) -> Result<(), String> {
    if let Some(c) = part.chars().find(|c| NOT_IN_NAMES.contains(c) || c.is_control()) {
        return Err(if c == ':' {
            "a `:` names a drive or an alternate data stream".into()
        } else {
            format!("`{}` can't be in a file name", c.escape_default())
        });
    }
    if part.ends_with(['.', ' ']) {
        return Err(format!("`{part}` ends in a dot or space, which Windows drops"));
    }
    let stem = part.split('.').next().unwrap_or(part).trim_end_matches(' ').to_ascii_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            let mut chars = n.chars();
            matches!((chars.next(), chars.next()), (Some('0'..='9' | '¹' | '²' | '³'), None))
        })
    };
    if DEVICES.contains(&stem.as_str()) || numbered("COM") || numbered("LPT") {
        return Err(format!("`{part}` is a device name"));
    }
    if part.split('~').skip(1).any(|after| after.starts_with(|c: char| c.is_ascii_digit())) {
        return Err(format!("`{part}` looks like an 8.3 short name, which can stand for another name"));
    }
    Ok(())
}

/// `dir` without the `\\?\` prefix `canonicalize` puts on a drive path. `cmd.exe` refuses a prefixed
/// path as its current directory and starts in the Windows directory instead, where the
/// container can't write. A path on a share (`\\?\UNC\...`) is left as it is: `cmd.exe` can't use it
/// either way.
pub(crate) fn plain_dir(dir: &Path) -> PathBuf {
    let Some(text) = dir.to_str() else { return dir.to_path_buf() };
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => dir.to_path_buf(),
    }
}

/// The AppContainer profile name for a workspace: the same workspace (compared ignoring case,
/// as NTFS does) gets the same profile, so a crashed run's profile is reused, not piled up.
/// At most 64 characters, as `CreateAppContainerProfile` requires.
pub(crate) fn profile_name(root: &Path) -> String {
    let key = root.to_string_lossy().to_lowercase();
    let hash = Sha256::digest(key.as_bytes());
    let hex: String = hash.iter().take(12).map(|b| format!("{b:02x}")).collect();
    format!("breacher.sandbox.{hex}")
}

/// How many live sandboxes in this process use each profile. Two tabs on one workspace share
/// its profile, so only the first grants the workspace and only the last takes the grant back
/// and deletes the profile; otherwise closing one tab would cut the other off. (Two Breacher
/// processes on one workspace still do that to each other: a count across processes would
/// need state outside both.)
#[derive(Debug, Default)]
pub(crate) struct ProfileUsers(std::collections::BTreeMap<String, usize>);

impl ProfileUsers {
    /// No users yet.
    pub(crate) const fn new() -> Self {
        Self(std::collections::BTreeMap::new())
    }

    /// Counts one more user of `profile`; true when it is the first.
    pub(crate) fn join(&mut self, profile: &str) -> bool {
        let count = self.0.entry(profile.to_string()).or_insert(0);
        *count += 1;
        *count == 1
    }

    /// Counts one user fewer; true when it was the last (or wasn't counted at all).
    pub(crate) fn leave(&mut self, profile: &str) -> bool {
        match self.0.get_mut(profile) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            _ => {
                self.0.remove(profile);
                true
            }
        }
    }
}

/// `JOB_OBJECT_LIMIT_PROCESS_TIME`: user-mode CPU time per process.
pub(crate) const LIMIT_PROCESS_TIME: u32 = 0x0000_0002;
/// `JOB_OBJECT_LIMIT_ACTIVE_PROCESS`: processes in the job at once.
pub(crate) const LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
/// `JOB_OBJECT_LIMIT_PROCESS_MEMORY`: committed memory per process.
pub(crate) const LIMIT_PROCESS_MEMORY: u32 = 0x0000_0100;
/// `JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION`: no error dialog waiting for a click.
pub(crate) const LIMIT_DIE_ON_UNHANDLED_EXCEPTION: u32 = 0x0000_0400;
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: closing the job's last handle kills every process.
pub(crate) const LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

/// What one command's Job Object is asked to enforce, the same limits as the Linux sandbox's
/// rlimits (512 processes, 4 GiB of memory per process, CPU time up to the time limit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JobPlan {
    /// The `LimitFlags` of `JOBOBJECT_BASIC_LIMIT_INFORMATION`.
    pub(crate) flags: u32,
    /// Processes at once.
    pub(crate) active_processes: u32,
    /// Bytes of committed memory per process.
    pub(crate) process_memory: u64,
    /// User-mode CPU time per process, in 100 ns units.
    pub(crate) process_time_100ns: i64,
}

/// Processes one command may have at once.
const ACTIVE_PROCESSES: u32 = 512;
/// Committed memory per process.
const PROCESS_MEMORY: u64 = 4 * 1024 * 1024 * 1024;

impl JobPlan {
    /// The limits for a command that may run for `limit`.
    pub(crate) fn for_limit(limit: Duration) -> Self {
        let ticks = i64::try_from(limit.as_nanos() / 100).unwrap_or(i64::MAX).max(10_000_000);
        Self {
            flags: LIMIT_KILL_ON_JOB_CLOSE
                | LIMIT_DIE_ON_UNHANDLED_EXCEPTION
                | LIMIT_ACTIVE_PROCESS
                | LIMIT_PROCESS_MEMORY
                | LIMIT_PROCESS_TIME,
            active_processes: ACTIVE_PROCESSES,
            process_memory: PROCESS_MEMORY,
            process_time_100ns: ticks,
        }
    }

    /// The limits for the user's terminal in the sandbox: a command's, but no CPU time limit,
    /// since it stays open as long as the user wants (as on Linux, D-066).
    pub(crate) fn for_terminal() -> Self {
        let plan = Self::for_limit(Duration::from_secs(1));
        Self { flags: plan.flags & !LIMIT_PROCESS_TIME, process_time_100ns: 0, ..plan }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_path_loses_its_verbatim_prefix_and_nothing_else_changes() {
        assert_eq!(plain_dir(Path::new(r"\\?\C:\Users\me\work")), Path::new(r"C:\Users\me\work"));
        assert_eq!(plain_dir(Path::new(r"C:\Users\me\work")), Path::new(r"C:\Users\me\work"));
        assert_eq!(plain_dir(Path::new(r"\\?\UNC\server\share")), Path::new(r"\\?\UNC\server\share"));
        assert_eq!(plain_dir(Path::new("/tmp/work")), Path::new("/tmp/work"));
    }

    /// `CommandLineToArgvW`'s rules (after the program name), the reader every C program uses.
    fn argv(line: &str) -> Vec<String> {
        let mut args = Vec::new();
        let mut chars = line.chars().peekable();
        loop {
            while chars.peek().is_some_and(|c| *c == ' ' || *c == '\t') {
                chars.next();
            }
            if chars.peek().is_none() {
                return args;
            }
            let (mut arg, mut quoted, mut backslashes) = (String::new(), false, 0usize);
            while let Some(&c) = chars.peek() {
                match c {
                    '\\' => backslashes += 1,
                    '"' => {
                        arg.extend(std::iter::repeat_n('\\', backslashes / 2));
                        if backslashes % 2 == 1 {
                            arg.push('"');
                        } else if quoted && chars.clone().nth(1) == Some('"') {
                            arg.push('"');
                            chars.next();
                        } else {
                            quoted = !quoted;
                        }
                        backslashes = 0;
                    }
                    ' ' | '\t' if !quoted => break,
                    c => {
                        arg.extend(std::iter::repeat_n('\\', backslashes));
                        backslashes = 0;
                        arg.push(c);
                    }
                }
                chars.next();
            }
            arg.extend(std::iter::repeat_n('\\', backslashes));
            args.push(arg);
        }
    }

    #[test]
    fn a_quoted_argument_reads_back_as_itself_and_never_as_more() {
        let hostile = [
            "plain",
            "",
            "two words",
            "C:\\Program Files\\x\\",
            "ends in a backslash\\",
            "quote\" --injected",
            "\\\"",
            "a\\\\\"b c",
            "tab\there",
            "\" && calc.exe && \"",
            "trailing\\\\",
        ];
        for arg in hostile {
            let line = format!("{} {}", quote_arg(arg).unwrap(), quote_arg("next").unwrap());
            assert_eq!(argv(&line), vec![arg.to_string(), "next".to_string()], "{arg:?} as {line:?}");
        }
        assert!(quote_arg("nul\0inside").is_err());
    }

    #[test]
    fn the_shell_line_quotes_the_program_and_keeps_the_command_as_written() {
        let line = shell_line("C:\\Windows\\System32\\cmd.exe", "echo a && exit 3").unwrap();
        assert_eq!(line, "C:\\Windows\\System32\\cmd.exe /d /s /c \"echo a && exit 3\"");
        let spaced = shell_line("C:\\Win dows\\cmd.exe", "dir").unwrap();
        assert_eq!(argv(&spaced)[0], "C:\\Win dows\\cmd.exe");
        assert!(shell_line("cmd.exe", "echo\0x").is_err());
    }

    #[test]
    fn a_line_break_inside_a_command_is_refused_and_one_around_it_goes() {
        assert_eq!(shell_args("\r\necho a\r\n\n").unwrap(), "/d /s /c \"echo a\"");
        for several in ["cd app\ncargo test", "a\r\nb", "a\rb", "python -c \"x\ny\""] {
            let why = shell_args(several).unwrap_err();
            assert!(why.contains("one line"), "{several:?}: {why}");
        }
    }

    #[test]
    fn a_program_is_found_as_the_file_windows_can_run() {
        let dir = std::env::temp_dir().join(format!("breacher-programs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for file in ["tool", "tool.cmd", "script", "native.exe"] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let path = std::env::join_paths([Path::new("relative"), &dir]).unwrap();
        let found = |program: &str| program_file(program, &path);
        assert_eq!(found("tool"), Some(dir.join("tool.cmd")), "not npm's shell script beside it");
        assert_eq!(found("tool.cmd"), Some(dir.join("tool.cmd")));
        assert_eq!(found("native"), Some(dir.join("native.exe")));
        assert_eq!(found("script"), None, "Windows can't run a file without an extension");
        assert_eq!(found(dir.join("tool").to_str().unwrap()), Some(dir.join("tool.cmd")));
        assert_eq!(found(dir.join("none").to_str().unwrap()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_environment_block_is_sorted_terminated_and_refuses_what_it_cannot_say() {
        let vars = [("path".to_string(), "C:\\bin".to_string()), ("Alpha".to_string(), "1".to_string())];
        let block = String::from_utf16(&env_block(&vars).unwrap()).unwrap();
        assert_eq!(block, "Alpha=1\0path=C:\\bin\0\0");
        assert_eq!(env_block(&[]).unwrap(), vec![0, 0]);
        for bad in [("", "x"), ("A=B", "x"), ("A\0", "x"), ("A", "x\0y")] {
            assert!(env_block(&[(bad.0.to_string(), bad.1.to_string())]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn hidden_variables_are_dropped_whatever_their_case_and_temp_is_the_containers() {
        let vars = [("Anthropic_Api_Key", "sk-secret"), ("PATH", "C:\\bin"), ("tmp", "C:\\Users\\me\\Temp")];
        let vars = vars.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect();
        let env = command_env(vars, &["ANTHROPIC_API_KEY".into()], "C:\\ac\\Temp");
        assert!(!env.iter().any(|(_, v)| v == "sk-secret"), "{env:?}");
        let temps: Vec<&str> =
            env.iter().filter(|(n, _)| n.eq_ignore_ascii_case("tmp")).map(|(_, v)| v.as_str()).collect();
        assert_eq!(temps, ["C:\\ac\\Temp"]);
        assert!(env.contains(&("PATH".into(), "C:\\bin".into())));
    }

    #[test]
    fn only_the_system_variables_and_user_folders_reach_a_command_never_other_secrets() {
        let vars = [
            ("OPENAI_API_KEY", "sk-openai"),
            ("GEMINI_API_KEY", "AIza-gemini"),
            ("GITHUB_TOKEN", "ghp_token"),
            ("AWS_SECRET_ACCESS_KEY", "aws-secret"),
            ("COMPUTERNAME", "BUILD-01"),
            ("USERPROFILE", "C:\\Users\\me"),
            ("SystemRoot", "C:\\Windows"),
            ("ComSpec", "C:\\Windows\\system32\\cmd.exe"),
            ("Path", "C:\\Windows\\system32"),
            ("PATHEXT", ".COM;.EXE;.BAT;.CMD"),
            ("ProgramFiles(x86)", "C:\\Program Files (x86)"),
        ];
        let vars = vars.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect();
        let env = command_env(vars, &["PATHEXT".into()], "C:\\ac\\Temp");
        let names: Vec<&str> = env.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            ["USERPROFILE", "SystemRoot", "ComSpec", "Path", "ProgramFiles(x86)", "TEMP", "TMP"],
            "{env:?}"
        );
    }

    #[test]
    fn paths_that_windows_reads_as_somewhere_else_are_refused() {
        let refused = [
            "..",
            "a/../../b",
            "a\\..\\b",
            "/etc",
            "\\Windows",
            "\\\\server\\share\\x",
            "\\\\?\\C:\\x",
            "C:\\x",
            "C:x",
            "file.txt:secret",
            "file.txt::$DATA",
            "NUL",
            "nul.txt",
            "src/CON",
            "Com1.log",
            "lpt9",
            "COM¹",
            "conout$",
            "AUX .txt",
            "PROGRA~1/x",
            "dir/SECRET~12.TXT",
            "trailing.",
            "trailing ",
            "star*",
            "what?",
            "pipe|x",
            "bell\x07",
        ];
        for path in refused {
            assert!(check_path(path).is_err(), "{path:?} must be refused");
        }
    }

    #[test]
    fn ordinary_paths_pass_normalised() {
        assert_eq!(check_path("").unwrap(), "");
        assert_eq!(check_path("./src//main.rs").unwrap(), "src/main.rs");
        assert_eq!(check_path("src\\lib.rs").unwrap(), "src/lib.rs");
        for fine in ["console.rs", "nullable", "COM10", "lpt", "~backup", "a~b", ".gitignore", "con-fig", "v1.2.3"] {
            assert_eq!(check_path(fine).unwrap(), fine, "{fine:?} must pass");
        }
    }

    #[test]
    fn a_workspace_keeps_one_profile_whatever_its_case() {
        let a = profile_name(Path::new("C:\\Users\\me\\Project"));
        assert_eq!(a, profile_name(Path::new("c:\\users\\ME\\project")));
        assert_ne!(a, profile_name(Path::new("C:\\Users\\me\\Other")));
        assert!(a.len() <= 64 && a.starts_with("breacher.sandbox."));
    }

    #[test]
    fn only_the_last_sandbox_on_a_profile_takes_its_grant_back() {
        let mut users = ProfileUsers::new();
        assert!(users.join("a"), "the first grants");
        assert!(!users.join("a"), "a second tab on the same workspace doesn't grant again");
        assert!(users.join("b"), "another workspace is counted apart");
        assert!(!users.leave("a"), "closing one tab leaves the other its workspace");
        assert!(users.leave("a"), "the last one revokes and deletes");
        assert!(users.join("a"), "after that the next one grants again");
        assert!(users.leave("b"));
    }

    #[test]
    fn every_job_limit_is_requested() {
        let plan = JobPlan::for_limit(Duration::from_secs(120));
        for flag in [
            LIMIT_KILL_ON_JOB_CLOSE,
            LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
            LIMIT_ACTIVE_PROCESS,
            LIMIT_PROCESS_MEMORY,
            LIMIT_PROCESS_TIME,
        ] {
            assert_eq!(plan.flags & flag, flag, "flag {flag:#x} must be set");
        }
        assert_eq!(plan.active_processes, 512);
        assert_eq!(plan.process_memory, 4 * 1024 * 1024 * 1024);
        assert_eq!(plan.process_time_100ns, 120 * 10_000_000);
        assert_eq!(JobPlan::for_limit(Duration::ZERO).process_time_100ns, 10_000_000, "never below a second");
    }
}
