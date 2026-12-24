//! A curated set of recommended offensive-security MCP servers (`/recommend`, feature #10/#23), and
//! a safe way to turn them on by appending their `[mcp.<name>]` blocks to the user's `config.toml`.
//!
//! These servers are THIRD-PARTY and COMMUNITY software. Most are not published by Breacher and are
//! not verified by it: every description says "community, verify before enabling" unless the entry is
//! `official` (published by the tool's own vendor). A few run ARBITRARY SYSTEM COMMANDS on their host
//! (`command_exec`); those carry an explicit warning and default to `run = "sandbox"`.
//!
//! Enabling a server only writes its launch config. It never writes a secret: a server that needs an
//! API key gets a COMMENTED-OUT credentials block naming the key, which the user fills in (with an
//! account from `/connect`) and then uncomments. Appending is additive and idempotent: a server whose
//! `[mcp.<name>]` section already exists in the file is skipped, never duplicated or overwritten.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use crate::policy_view::Tone;

/// Which area of offensive work a recommended server helps with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    ReverseEngineering,
    Web,
    Vuln,
    Osint,
    Kali,
}

impl Group {
    /// The heading shown above the group's servers.
    fn heading(self) -> &'static str {
        match self {
            Group::ReverseEngineering => "Reverse engineering",
            Group::Web => "Web / intercepting proxy",
            Group::Vuln => "Vulnerability & code scanning",
            Group::Osint => "OSINT & threat intel",
            Group::Kali => "Kali / command execution",
        }
    }
}

/// How a recommended server is launched: a local command, or an HTTP endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Launch {
    /// A command on the host (or in the sandbox), with its arguments.
    Stdio { command: &'static str, args: &'static [&'static str] },
    /// An HTTP MCP endpoint the server already serves.
    Http { url: &'static str },
}

/// One recommended server: what it is, where it comes from, how it launches, what it needs, and the
/// flags that decide how loudly it must be described.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Recommended {
    /// The name the `[mcp.<name>]` section is written under.
    pub(crate) name: &'static str,
    pub(crate) group: Group,
    /// A one-line description of what the server does.
    pub(crate) description: &'static str,
    /// Where the server comes from (its project URL), cited in the written comment.
    pub(crate) source: &'static str,
    pub(crate) launch: Launch,
    /// The environment variable or header names the server needs (empty when it needs none).
    pub(crate) keys: &'static [&'static str],
    /// Whether the server needs an API key (so a commented credentials block is written).
    pub(crate) needs_key: bool,
    /// Whether the server runs arbitrary system commands (a loud warning, `run = "sandbox"`).
    pub(crate) command_exec: bool,
    /// Whether the server is published by the tool's own vendor (so it is not "community").
    pub(crate) official: bool,
    /// Dependencies or setup the user must do themselves before the server will run.
    pub(crate) needs: &'static str,
}

impl Recommended {
    /// "official (vendor)" or the community caution, for the view and the written comment.
    fn provenance(&self) -> &'static str {
        if self.official { "official" } else { "community, verify before enabling" }
    }

    /// Whether this server is run in the sandbox (the command-execution ones, by default).
    fn sandboxed(&self) -> bool {
        self.command_exec
    }

    /// The `[mcp.<name>]` block (with a leading comment citing the source and its needs) to append to
    /// `config.toml`. Credentials are written COMMENTED OUT so no secret and no placeholder that would
    /// break parsing is stored; the user uncomments and fills them in.
    pub(crate) fn config_block(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("# {} — {}. Source: {}\n", self.name, self.provenance(), self.source));
        if self.command_exec {
            out.push_str("# WARNING: this server RUNS ARBITRARY SYSTEM COMMANDS. Only enable it knowingly.\n");
        }
        out.push_str(&format!("# needs: {}\n", self.needs));
        out.push_str(&format!("[mcp.{}]\n", self.name));
        match self.launch {
            Launch::Stdio { command, args } => {
                out.push_str(&format!("command = {}\n", toml_string(command)));
                let rendered: Vec<String> = args.iter().map(|arg| toml_string(arg)).collect();
                out.push_str(&format!("args = [{}]\n", rendered.join(", ")));
            }
            Launch::Http { url } => {
                out.push_str(&format!("url = {}\n", toml_string(url)));
            }
        }
        if self.sandboxed() {
            out.push_str("run = \"sandbox\"   # command-execution server: kept in the sandbox\n");
        }
        if self.needs_key {
            out.push_str(&format!(
                "# Add an account with /connect, then uncomment and set the key(s) below:\n# [mcp.{}.credentials]\n",
                self.name
            ));
            for key in self.keys {
                out.push_str(&format!("# {key} = \"provider:account\"\n"));
            }
        }
        out
    }
}

