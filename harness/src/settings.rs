//! What the user asked for on the command line and in the environment. Only the harness reads
//! these (D-007); modules get typed values.

use breacher_brain::Effort;
use breacher_contracts::Secret;

pub(crate) const USAGE: &str = "\
Usage: breacher [--continue] [--fake] [--attach | --serve | --stop]
       breacher acp [--fake]
       breacher doctor
       breacher update
       breacher --export <session> [--verify <file>]
       breacher run --ci --task <text|file> [--fake] [--events <file>] [--output <dir>]
                 [--provider anthropic|gemini|openai|mistral|groq]
                 [--steps N] [--tokens N] [--minutes N] [--cost-usd N] [--allow-edits]

  --continue   Resume the latest conversation started in this directory (a new one if there
               is none).
               ctrl-s lists every session.
  --fake       Use the scripted Stage 2 brain: no API key, no network. Nothing is saved to
               your history.
  --attach     Attach to the background service (starting it if it isn't running).
  --serve      Run the background service in this terminal: it hosts the sessions and
               outlives the TUI (breacher --stop ends it).
  --stop       End the background service and its sessions.
  --export <session>
               Write a stored session's audit export (hash-chained JSONL, Markdown and HTML)
               to the exports directory, and say where. ctrl-e in the session list does the
               same, /export for the open session.
  --verify <file>
               Check an exported JSONL audit log's hash chain (a removed or edited line shows).
  doctor       Check this machine's setup (config, data, sandbox, accounts, git) and say
               what to fix. Sets nothing up (see the quick start).
  update       Install the latest release over this copy (checked against its SHA256SUMS),
               or say how when a package manager installed it.
  -h, --help   Show this help.
  -V, --version

  Run inside a TUI attached to the service: ctrl-q detaches (the sessions keep running),
  ctrl-c twice quits the TUI too (the service keeps running), breacher --stop ends it.

Environment:
  ANTHROPIC_API_KEY, GEMINI_API_KEY, OPENAI_API_KEY, MISTRAL_API_KEY, GROQ_API_KEY
                      Use this key for that provider (read-only; never saved).
                      GOOGLE_API_KEY is not read: it is often another Google service's key.
  BREACHER_MODEL         Model to use (Claude default: claude-sonnet-5-5; required for other CI providers).
  BREACHER_EFFORT        low | medium | high | xhigh | max (default: the model's own).
  BREACHER_LOG           Log level: error | warn | info | debug | trace (default: info).
  BREACHER_NOTIFY        When a job or a turn finishes while you're away: desktop (a desktop
                      notification and the bell; the default) | bell | off (the status bar's
                      badge only).
  BREACHER_NO_UPDATE_CHECK
                      Set (to anything but 0) to stop the daily check for a new release.
  NO_COLOR            Turn colour off.";

/// Settings for one run.
#[derive(Debug, Default)]
pub(crate) struct Settings {
    pub(crate) acp: bool,
    /// `breacher doctor`: check the setup and say what to fix (Stage 17, D-186).
    pub(crate) doctor: bool,
    /// `breacher update`: install the latest release (Stage 17, D-189).
    pub(crate) update: bool,
    pub(crate) run: Option<Box<crate::ci::Run>>,
    /// Use the scripted brain instead of a real model.
    pub(crate) fake: bool,
    /// Resume the latest session for the current directory (`--continue`).
    pub(crate) resume_latest: bool,
    /// Attach to the background service (`--attach`), or start the service (`--serve`), or end
    /// it (`--stop`) (Stage 13, D-151).
    pub(crate) attach: bool,
    pub(crate) serve: bool,
    pub(crate) stop: bool,
    /// A stored session to export the audit of, without the TUI (Stage 14).
    pub(crate) export: Option<String>,
    /// An exported JSONL audit file to check the chain of (Stage 14).
    pub(crate) verify: Option<std::path::PathBuf>,
    /// Model override.
    pub(crate) model: Option<String>,
    /// Effort override.
    pub(crate) effort: Option<Effort>,
    /// Keys from the environment, by provider, trimmed (a pasted trailing newline is common).
    pub(crate) env_keys: Vec<(&'static str, Secret)>,
    /// Context7's key from `CONTEXT7_API_KEY`, trimmed. Not a model provider's, so apart from `env_keys`.
    pub(crate) docs_key: Option<Secret>,
    /// What fires when a job or turn finishes while the user is away (`BREACHER_NOTIFY`).
    pub(crate) notify: crate::notify::Channels,
}

/// The environment variable each provider's key is read from (D-102). `GOOGLE_API_KEY` is left
/// alone: it is often a key for another Google service, which shouldn't go to Gemini unasked.
pub(crate) const ENV_VARS: [(&str, &str); 5] = [
    ("anthropic", "ANTHROPIC_API_KEY"),
    ("gemini", "GEMINI_API_KEY"),
    ("openai", "OPENAI_API_KEY"),
    ("mistral", "MISTRAL_API_KEY"),
    ("groq", "GROQ_API_KEY"),
];

/// The environment variable Context7's key is read from.
pub(crate) const DOCS_VAR: &str = "CONTEXT7_API_KEY";

/// What the command line asks for.
#[derive(Debug)]
pub(crate) enum Parsed {
    Run(Settings),
    Help,
    Version,
}

/// Reads the arguments (without the program name) and the environment.
pub(crate) fn parse(
    args: impl IntoIterator<Item = String>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Parsed, String> {
    let mut settings = Settings::default();
    let mut args = args.into_iter().peekable();
    if args.next_if(|arg| arg == "acp").is_some() {
        settings.acp = true;
        for flag in args.by_ref() {
            match flag.as_str() {
                "--fake" => settings.fake = true,
                "-h" | "--help" => return Ok(Parsed::Help),
                _ => return Err(format!("unknown acp argument `{flag}`\n\n{USAGE}")),
            }
        }
    }
    if args.next_if(|arg| arg == "update").is_some() {
        settings.update = true;
        match args.next().as_deref() {
            None => {}
            Some("-h" | "--help") => return Ok(Parsed::Help),
            Some(flag) => return Err(format!("unknown update argument `{flag}` (it takes none)\n\n{USAGE}")),
        }
    }
    if args.next_if(|arg| arg == "doctor").is_some() {
        settings.doctor = true;
        match args.next().as_deref() {
            None => {}
            Some("-h" | "--help") => return Ok(Parsed::Help),
            Some(flag) => return Err(format!("unknown doctor argument `{flag}` (it takes none)\n\n{USAGE}")),
        }
    }
    if args.peek().is_some_and(|arg| arg == "run") {
        let run = crate::ci::parse(args.by_ref().skip(1))?;
        settings.fake = run.fake;
        settings.run = Some(Box::new(run));
    }
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--fake" => settings.fake = true,
            "--continue" | "-c" => settings.resume_latest = true,
            "--attach" => settings.attach = true,
            "--serve" => settings.serve = true,
            "--stop" => settings.stop = true,
            "--export" => match args.next() {
                Some(session) => settings.export = Some(session),
                None => return Err(format!("--export needs a session id\n\n{USAGE}")),
            },
            "--verify" => match args.next() {
                Some(file) => settings.verify = Some(file.into()),
                None => return Err(format!("--verify needs a file\n\n{USAGE}")),
            },
            "-h" | "--help" => return Ok(Parsed::Help),
            "-V" | "--version" => return Ok(Parsed::Version),
            other => return Err(format!("unknown argument `{other}`\n\n{USAGE}")),
        }
    }
    let var = |name: &str| env(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    settings.model = var("BREACHER_MODEL");
    settings.effort = match var("BREACHER_EFFORT").as_deref() {
        None => None,
        Some("low") => Some(Effort::Low),
        Some("medium") => Some(Effort::Medium),
        Some("high") => Some(Effort::High),
        Some("xhigh") => Some(Effort::XHigh),
        Some("max") => Some(Effort::Max),
        Some(other) => return Err(format!("BREACHER_EFFORT must be low, medium, high, xhigh or max, not `{other}`")),
    };
    settings.env_keys =
        ENV_VARS.iter().filter_map(|(provider, name)| var(name).map(|key| (*provider, Secret::new(key)))).collect();
    settings.docs_key = var(DOCS_VAR).map(Secret::new);
    if let Some(notify) = var("BREACHER_NOTIFY") {
        settings.notify = crate::notify::Channels::parse(&notify)?;
    }
    Ok(Parsed::Run(settings))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
        move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    }

    fn run(args: &[&str], vars: &[(&str, &str)]) -> Result<Settings, String> {
        match parse(args.iter().map(|a| (*a).to_string()), &env(vars))? {
            Parsed::Run(settings) => Ok(settings),
            other => Err(format!("{other:?}")),
        }
    }

    #[test]
    fn the_context7_key_comes_from_its_variable_and_is_not_a_model_key() {
        let settings = run(&[], &[("CONTEXT7_API_KEY", " ctx7sk-abc \n")]).unwrap();
        assert_eq!(settings.docs_key.as_ref().map(Secret::expose), Some("ctx7sk-abc"));
        assert!(settings.env_keys.is_empty());
        assert!(run(&[], &[]).unwrap().docs_key.is_none());
    }

    #[test]
    fn notifications_default_to_desktop_and_can_be_turned_down() {
        use crate::notify::Channels;
        assert_eq!(run(&[], &[]).unwrap().notify, Channels::Desktop);
        assert_eq!(run(&[], &[("BREACHER_NOTIFY", "bell")]).unwrap().notify, Channels::Bell);
        assert_eq!(run(&[], &[("BREACHER_NOTIFY", "off")]).unwrap().notify, Channels::Off);
        assert!(run(&[], &[("BREACHER_NOTIFY", "loud")]).unwrap_err().contains("off, bell or desktop"));
    }

    #[test]
    fn defaults_are_the_real_brain_with_no_overrides() {
        let settings = run(&[], &[]).unwrap();
        assert!(!settings.resume_latest);
        assert!(
            !settings.fake && settings.model.is_none() && settings.effort.is_none() && settings.env_keys.is_empty()
        );
    }

    #[test]
    fn the_env_key_is_trimmed_and_blank_values_ignored() {
        let settings = run(
            &["--fake"],
            &[
                ("ANTHROPIC_API_KEY", "  sk-ant-abc-1234\n"),
                ("GEMINI_API_KEY", "AIza-gem-5678\n"),
                ("GOOGLE_API_KEY", "AIza-not-for-gemini"),
                ("GROQ_API_KEY", " "),
                ("BREACHER_MODEL", " "),
            ],
        )
        .unwrap();
        assert!(settings.fake);
        let keys: Vec<(&str, &str)> = settings.env_keys.iter().map(|(p, k)| (*p, k.expose())).collect();
        assert_eq!(keys, [("anthropic", "sk-ant-abc-1234"), ("gemini", "AIza-gem-5678")], "GOOGLE_API_KEY isn't read");
        assert!(settings.model.is_none());
    }

    #[test]
    fn continue_asks_to_resume_the_latest_session() {
        assert!(run(&["--continue"], &[]).unwrap().resume_latest);
        let both = run(&["-c", "--fake"], &[]).unwrap();
        assert!(both.resume_latest && both.fake);
        assert!(USAGE.contains("--continue"), "--help lists it");
    }

    #[test]
    fn the_audit_flags_take_a_value() {
        let settings = run(&["--export", "s1", "--verify", "audit.jsonl"], &[]).unwrap();
        assert_eq!(settings.export.as_deref(), Some("s1"));
        assert_eq!(settings.verify.as_deref(), Some(std::path::Path::new("audit.jsonl")));
        assert!(parse(["--export".to_string()], &env(&[])).unwrap_err().contains("needs a session"));
        assert!(parse(["--verify".to_string()], &env(&[])).unwrap_err().contains("needs a file"));
        assert!(USAGE.contains("--export") && USAGE.contains("--verify"), "--help lists both");
    }

    #[test]
    fn update_is_a_subcommand() {
        assert!(run(&["update"], &[]).unwrap().update);
        assert!(!run(&[], &[]).unwrap().update);
        assert!(parse(["update".to_string(), "--force".to_string()], &env(&[])).is_err());
        assert!(USAGE.contains("breacher update") && USAGE.contains("BREACHER_NO_UPDATE_CHECK"));
    }

    #[test]
    fn doctor_is_a_subcommand() {
        assert!(run(&["doctor"], &[]).unwrap().doctor);
        assert!(!run(&[], &[]).unwrap().doctor);
        assert!(parse(["--doctor".to_string()], &env(&[])).is_err(), "it is a word, not a flag");
        for extra in ["--serve", "--export", "x"] {
            let err = parse(["doctor".to_string(), extra.to_string()], &env(&[])).unwrap_err();
            assert!(err.contains("unknown doctor argument"), "{err}");
        }
        assert!(USAGE.contains("breacher doctor"), "--help lists it");
    }

    #[test]
    fn the_service_flags_are_read() {
        let attach = run(&["--attach"], &[]).unwrap();
        assert!(attach.attach && !attach.serve && !attach.stop);
        let serve = run(&["--serve", "--fake"], &[]).unwrap();
        assert!(serve.serve && serve.fake && !serve.attach);
        assert!(run(&["--stop"], &[]).unwrap().stop);
        assert!(!run(&[], &[]).unwrap().attach, "a plain launch attaches only to a running service");
        for flag in ["--attach", "--serve", "--stop"] {
            assert!(USAGE.contains(flag), "--help lists {flag}");
        }
    }

    #[test]
    fn model_and_effort_are_read() {
        let settings = run(&[], &[("BREACHER_MODEL", "claude-opus-5-5"), ("BREACHER_EFFORT", "medium")]).unwrap();
        assert_eq!(settings.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(settings.effort, Some(Effort::Medium));
        assert!(run(&[], &[("BREACHER_EFFORT", "turbo")]).is_err());
    }

    #[test]
    fn help_version_and_unknown_arguments() {
        assert!(matches!(parse(["--help".to_string()], &env(&[])), Ok(Parsed::Help)));
        assert!(matches!(parse(["-V".to_string()], &env(&[])), Ok(Parsed::Version)));
        assert!(parse(["--turbo".to_string()], &env(&[])).unwrap_err().contains("unknown argument"));
    }

    #[test]
    fn debug_never_shows_the_key() {
        let settings = run(&[], &[("ANTHROPIC_API_KEY", "sk-ant-very-secret-1234")]).unwrap();
        assert!(!format!("{settings:?}").contains("very-secret"));
    }
}
