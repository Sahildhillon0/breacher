//! The contract's conformance suite, and the isolation claims of D-172, against the Windows
//! sandbox. They run only on Windows (the `windows-latest` CI job); nowhere else is there an
//! AppContainer to test.

#![cfg(windows)]

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use breacher_contracts::{ActionId, OpenTerminal, Outcome, Sandbox, SandboxAction, TerminalEvent, TerminalSize};
use breacher_sandbox::JobLimits;
use breacher_sandbox::windows::{WindowsConfig, WindowsSandbox};

/// A fresh folder under the temp directory, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("breacher-win-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create scratch");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sandbox(root: &std::path::Path, hidden_env: Vec<String>) -> WindowsSandbox {
    WindowsSandbox::new(WindowsConfig {
        root: root.to_path_buf(),
        hidden_env,
        jobs: JobLimits::default(),
        checkpoints: None,
    })
    .expect("the Windows sandbox starts")
}

async fn exec(sandbox: &WindowsSandbox, command: &str) -> (Option<i32>, String) {
    let action =
        SandboxAction::Exec { command: command.into(), cwd: None, timeout_ms: Some(30_000), background: false };
    match sandbox.execute(ActionId::new("t"), action).await.expect("execute").outcome {
        Outcome::Exec { exit_code, stdout, stderr } => (exit_code, format!("{stdout}{stderr}")),
        other => panic!("expected an exec outcome, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn windows_sandbox_conforms() {
    let scratches = Mutex::new(Vec::new());
    breacher_contracts::conformance::sandbox::run(|| -> WindowsSandbox {
        let scratch = Scratch::new("conformance");
        let sandbox = sandbox(&scratch.0, Vec::new());
        scratches.lock().unwrap().push(scratch);
        sandbox
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_cannot_read_or_write_outside_the_workspace() {
    let workspace = Scratch::new("inside");
    let outside = Scratch::new("outside");
    let secret = outside.0.join("secret.txt");
    std::fs::write(&secret, "outside-secret").expect("write outside");
    let sandbox = sandbox(&workspace.0, Vec::new());

    let (_, read) = exec(&sandbox, &format!("type \"{}\"", secret.display())).await;
    assert!(!read.contains("outside-secret"), "a command read a file outside the workspace: {read}");
    let planted = outside.0.join("planted.txt");
    exec(&sandbox, &format!("echo x> \"{}\"", planted.display())).await;
    assert!(!planted.exists(), "a command wrote outside the workspace");

    let (code, inside) = exec(&sandbox, "echo inside> made.txt && type made.txt").await;
    assert_eq!((code, inside.trim()), (Some(0), "inside"), "the workspace itself must be writable");
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_get_only_the_system_variables_and_never_a_hidden_one() {
    let workspace = Scratch::new("env");
    // Hidden: one on the list that `cmd` doesn't make up itself (it does `PATHEXT`).
    let sandbox = sandbox(&workspace.0, vec!["PROCESSOR_REVISION".into()]);
    // `cmd` leaves a variable it doesn't have as written.
    let (code, out) = exec(&sandbox, "echo [%COMPUTERNAME%][%PROCESSOR_REVISION%][%SystemRoot%]").await;
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("[%COMPUTERNAME%][%PROCESSOR_REVISION%]"),
        "a variable not on the list or a hidden one reached a command: {out}"
    );
    assert!(!out.contains("[%SystemRoot%]"), "the system variables must reach a command: {out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_cannot_reach_the_hosts_loopback() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listen");
    listener.set_nonblocking(true).expect("nonblocking");
    let url = format!("http://127.0.0.1:{}/", listener.local_addr().expect("address").port());
    let curl = PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot")).join("System32").join("curl.exe");
    assert!(curl.is_file(), "the test needs {}", curl.display());

    // The control: from the host, the listener is reached.
    let _ = std::process::Command::new(&curl).args(["-s", "-m", "5", &url]).output().expect("run curl on the host");
    assert!(listener.accept().is_ok(), "the host itself couldn't reach the listener, so the test proves nothing");

    let workspace = Scratch::new("net");
    let sandbox = sandbox(&workspace.0, Vec::new());
    let (code, out) = exec(&sandbox, &format!("curl.exe -s -m 5 {url}")).await;
    assert!(matches!(code, Some(c) if c > 0 && c != 9009), "curl must run and fail in the sandbox: {code:?} {out}");
    match listener.accept() {
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
        other => panic!("a command reached the host's loopback: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_job_kills_the_processes_it_started() {
    let workspace = Scratch::new("tree");
    let tick = workspace.0.join("tick.txt");
    let sandbox = sandbox(&workspace.0, Vec::new());
    // The shell starts a second `cmd`, which appends to the file for ever.
    let command = "cmd /d /c \"for /l %i in (0,0,1) do @echo x>> tick.txt\"".to_string();
    let action = SandboxAction::Exec { command, cwd: None, timeout_ms: Some(60_000), background: true };
    let job = match sandbox.execute(ActionId::new("t"), action).await.expect("execute").outcome {
        Outcome::Started { job } => job,
        other => panic!("expected a started job, got {other:?}"),
    };
    let len = || std::fs::metadata(&tick).map(|m| m.len()).unwrap_or(0);
    let started = std::time::Instant::now();
    while len() == 0 {
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "the job never wrote its file");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    sandbox.execute(ActionId::new("t"), SandboxAction::JobStop { job }).await.expect("stop");
    let after = len();
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(len(), after, "a process the job started kept running after the job was stopped");
}

/// A child holding the output can't keep a command waiting until its limit, and one that does run
/// into its limit answers with what it had printed.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_ends_with_its_tree_and_keeps_its_output() {
    let workspace = Scratch::new("leftovers");
    let sandbox = sandbox(&workspace.0, Vec::new());
    let run = |command: &str, timeout_ms| {
        let action =
            SandboxAction::Exec { command: command.into(), cwd: None, timeout_ms: Some(timeout_ms), background: false };
        sandbox.execute(ActionId::new("t"), action)
    };
    // `ping` has no network here, so a loop stands in for the server.
    let forever = "for /l %i in (0,0,1) do @rem";
    let started = std::time::Instant::now();
    let left = run(&format!("start /b cmd /d /c \"{forever}\" & echo quick"), 20_000).await.expect("execute");
    let Outcome::Exec { exit_code, stdout, .. } = &left.outcome else { panic!("{left:?}") };
    assert!(*exit_code == Some(0) && stdout.contains("quick"), "{left:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "the command waited for its child");

    let slow = run(&format!("echo building& {forever}"), 1500).await.expect("an answer");
    let Outcome::Exec { exit_code, stdout, .. } = &slow.outcome else { panic!("{slow:?}") };
    assert_eq!((*exit_code, stdout.trim()), (None, "building"));
    assert!(slow.warnings.iter().any(|w| w.contains("time limit")), "{slow:?}");

    let lines = run("echo one\necho two", 20_000).await.expect("execute");
    assert!(matches!(&lines.outcome, Outcome::Failed { message } if message.contains("one line")), "{lines:?}");
}

/// Reads a terminal's events until its output contains `want` (20 s at most).
async fn shown(events: &mut futures::stream::BoxStream<'static, TerminalEvent>, want: &str) -> String {
    use futures::StreamExt;
    let mut seen = String::new();
    let wait = async {
        while !seen.contains(want) {
            match events.next().await {
                Some(TerminalEvent::Output(bytes)) => seen.push_str(&String::from_utf8_lossy(&bytes)),
                other => panic!("the terminal ended before {want:?}: {other:?} after {seen:?}"),
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), wait).await.unwrap_or_else(|_| panic!("no {want:?}"));
    seen
}

/// The `ctrl+t` terminal (D-183) is in the container like the commands: it can't read outside
/// the workspace, doesn't see a hidden variable, says it is the sandbox, and what it started
/// ends when it is closed.
#[tokio::test(flavor = "multi_thread")]
async fn the_terminal_is_confined_like_the_commands() {
    let workspace = Scratch::new("term");
    let outside = Scratch::new("term-outside");
    let secret = outside.0.join("secret.txt");
    std::fs::write(&secret, "outside-secret").expect("write outside");
    let sandbox = sandbox(&workspace.0, vec!["PROCESSOR_REVISION".into()]);
    let OpenTerminal { terminal, mut events } =
        sandbox.open_terminal(TerminalSize { cols: 100, rows: 30 }).await.expect("open the terminal");
    let line = format!(
        "type \"{}\" > read.txt 2>&1& echo [%PROCESSOR_REVISION%]> env.txt& start /b cmd /d /c \"for /l %i in (0,0,1) do @echo x>> tick.txt\"& echo ready-^7\r",
        secret.display()
    );
    terminal.write(line.as_bytes()).await.expect("write");
    let seen = shown(&mut events, "ready-7").await;
    assert!(seen.contains("sandbox "), "the prompt must say it is the sandbox: {seen:?}");
    let read = std::fs::read_to_string(workspace.0.join("read.txt")).unwrap_or_default();
    assert!(!read.contains("outside-secret"), "the terminal read a file outside the workspace: {read}");
    assert_eq!(std::fs::read_to_string(workspace.0.join("env.txt")).unwrap().trim(), "[%PROCESSOR_REVISION%]");

    let tick = workspace.0.join("tick.txt");
    let len = || std::fs::metadata(&tick).map(|m| m.len()).unwrap_or(0);
    let started = std::time::Instant::now();
    while len() == 0 {
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "the background child never wrote");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    terminal.close().await.expect("close");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let after = len();
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(len(), after, "a process the terminal started outlived it");
}