/// A TOML basic string, with the few characters that need escaping handled. The inputs here are all
/// static and simple, but this keeps the written file valid TOML regardless.
fn toml_string(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// The curated recommended servers, grouped (reverse engineering, web, vuln, OSINT, Kali). These are
/// third-party; see each entry's `official` flag and `source`.
pub(crate) const RECOMMENDED: &[Recommended] = &[
    // --- Reverse engineering ---
    Recommended {
        name: "ghidra-mcp",
        group: Group::ReverseEngineering,
        description: "Drive Ghidra's decompiler and analysis from the agent.",
        source: "https://github.com/LaurieWired/GhidraMCP",
        launch: Launch::Stdio {
            command: "uvx",
            args: &["--from", "git+https://github.com/LaurieWired/GhidraMCP", "ghidra-mcp"],
        },
        keys: &[],
        needs_key: false,
        command_exec: false,
        official: false,
        needs: "Ghidra installed and its MCP plugin loaded; uvx fetches the server.",
    },
    Recommended {
        name: "radare2-mcp",
        group: Group::ReverseEngineering,
        description: "radare2-powered disassembly and binary analysis.",
        source: "https://github.com/radareorg/radare2-mcp",
        launch: Launch::Stdio { command: "r2mcp", args: &[] },
        keys: &[],
        needs_key: false,
        command_exec: false,
        official: true,
        needs: "radare2 installed; install the server with `r2pm -Uci r2mcp`.",
    },
    // --- Web / intercepting proxy ---
    Recommended {
        name: "burp",
        group: Group::Web,
        description: "Burp Suite: inspect, replay and scan captured HTTP traffic.",
        source: "https://portswigger.net/burp",
        launch: Launch::Http { url: "http://127.0.0.1:9876/mcp" },
        keys: &[],
        needs_key: false,
        command_exec: false,
        official: true,
        needs: "Burp Suite Pro running the MCP extension (listening on 127.0.0.1:9876).",
    },
    Recommended {
        name: "zap",
        group: Group::Web,
        description: "OWASP ZAP: spider, active-scan and proxy a web target.",
        source: "https://www.zaproxy.org/",
        launch: Launch::Http { url: "http://127.0.0.1:8080/mcp" },
        keys: &[],
        needs_key: false,
        command_exec: false,
        official: true,
        needs: "OWASP ZAP running with the MCP add-on; confirm the add-on's host/port in ZAP.",
    },
    // --- Vulnerability & code scanning ---
    Recommended {
        name: "semgrep",
        group: Group::Vuln,
        description: "Static analysis / SAST over source for vulnerable patterns.",
        source: "https://github.com/semgrep/mcp",
        launch: Launch::Stdio { command: "uvx", args: &["semgrep-mcp"] },
        keys: &[],
        needs_key: false,
        command_exec: false,
        official: true,
        needs: "uv/uvx on PATH; uvx fetches the server.",
    },
    Recommended {
        name: "trivy",
        group: Group::Vuln,
        description: "Trivy: scan images, filesystems and configs for CVEs.",
        source: "https://github.com/aquasecurity/trivy-mcp",
        launch: Launch::Stdio { command: "trivy", args: &["mcp"] },
        keys: &[],
        needs_key: false,
        command_exec: false,
        official: true,
        needs: "trivy installed; add the plugin with `trivy plugin install mcp`.",
    },
    Recommended {
        name: "cve",
        group: Group::Vuln,
        description: "CVE / NVD lookup for vulnerability details.",
        source: "https://github.com/mukul975/cve-mcp-server",
        launch: Launch::Stdio {
            command: "uvx",
            args: &["--from", "git+https://github.com/mukul975/cve-mcp-server", "cve-mcp-server"],
        },
        keys: &[],
        needs_key: false,
        command_exec: false,
        official: false,
        needs: "uv/uvx on PATH; see the repo (an NVD API key is optional for higher rate limits).",
    },
    // --- OSINT & threat intel ---
    Recommended {
        name: "virustotal",
        group: Group::Osint,
        description: "VirusTotal: reputation of files, URLs, domains and IPs.",
        source: "https://github.com/VirusTotal/virustotal-mcp",
        launch: Launch::Stdio { command: "uvx", args: &["vt-mcp"] },
        keys: &["VT_API_KEY"],
        needs_key: true,
        command_exec: false,
        official: true,
        needs: "a VirusTotal API key (VT_API_KEY).",
    },
    Recommended {
        name: "shodan",
        group: Group::Osint,
        description: "Shodan: hosts, services and exposure for an IP or domain.",
        source: "https://www.npmjs.com/package/@burtthecoder/mcp-shodan",
        launch: Launch::Stdio { command: "npx", args: &["-y", "@burtthecoder/mcp-shodan"] },
        keys: &["SHODAN_API_KEY"],
        needs_key: true,
        command_exec: false,
        official: false,
        needs: "node/npx on PATH and a Shodan API key (SHODAN_API_KEY).",
    },
    Recommended {
        name: "censys",
        group: Group::Osint,
        description: "Censys Platform: internet-wide host and certificate intel.",
        source: "https://docs.censys.com/",
        launch: Launch::Http { url: "https://mcp.censys.io/mcp" },
        keys: &["Authorization"],
        needs_key: true,
        command_exec: false,
        official: true,
        needs: "a Censys API key; confirm the hosted MCP URL in the Censys docs.",
    },
    Recommended {
        name: "greynoise",
        group: Group::Osint,
        description: "GreyNoise: is an IP mass-scanning noise or targeted?",
        source: "https://github.com/GreyNoise-Intelligence/greynoise-mcp-server",
        launch: Launch::Stdio { command: "npx", args: &["-y", "@greynoise/greynoise-mcp-server"] },
        keys: &["GREYNOISE_API_KEY"],
        needs_key: true,
        command_exec: false,
        official: true,
        needs: "node/npx on PATH and a GreyNoise API key (GREYNOISE_API_KEY).",
    },
    Recommended {
        name: "hibp",
        group: Group::Osint,
        description: "Have I Been Pwned: breach exposure for an email or domain.",
        source: "https://haveibeenpwned.com/Docs/MCP",
        launch: Launch::Http { url: "https://haveibeenpwned.com/mcp" },
        keys: &["hibp-api-key"],
        needs_key: true,
        command_exec: false,
        official: true,
        needs: "an HIBP API key, sent as the `hibp-api-key` header.",
    },
    // --- Kali / command execution (RUN ARBITRARY COMMANDS) ---
    Recommended {
        name: "hexstrike",
        group: Group::Kali,
        description: "HexStrike AI: orchestrates 150+ offensive CLI tools.",
        source: "https://github.com/0x4m4/hexstrike-ai",
        launch: Launch::Stdio { command: "python3", args: &["hexstrike-mcp.py", "--server", "http://127.0.0.1:8888"] },
        keys: &[],
        needs_key: false,
        command_exec: true,
        official: false,
        needs: "the HexStrike FastMCP server installed and running; see the repo and adjust the path.",
    },
    Recommended {
        name: "kali-server",
        group: Group::Kali,
        description: "Runs Kali CLI tools (nmap, nikto, gobuster, …) on request.",
        source: "https://github.com/Wh0am123/MCP-Kali-Server",
        launch: Launch::Stdio { command: "mcp-kali-server", args: &[] },
        keys: &[],
        needs_key: false,
        command_exec: true,
        official: false,
        needs: "clone and run the server from its repo (git + python); see the repo for setup.",
    },
];

/// Every recommended server.
pub(crate) fn recommended() -> &'static [Recommended] {
    RECOMMENDED
}

