//! Cloud accounts (D-114): Breacher stores only the name of the user's own cloud profile and asks
//! the cloud's own command-line tool for short-lived credentials when a brain needs them. They
//! are held in memory, never stored.
//!
//! - Amazon Bedrock: `aws configure export-credentials --profile <p> --format process` (AWS
//!   CLI 2.9 or later): the profile's keys, temporary ones with a session token and an expiry
//!   for SSO and assumed roles.
//! - Google Vertex AI: `gcloud auth print-access-token --configuration=<p> --quiet`: an access
//!   token for the gcloud sign-in of that configuration (an hour, by default).
//! - Azure / Microsoft Foundry: `az account get-access-token --scope https://ai.azure.com/.default
//!   --output json [--tenant <p>]`: a Microsoft Entra ID token, for the tenant named, or the
//!   signed-in default for the profile `default`.
//!
//! Each runs with a fixed argument list, no shell, no input and a time limit; the profile name
//! is the only argument from the user, and it is checked against a strict alphabet first, since
//! on Windows `gcloud` and `az` are batch files that `cmd.exe` runs.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use breacher_contracts::{CloudSession, ProviderId, Secret, Timestamp};
use serde_json::Value;
use tokio::io::AsyncReadExt;

/// The provider id of Amazon Bedrock accounts.
pub const BEDROCK: &str = "bedrock";
/// The provider id of Google Vertex AI accounts.
pub const VERTEX: &str = "vertex";
/// The provider id of Azure / Microsoft Foundry accounts.
pub const AZURE: &str = "azure";

/// The Entra ID scope for Azure OpenAI and Foundry data-plane calls, on both
/// `*.openai.azure.com` and `*.services.ai.azure.com` (the older `cognitiveservices` scope is
/// called legacy).
pub const AZURE_SCOPE: &str = "https://ai.azure.com/.default";

/// How long a cloud tool may take: an SSO or sign-in refresh can be slow, but a tool waiting on
/// something must not hold the step for ever.
const RUN_TIMEOUT: Duration = Duration::from_secs(60);

/// The most of a tool's output that is read.
const MAX_OUTPUT: usize = 64 * 1024;

/// Where a cloud account's session comes from. One per cloud provider.
#[async_trait]
pub trait CloudSource: Send + Sync {
    /// The provider whose accounts these are.
    fn provider(&self) -> ProviderId;

    /// A session for the profile. The error is in words, for the user, and never contains a
    /// secret.
    async fn session(&self, profile: &str) -> Result<CloudSession, String>;
}

/// What a program printed and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    /// The exit code; `None` when a signal ended it.
    pub status: Option<i32>,
    /// What it wrote to stdout.
    pub stdout: Vec<u8>,
    /// What it wrote to stderr.
    pub stderr: Vec<u8>,
}

/// Why a program didn't run to the end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    /// It isn't installed, or isn't on `PATH`.
    NotFound,
    /// It took longer than the time limit, and was stopped.
    TimedOut,
    /// It couldn't be started: why.
    Other(String),
}

/// Runs a program: no shell, no input, a fixed argument list, a time limit. Tests use a fake.
#[async_trait]
pub trait Runner: Send + Sync {
    /// Runs `program` with `args`.
    async fn run(&self, program: &str, args: &[String]) -> Result<RunOutput, RunError>;
}

/// The real thing: `tokio::process`, stopped (and killed) at the time limit or when dropped.
#[derive(Debug, Default)]
pub struct ProcessRunner;

#[async_trait]
impl Runner for ProcessRunner {
    async fn run(&self, program: &str, args: &[String]) -> Result<RunOutput, RunError> {
        run_for(program, args, RUN_TIMEOUT).await
    }
}

async fn run_for(program: &str, args: &[String], limit: Duration) -> Result<RunOutput, RunError> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = command.spawn().map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => RunError::NotFound,
        _ => RunError::Other(err.to_string()),
    })?;
    match tokio::time::timeout(limit, Running(Some(child)).output()).await {
        Err(_) => Err(RunError::TimedOut),
        Ok(output) => output.map_err(|err| RunError::Other(err.to_string())),
    }
}