/// What appending to the config file did: which servers were added, and which were skipped because a
/// `[mcp.<name>]` section for them already existed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Enabled {
    pub(crate) added: Vec<&'static str>,
    pub(crate) skipped: Vec<&'static str>,
    /// Whether any added server needs an API key (so the message can remind the user).
    pub(crate) needs_keys: bool,
}

impl Enabled {
    /// A one-line summary for the view's note.
    pub(crate) fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.added.is_empty() {
            parts.push("Nothing added".to_string());
        } else {
            parts.push(format!("Added {} ({})", self.added.len(), self.added.join(", ")));
        }
        if !self.skipped.is_empty() {
            parts.push(format!("already present: {}", self.skipped.join(", ")));
        }
        let mut msg = parts.join("; ");
        if !self.added.is_empty() {
            msg.push_str(". Restart Breacher for them to load");
            if self.needs_keys {
                msg.push_str("; add any API keys with /connect and uncomment the credentials blocks");
            }
            msg.push('.');
        }
        msg
    }
}

/// The names of the servers that already have a `[mcp.<name>]` (or `[mcp.<name>.credentials]`) section
/// in the existing file text.
fn present_sections(text: &str) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for line in text.lines() {
        let mut trimmed = line.trim();
        if !trimmed.starts_with('[') {
            continue;
        }
        // Drop any inline comment after the closing bracket, and tolerate whitespace inside it.
        if let Some(close) = trimmed.find(']') {
            trimmed = &trimmed[..=close];
        }
        let inside = trimmed.trim_start_matches('[').trim_end_matches(']').trim();
        if let Some(rest) = inside.strip_prefix("mcp.") {
            // `rest` is `name` or `name.credentials`; the server name is up to the first dot.
            let name = rest.split('.').next().unwrap_or("").trim();
            if !name.is_empty() {
                set.insert(name.to_string());
            }
        }
    }
    set
}