/// A tool while it runs. On Windows `gcloud.cmd` and `az.cmd` are run by a `cmd.exe` that starts
/// the real program, so dropping this ends that program too.
struct Running(Option<tokio::process::Child>);

impl Running {
    async fn output(mut self) -> std::io::Result<RunOutput> {
        let gone = || std::io::Error::other("its output couldn't be read");
        let child = self.0.as_mut().ok_or_else(gone)?;
        let (mut out, mut err) = (child.stdout.take().ok_or_else(gone)?, child.stderr.take().ok_or_else(gone)?);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        tokio::try_join!(out.read_to_end(&mut stdout), err.read_to_end(&mut stderr))?;
        let status = child.wait().await?;
        Ok(RunOutput { status: status.code(), stdout: cap(stdout), stderr: cap(stderr) })
    }
}

#[cfg(windows)]
impl Drop for Running {
    fn drop(&mut self) {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        // Without an id it has ended, and its id may be another process's by now.
        let Some(child) = self.0.take() else { return };
        let Some(pid) = child.id() else { return };
        let windows = std::env::var("SYSTEMROOT").unwrap_or_else(|_| r"C:\Windows".into());
        let killer = Command::new(format!(r"{windows}\System32\taskkill.exe"))
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        // `taskkill` finds the others through `cmd.exe`, so that is only dropped (and killed)
        // after it; on a thread, since a drop must not block.
        let Ok(mut killer) = killer else { return };
        let _ = std::thread::Builder::new().name("end-cloud-tool".into()).spawn(move || {
            let _ = killer.wait();
            drop(child);
        });
    }
}

fn cap(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.truncate(MAX_OUTPUT);
    bytes
}

/// Which cloud's tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Aws,
    Gcloud,
    Az,
}

impl Tool {
    fn provider(self) -> &'static str {
        match self {
            Self::Aws => BEDROCK,
            Self::Gcloud => VERTEX,
            Self::Az => AZURE,
        }
    }

    /// The program to run. On Windows, `gcloud` and `az` are batch files, which `Command`
    /// finds only by their full name.
    fn program(self) -> &'static str {
        match self {
            Self::Aws => "aws",
            Self::Gcloud if cfg!(windows) => "gcloud.cmd",
            Self::Gcloud => "gcloud",
            Self::Az if cfg!(windows) => "az.cmd",
            Self::Az => "az",
        }
    }

    /// Its name and how to get it, for the user.
    fn named(self) -> &'static str {
        match self {
            Self::Aws => "the AWS CLI (`aws`, version 2.9 or later)",
            Self::Gcloud => "the Google Cloud CLI (`gcloud`)",
            Self::Az => "the Azure CLI (`az`)",
        }
    }

    fn args(self, profile: &str) -> Vec<String> {
        let args: Vec<String> = match self {
            Self::Aws => vec![
                "configure".into(),
                "export-credentials".into(),
                "--profile".into(),
                profile.into(),
                "--format".into(),
                "process".into(),
            ],
            Self::Gcloud => {
                vec!["auth".into(), "print-access-token".into(), format!("--configuration={profile}"), "--quiet".into()]
            }
            Self::Az => {
                let mut args = vec![
                    "account".into(),
                    "get-access-token".into(),
                    "--scope".into(),
                    AZURE_SCOPE.into(),
                    "--output".into(),
                    "json".into(),
                ];
                if profile != "default" {
                    args.extend(["--tenant".into(), profile.into()]);
                }
                args
            }
        };
        args
    }

    /// What to run when the tool says no.
    fn sign_in(self, profile: &str) -> String {
        match self {
            Self::Aws => format!("for an SSO profile, run `aws sso login --profile {profile}`"),
            Self::Gcloud => format!("run `gcloud auth login --configuration={profile}`"),
            Self::Az if profile == "default" => "run `az login`".into(),
            Self::Az => format!("run `az login --tenant {profile}`"),
        }
    }

    fn parse(self, stdout: &str) -> Result<CloudSession, String> {
        match self {
            Self::Aws => parse_aws(stdout),
            Self::Gcloud => parse_gcloud(stdout),
            Self::Az => parse_az(stdout),
        }
    }
}

/// A cloud's own command-line tool, as a [`CloudSource`].
pub struct CloudCli {
    tool: Tool,
    runner: Arc<dyn Runner>,
}

impl std::fmt::Debug for CloudCli {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudCli").field("tool", &self.tool).finish_non_exhaustive()
    }
}

impl CloudCli {
    /// Amazon Bedrock, through the AWS CLI.
    pub fn aws(runner: Arc<dyn Runner>) -> Self {
        Self { tool: Tool::Aws, runner }
    }

    /// Google Vertex AI, through the Google Cloud CLI.
    pub fn gcloud(runner: Arc<dyn Runner>) -> Self {
        Self { tool: Tool::Gcloud, runner }
    }

    /// Azure / Microsoft Foundry, through the Azure CLI.
    pub fn az(runner: Arc<dyn Runner>) -> Self {
        Self { tool: Tool::Az, runner }
    }

    /// All three, running real programs.
    pub fn all() -> Vec<Arc<dyn CloudSource>> {
        let runner: Arc<dyn Runner> = Arc::new(ProcessRunner);
        vec![Arc::new(Self::aws(runner.clone())), Arc::new(Self::gcloud(runner.clone())), Arc::new(Self::az(runner))]
    }
}

#[async_trait]
impl CloudSource for CloudCli {
    fn provider(&self) -> ProviderId {
        ProviderId::new(self.tool.provider())
    }

    async fn session(&self, profile: &str) -> Result<CloudSession, String> {
        check_profile(profile)?;
        let tool = self.tool;
        let output = self.runner.run(tool.program(), &tool.args(profile)).await.map_err(|err| match err {
            RunError::NotFound => {
                format!("{} isn't installed or isn't on PATH; Breacher reads the profile with it", tool.named())
            }
            RunError::TimedOut => format!("{} took more than a minute, and was stopped", tool.named()),
            RunError::Other(why) => format!("{} couldn't be started: {why}", tool.named()),
        })?;
        if output.status != Some(0) {
            let said = last_line(&output.stderr);
            let said = if said.is_empty() { String::new() } else { format!(": {said}") };
            return Err(format!(
                "{} gave no credentials for the profile `{profile}`{said} ({})",
                tool.named(),
                tool.sign_in(profile)
            ));
        }
        let stdout = String::from_utf8(output.stdout)
            .map_err(|_| format!("{} printed something that isn't text", tool.named()))?;
        tool.parse(&stdout).map_err(|why| format!("{} printed {why}", tool.named()))
    }
}

/// A profile name the tools take, and nothing a shell or `cmd.exe` would read as more than a
/// name: letters, digits and `. _ - @ +`, at most 128.
pub fn check_profile(profile: &str) -> Result<(), String> {
    let fits = !profile.is_empty()
        && profile.len() <= 128
        && !profile.starts_with('-')
        && profile.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | '+'));
    if fits {
        Ok(())
    } else {
        Err(format!(
            "`{}` isn't a profile name Breacher passes on: use letters, digits and . _ - @ + (at most 128, not starting with -)",
            profile.chars().filter(|c| !c.is_control()).take(64).collect::<String>()
        ))
    }
}

/// The last line a tool wrote to stderr, short and printable.
fn last_line(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text.lines().map(str::trim).rfind(|line| !line.is_empty()).unwrap_or_default();
    line.chars().filter(|c| !c.is_control()).take(300).collect()
}

/// `{"Version": 1, "AccessKeyId", "SecretAccessKey", "SessionToken"?, "Expiration"?}`.
fn parse_aws(stdout: &str) -> Result<CloudSession, String> {
    let value: Value =
        serde_json::from_str(stdout).map_err(|_| "something that isn't the credentials JSON".to_string())?;
    if value["Version"].as_u64() != Some(1) {
        return Err("credentials in a format Breacher doesn't know (not `Version: 1`)".into());
    }
    let text = |field: &str| value[field].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let (Some(access_key_id), Some(secret_access_key)) = (text("AccessKeyId"), text("SecretAccessKey")) else {
        return Err("credentials without an access key".into());
    };
    let expires_at = match text("Expiration") {
        None => None,
        Some(at) => Some(rfc3339(&at).ok_or_else(|| format!("an expiry Breacher can't read (`{at}`)"))?),
    };
    Ok(CloudSession::Aws {
        access_key_id: Secret::new(access_key_id),
        secret_access_key: Secret::new(secret_access_key),
        session_token: text("SessionToken").map(Secret::new),
        expires_at,
    })
}