/// Appends the config blocks for `servers` to the file at `path`, skipping any whose `[mcp.<name>]`
/// section already exists so user content is never duplicated or clobbered. Creates the file (and its
/// parent directory) when it is missing. Nothing is written when every server is already present.
pub(crate) fn enable_in_config(path: &Path, servers: &[&'static Recommended]) -> io::Result<Enabled> {
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err),
    };
    let present = present_sections(&existing);
    let mut result = Enabled::default();
    let mut blocks = String::new();
    for server in servers {
        if present.contains(server.name) {
            result.skipped.push(server.name);
            continue;
        }
        if !blocks.is_empty() {
            blocks.push('\n');
        }
        blocks.push_str(&server.config_block());
        result.added.push(server.name);
        result.needs_keys |= server.needs_key;
    }
    if !result.added.is_empty() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = existing;
        if !out.is_empty() {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n');
        }
        out.push_str("# Recommended MCP servers added by /recommend — third-party; verify before use.\n");
        out.push_str(&blocks);
        std::fs::write(path, out)?;
    }
    Ok(result)
}

/// The view behind `/recommend`: the curated list, the selected row, and what the last enable said.
#[derive(Debug, Default)]
pub(crate) struct RecommendView {
    pub(crate) open: bool,
    /// Which recommended server is highlighted (index into [`recommended`]).
    pub(crate) selected: usize,
    /// What the last enable action said, shown under the list.
    pub(crate) note: Option<String>,
}

impl RecommendView {
    /// Opens the view at the top with no note.
    pub(crate) fn open(&mut self) {
        self.open = true;
        self.selected = 0;
        self.note = None;
    }

    /// Moves the highlight up or down, wrapping.
    pub(crate) fn move_by(&mut self, step: isize) {
        let count = recommended().len() as isize;
        if count == 0 {
            return;
        }
        self.selected = (self.selected as isize + step).rem_euclid(count) as usize;
    }

    /// The highlighted server.
    pub(crate) fn selected_server(&self) -> &'static Recommended {
        &recommended()[self.selected.min(recommended().len().saturating_sub(1))]
    }

    /// What the view shows, line by line (each string is secret-safe by the caller).
    pub(crate) fn lines(&self) -> Vec<(Tone, String)> {
        let mut out = vec![
            (Tone::Heading, "Recommended MCP servers".into()),
            (
                Tone::Dim,
                "Third-party / community offensive-security servers. Enabling writes a [mcp.<name>] block to your \
                 config.toml; keys are never written for you."
                    .into(),
            ),
            (Tone::Plain, String::new()),
        ];
        let servers = recommended();
        let mut last_group: Option<Group> = None;
        for (index, server) in servers.iter().enumerate() {
            if last_group != Some(server.group) {
                if last_group.is_some() {
                    out.push((Tone::Plain, String::new()));
                }
                out.push((Tone::Heading, server.group.heading().into()));
                last_group = Some(server.group);
            }
            let pointer = if index == self.selected { "▸" } else { " " };
            let tag = if server.official { "official" } else { "community" };
            let tone = if index == self.selected { Tone::Pending } else { Tone::Plain };
            out.push((tone, format!("{pointer} {} [{tag}] — {}", server.name, server.description)));
            if index == self.selected {
                out.push((Tone::Dim, format!("    source: {}", server.source)));
                out.push((Tone::Dim, format!("    needs: {}", server.needs)));
                if server.needs_key {
                    out.push((Tone::Dim, format!("    key(s): {}", server.keys.join(", "))));
                }
                if !server.official {
                    out.push((Tone::Pending, "    community server — verify it before enabling.".into()));
                }
                if server.command_exec {
                    out.push((
                        Tone::Bad,
                        "    WARNING: runs arbitrary system commands (kept in the sandbox by default).".into(),
                    ));
                }
            }
        }
        out.push((Tone::Plain, String::new()));
        if let Some(note) = &self.note {
            out.push((Tone::Ok, note.clone()));
            out.push((Tone::Plain, String::new()));
        }
        out.push((
            Tone::Dim,
            "↑/↓ choose · e enable the highlighted one · a enable ALL (includes command-execution servers) · esc close"
                .into(),
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn present_sections_tolerates_comments_and_inner_whitespace() {
        let text = "[mcp.burp] # my proxy\n[ mcp.zap ]\n[mcp.semgrep.credentials]\n[other]\n";
        let present = present_sections(text);
        assert!(present.contains("burp") && present.contains("zap") && present.contains("semgrep"));
        assert!(!present.contains("other"));
    }

    fn temp_file(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "breacher-recommend-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ))
    }

    #[test]
    fn the_list_is_non_empty_and_command_exec_servers_are_flagged_and_sandboxed() {
        let servers = recommended();
        assert!(!servers.is_empty(), "the recommended list is non-empty");
        // The two Kali servers are the command-execution ones; both must be flagged and warned about.
        let exec: Vec<&str> = servers.iter().filter(|s| s.command_exec).map(|s| s.name).collect();
        assert!(exec.contains(&"hexstrike") && exec.contains(&"kali-server"), "command-exec set: {exec:?}");
        for server in servers {
            if server.command_exec {
                assert!(server.sandboxed(), "{} runs commands, so it defaults to the sandbox", server.name);
                let block = server.config_block();
                assert!(block.contains("ARBITRARY SYSTEM COMMANDS"), "{} must warn: {block}", server.name);
                assert!(block.contains("run = \"sandbox\""), "{} must be sandboxed: {block}", server.name);
            }
            // Non-official servers must carry the community caution in their written comment.
            if !server.official {
                assert!(
                    server.config_block().contains("community, verify before enabling"),
                    "{} must be marked community",
                    server.name
                );
            }
            // A secret is never written: a key-needing server's credentials are commented out.
            if server.needs_key {
                let block = server.config_block();
                assert!(block.contains("# [mcp."), "{} must comment out its credentials: {block}", server.name);
                for key in server.keys {
                    assert!(block.contains(key), "{} must name its key {key}", server.name);
                }
            }
        }
    }

    #[test]
    fn enabling_adds_a_missing_section_and_skips_an_already_present_one() {
        let path = temp_file("config.toml");
        // A file that already configures `burp`: it must be kept untouched and skipped.
        let before = "[mcp.burp]\nurl = \"http://example/mcp\"\n";
        std::fs::write(&path, before).unwrap();
        let burp = recommended().iter().find(|s| s.name == "burp").unwrap();
        let semgrep = recommended().iter().find(|s| s.name == "semgrep").unwrap();
        let result = enable_in_config(&path, &[burp, semgrep]).unwrap();
        assert_eq!(result.added, vec!["semgrep"], "only the missing one is added");
        assert_eq!(result.skipped, vec!["burp"], "the present one is skipped");
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with(before), "existing content is kept verbatim at the top");
        assert_eq!(after.matches("[mcp.burp]").count(), 1, "burp is never duplicated");
        assert!(after.contains("[mcp.semgrep]"), "semgrep's block was appended");
        // Idempotent: a second run with the same server adds nothing.
        let again = enable_in_config(&path, &[semgrep]).unwrap();
        assert!(again.added.is_empty() && again.skipped == vec!["semgrep"], "second run is a no-op: {again:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after, "the file is unchanged on the no-op run");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn enabling_creates_the_file_when_it_is_missing() {
        let dir = temp_file("new-dir");
        let path = dir.join("config.toml");
        let cve = recommended().iter().find(|s| s.name == "cve").unwrap();
        let result = enable_in_config(&path, &[cve]).unwrap();
        assert_eq!(result.added, vec!["cve"]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[mcp.cve]"), "the file was created with the block: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_view_lists_servers_and_warns_on_the_command_exec_one() {
        let mut view = RecommendView::default();
        view.open();
        let lines: Vec<String> = view.lines().into_iter().map(|(_, line)| line).collect();
        assert!(lines.iter().any(|l| l.contains("ghidra-mcp")), "lists servers: {lines:#?}");
        // Highlight the command-execution server and check the warning shows.
        let kali = recommended().iter().position(|s| s.name == "kali-server").unwrap();
        view.selected = kali;
        assert!(view.selected_server().command_exec);
        let lines: Vec<String> = view.lines().into_iter().map(|(_, line)| line).collect();
        assert!(lines.iter().any(|l| l.contains("arbitrary system commands")), "warns: {lines:#?}");
    }
}