/// One line: the token. Its expiry isn't printed.
fn parse_gcloud(stdout: &str) -> Result<CloudSession, String> {
    let token = stdout.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return Err("something that isn't one access token".into());
    }
    Ok(CloudSession::Bearer { token: Secret::new(token), expires_at: None })
}

/// `{"accessToken", "expires_on" (POSIX seconds, UTC), ...}`.
fn parse_az(stdout: &str) -> Result<CloudSession, String> {
    let value: Value = serde_json::from_str(stdout).map_err(|_| "something that isn't the token JSON".to_string())?;
    let token = value["accessToken"].as_str().filter(|t| !t.is_empty()).ok_or("a token JSON without a token")?;
    let expires_on = match &value["expires_on"] {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    };
    Ok(CloudSession::Bearer {
        token: Secret::new(token),
        expires_at: expires_on.map(|s| Timestamp(s.saturating_mul(1_000))),
    })
}

/// An RFC 3339 / ISO 8601 date-time with an offset (`2026-12-04T05:00:00+00:00`, `…Z`, with or
/// without fractions of a second), as milliseconds since the epoch.
fn rfc3339(text: &str) -> Option<Timestamp> {
    let (date, time) = text.split_once(['T', 't', ' '])?;
    let mut ymd = date.split('-');
    let (year, month, day): (i64, u32, u32) =
        (ymd.next()?.parse().ok()?, ymd.next()?.parse().ok()?, ymd.next()?.parse().ok()?);
    if ymd.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (clock, offset_ms) = if let Some(clock) = time.strip_suffix(['Z', 'z']) {
        (clock, 0)
    } else {
        let at = time.rfind(['+', '-'])?;
        let (clock, offset) = time.split_at(at);
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        let (hours, minutes) = offset[1..].split_once(':')?;
        let (hours, minutes): (i64, i64) = (hours.parse().ok()?, minutes.parse().ok()?);
        (clock, sign * (hours * 60 + minutes) * 60_000)
    };
    let (whole, fraction) = clock.split_once('.').unwrap_or((clock, ""));
    let mut hms = whole.split(':');
    let (hour, minute, second): (i64, i64, i64) =
        (hms.next()?.parse().ok()?, hms.next()?.parse().ok()?, hms.next()?.parse().ok()?);
    if hms.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    if !fraction.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let millis: i64 = format!("{fraction:0<3}")[..3].parse().ok()?;
    let days = days_from_civil(year, month, day);
    let ms = ((days * 24 + hour) * 60 + minute) * 60_000 + second * 1_000 + millis - offset_ms;
    u64::try_from(ms).ok().map(Timestamp)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Answers every run with `answer`, and keeps what it was asked to run.
    struct Fake {
        answer: Result<RunOutput, RunError>,
        ran: Mutex<Vec<(String, Vec<String>)>>,
    }

    impl Fake {
        fn new(answer: Result<RunOutput, RunError>) -> Arc<Self> {
            Arc::new(Self { answer, ran: Mutex::default() })
        }

        fn printing(status: i32, stdout: &str, stderr: &str) -> Arc<Self> {
            Self::new(Ok(RunOutput { status: Some(status), stdout: stdout.into(), stderr: stderr.into() }))
        }
    }

    #[async_trait]
    impl Runner for Fake {
        async fn run(&self, program: &str, args: &[String]) -> Result<RunOutput, RunError> {
            self.ran.lock().unwrap().push((program.into(), args.to_vec()));
            self.answer.clone()
        }
    }

    fn block<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(future)
    }

    #[test]
    fn aws_keys_come_from_export_credentials_with_their_expiry() {
        let fake = Fake::printing(
            0,
            r#"{"Version": 1, "AccessKeyId": "ASIATESTKEYID", "SecretAccessKey": "test-secret-not-real", "SessionToken": "test-session-not-real", "Expiration": "2026-12-04T06:30:00+00:00"}"#,
            "",
        );
        let session = block(CloudCli::aws(fake.clone()).session("work")).unwrap();
        let CloudSession::Aws { access_key_id, secret_access_key, session_token, expires_at } = session else {
            panic!()
        };
        assert_eq!(
            (access_key_id.expose(), secret_access_key.expose(), session_token.unwrap().expose()),
            ("ASIATESTKEYID", "test-secret-not-real", "test-session-not-real")
        );
        assert_eq!(expires_at, Some(Timestamp(1_796_365_800_000)), "2026-12-04T06:30:00Z");
        let ran = fake.ran.lock().unwrap().clone();
        assert_eq!(
            ran,
            vec![(
                "aws".into(),
                ["configure", "export-credentials", "--profile", "work", "--format", "process"]
                    .map(String::from)
                    .to_vec()
            )]
        );
    }

    #[test]
    fn long_term_aws_keys_have_no_expiry_and_a_bad_answer_is_said() {
        let fake = Fake::printing(0, r#"{"Version": 1, "AccessKeyId": "AKIA", "SecretAccessKey": "s"}"#, "");
        let session = block(CloudCli::aws(fake).session("default")).unwrap();
        assert!(matches!(session, CloudSession::Aws { session_token: None, expires_at: None, .. }));
        let fake = Fake::printing(0, r#"{"Version": 2}"#, "");
        assert!(block(CloudCli::aws(fake).session("default")).unwrap_err().contains("Version: 1"));
        let fake = Fake::printing(0, "not json", "");
        assert!(block(CloudCli::aws(fake).session("default")).unwrap_err().contains("isn't the credentials JSON"));
    }

    #[test]
    fn a_tool_that_says_no_is_said_with_how_to_sign_in() {
        let fake =
            Fake::printing(253, "", "\nError when retrieving token from sso: Token has expired and refresh failed\n");
        let err = block(CloudCli::aws(fake).session("sso-dev")).unwrap_err();
        assert!(err.contains("Token has expired") && err.contains("aws sso login --profile sso-dev"), "{err}");
        let err = block(CloudCli::gcloud(Fake::new(Err(RunError::NotFound))).session("default")).unwrap_err();
        assert!(err.contains("`gcloud`") && err.contains("isn't installed"), "{err}");
        let err = block(CloudCli::az(Fake::new(Err(RunError::TimedOut))).session("default")).unwrap_err();
        assert!(err.contains("more than a minute"), "{err}");
    }

    #[test]
    fn gcloud_prints_a_token_for_the_configuration() {
        let fake = Fake::printing(0, "ya29.test-token-not-real\n", "");
        let session = block(CloudCli::gcloud(fake.clone()).session("work")).unwrap();
        assert!(
            matches!(&session, CloudSession::Bearer { token, expires_at: None } if token.expose() == "ya29.test-token-not-real")
        );
        let (program, args) = fake.ran.lock().unwrap()[0].clone();
        assert_eq!(program, if cfg!(windows) { "gcloud.cmd" } else { "gcloud" });
        assert_eq!(args, ["auth", "print-access-token", "--configuration=work", "--quiet"]);
        let fake = Fake::printing(0, "two words\n", "");
        assert!(block(CloudCli::gcloud(fake).session("work")).is_err());
    }

    #[test]
    fn az_asks_for_the_foundry_scope_and_a_tenant_only_when_named() {
        let json = r#"{"accessToken": "eyJ0-test-not-real", "expiresOn": "2026-12-04 07:00:00.000000", "expires_on": 1796367600, "tenant": "t", "tokenType": "Bearer"}"#;
        let fake = Fake::printing(0, json, "");
        let session = block(CloudCli::az(fake.clone()).session("default")).unwrap();
        assert!(matches!(&session, CloudSession::Bearer { expires_at: Some(Timestamp(1_796_367_600_000)), .. }));
        let fake2 = Fake::printing(0, json, "");
        block(CloudCli::az(fake2.clone()).session("contoso.onmicrosoft.com")).unwrap();
        let args = |fake: &Fake| fake.ran.lock().unwrap()[0].1.clone();
        assert_eq!(args(&fake), ["account", "get-access-token", "--scope", AZURE_SCOPE, "--output", "json"]);
        assert_eq!(&args(&fake2)[6..], ["--tenant", "contoso.onmicrosoft.com"]);
    }

    #[test]
    fn a_profile_name_that_could_be_more_than_a_name_is_never_run() {
        for bad in ["", "-x", "a b", "a&b", "a|calc", "a\"b", "a;b", "a%PATH%", "a\nb", &"x".repeat(129)] {
            let fake = Fake::printing(0, "", "");
            assert!(block(CloudCli::az(fake.clone()).session(bad)).is_err(), "{bad:?}");
            assert!(fake.ran.lock().unwrap().is_empty(), "{bad:?} must not reach the tool");
        }
        for good in ["default", "work-prod", "my.profile_1", "user@example.com", "a+b"] {
            assert!(check_profile(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn the_real_runner_says_a_missing_program_and_reads_exit_codes() {
        let missing = block(ProcessRunner.run("breacher-no-such-cloud-tool-7f3a", &[]));
        assert_eq!(missing, Err(RunError::NotFound));
        #[cfg(unix)]
        {
            assert_eq!(block(ProcessRunner.run("true", &[])).unwrap().status, Some(0));
            assert_eq!(block(ProcessRunner.run("false", &[])).unwrap().status, Some(1));
        }
    }

    /// `gcloud` and `az` are batch files on Windows: the program `cmd.exe` started must go too.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_batch_file_that_is_stopped_or_dropped_takes_the_program_it_started_with_it() {
        let dir = std::env::temp_dir().join(format!("breacher-accounts-cloud-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let started = |pid: &std::path::Path| std::fs::read_to_string(pid).ok()?.trim().parse::<u32>().ok();
        for (name, limit) in [("stopped", Duration::from_secs(10)), ("dropped", Duration::from_secs(600))] {
            let (batch, pid_file) = (dir.join(format!("{name}.cmd")), dir.join(format!("{name}.pid")));
            let script = format!(
                "@powershell -NoProfile -NonInteractive -Command \"[IO.File]::WriteAllText('{}', [string]$PID); \
                 Start-Sleep 120\"\r\n",
                pid_file.display()
            );
            std::fs::write(&batch, script).unwrap();
            let program = batch.display().to_string();
            let run = tokio::spawn(async move { run_for(&program, &[], limit).await });
            let pid = loop {
                if let Some(pid) = started(&pid_file) {
                    break pid;
                }
                assert!(!run.is_finished(), "{name}: it ended before it started anything");
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            if name == "dropped" {
                run.abort();
                assert!(run.await.unwrap_err().is_cancelled());
            } else {
                assert_eq!(run.await.unwrap(), Err(RunError::TimedOut));
            }
            let alive = || {
                let listed = std::process::Command::new("tasklist")
                    .args(["/NH", "/FO", "CSV", "/FI", &format!("PID eq {pid}")])
                    .output()
                    .unwrap();
                String::from_utf8_lossy(&listed.stdout).contains(&format!("\"{pid}\""))
            };
            let mut tries = 0;
            while alive() {
                tries += 1;
                assert!(tries < 50, "{name}: the program it started still runs");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dates_are_read_with_their_offset() {
        assert_eq!(rfc3339("1970-01-01T00:00:00Z"), Some(Timestamp(0)));
        assert_eq!(rfc3339("2026-12-04T06:30:00+00:00"), Some(Timestamp(1_796_365_800_000)));
        assert_eq!(rfc3339("2026-12-04T12:00:00.250+05:30"), Some(Timestamp(1_796_365_800_250)));
        assert_eq!(rfc3339("2024-02-29T00:00:00Z"), Some(Timestamp(1_709_164_800_000)), "a leap day");
        assert_eq!(rfc3339("2026-12-04T06:30:00"), None, "no offset: not guessed");
        assert_eq!(rfc3339("2026-13-04T06:30:00Z"), None);
    }
}
