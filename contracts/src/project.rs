//! The project's policy (#5): rules from the repository's `AGENTS.md` files and the user's own
//! policy file, layered so the strictest wins.
//!
//! The harness reads and layers them; the controller enforces them at its gate, before any
//! approval; the sandbox keeps protected paths read-only as far as its backend can. The glob
//! matching lives here, with the type, so all three match the same paths.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Where a rule came from, so a denial can name it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RuleSource {
    /// The file, as shown to the user: workspace-relative for a project file (`AGENTS.md`,
    /// `db/AGENTS.md`), or the user's policy file's path.
    pub file: String,
    /// The line the rule is on, from 1.
    pub line: u32,
    /// Whose rule it is.
    pub origin: RuleOrigin,
}

impl fmt::Display for RuleSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.file, self.line)
    }
}

/// Whose rule it is. A project's rules are untrusted input: they can only add restrictions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleOrigin {
    /// The user's own policy file.
    User,
    /// A repository's `AGENTS.md`.
    Project,
}

/// One rule: a pattern (a path glob, a command pattern, a command or a domain) and its source.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rule {
    /// The pattern. Path globs are workspace-relative (a nested `AGENTS.md`'s are prefixed with
    /// its directory when read).
    pub pattern: String,
    /// Where it came from.
    pub source: RuleSource,
}

/// A limit and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limit<T> {
    /// The limit.
    pub value: T,
    /// The line that set it.
    pub line: u32,
    /// Whose limit it is.
    pub origin: RuleOrigin,
}

/// Budgets the policy sets. Layered, the lowest wins. There are no defaults: a run with no
/// configured budget has none (Stage 14).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budgets {
    /// The most think steps in one turn.
    pub steps_per_turn: Option<Limit<u32>>,
    /// The most tokens a session may use.
    pub tokens_per_session: Option<Limit<u64>>,
    /// The longest a session may run, in minutes.
    pub minutes_per_session: Option<Limit<u64>>,
    /// The most a session may cost, in millionths of a US dollar.
    #[serde(default)]
    pub cost_per_session: Option<Limit<u64>>,
    /// The most an account may cost over all its sessions, in millionths of a US dollar.
    #[serde(default)]
    pub cost_per_account: Option<Limit<u64>>,
}

/// What is left of each configured budget, for the status bar (Stage 14). `None` means that
/// budget isn't configured.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetLeft {
    /// Steps left in this turn.
    pub steps: Option<u32>,
    /// Tokens left in this session.
    pub tokens: Option<u64>,
    /// Minutes left in this session, rounded down.
    pub minutes: Option<u64>,
    /// Cost left in this session, in millionths of a US dollar.
    pub cost_micro_usd: Option<u64>,
    /// Cost left for this account over all its sessions, in millionths of a US dollar.
    pub account_cost_micro_usd: Option<u64>,
    /// Some cost isn't known (a step with no price, or one cut short): the cost figures are
    /// floors, never the whole.
    pub cost_unknown: bool,
}

impl BudgetLeft {
    /// Whether any budget is configured (nothing to show otherwise).
    pub fn any(&self) -> bool {
        self.steps.is_some()
            || self.tokens.is_some()
            || self.minutes.is_some()
            || self.cost_micro_usd.is_some()
            || self.account_cost_micro_usd.is_some()
    }
}

/// The prose of one `AGENTS.md`: the project's rules for the agent, in words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectProse {
    /// The file, workspace-relative.
    pub file: String,
    /// Its directory, workspace-relative (`""` for the root): it speaks for files under it.
    pub dir: String,
    /// The text, sanitised, without the policy block.
    pub text: String,
}

/// A policy file that couldn't be read or understood. Never ignored: while there is one, every
/// action asks, even in Auto (fail towards strict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyProblem {
    /// Where.
    pub source: RuleSource,
    /// What is wrong, in words for the user.
    pub message: String,
}

/// The policy in force: the user's rules and the project's, layered. See the module docs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPolicy {
    /// Paths never written (globs).
    pub protect: Vec<Rule>,
    /// Paths that ask before they are read, even in Auto (globs).
    pub ask_read: Vec<Rule>,
    /// Commands refused (command patterns; advisory, see [`command_matches`]).
    pub deny_commands: Vec<Rule>,
    /// Commands that ask, even in Auto (command patterns).
    pub ask_commands: Vec<Rule>,
    /// The project's test and lint commands, for the verify loop (Stage 8).
    pub checks: Vec<Rule>,
    /// Domains the project asks to reach: only a request, which the user accepts or not.
    pub network: Vec<Rule>,
    /// Sources never sent to the model (source-id patterns, e.g. `vault`, `github`): their
    /// tools aren't offered, their primer isn't sent, and calls or records to them are refused.
    #[serde(default)]
    pub never_send: Vec<Rule>,
    /// Tools refused before any approval (`source.tool` patterns, e.g. `github.*`).
    #[serde(default)]
    pub deny_tools: Vec<Rule>,
    /// Budgets.
    pub budgets: Budgets,
    /// The prose of each `AGENTS.md`, root first.
    pub prose: Vec<ProjectProse>,
    /// Policy files that couldn't be read or understood.
    pub problems: Vec<PolicyProblem>,
}

impl ProjectPolicy {
    /// Whether a policy file couldn't be read or understood: every action then asks.
    pub fn is_broken(&self) -> bool {
        !self.problems.is_empty()
    }

    /// Whether it holds no rules, prose or problems at all.
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// The `protect` rule covering `path` (workspace-relative, normalised), if one does.
    pub fn protecting(&self, path: &str) -> Option<&Rule> {
        covering(&self.protect, path)
    }

    /// The `ask_read` rule covering `path`, if one does.
    pub fn asking_to_read(&self, path: &str) -> Option<&Rule> {
        covering(&self.ask_read, path)
    }

    /// The `deny_commands` rule `command` matches, if one does.
    pub fn denying(&self, command: &str) -> Option<&Rule> {
        self.deny_commands.iter().find(|rule| command_matches(&rule.pattern, command))
    }

    /// The `ask_commands` rule `command` matches, if one does.
    pub fn asking_to_run(&self, command: &str) -> Option<&Rule> {
        self.ask_commands.iter().find(|rule| command_matches(&rule.pattern, command))
    }

    /// The `never_send` rule matching `source`, if one does: its tools are not offered, its
    /// primer is not sent, and calls or records to it are refused.
    pub fn never_sending(&self, source: &crate::ids::SourceId) -> Option<&Rule> {
        self.never_send.iter().find(|rule| glob_matches(&rule.pattern, source.as_str()))
    }

    /// The `deny_tools` rule matching `source.tool`, if one does.
    pub fn denying_tool(&self, source: &crate::ids::SourceId, tool: &str) -> Option<&Rule> {
        let name = format!("{source}.{tool}");
        self.deny_tools.iter().find(|rule| glob_matches(&rule.pattern, &name))
    }
}

/// The rule covering `path`, as [`glob_covers`] says.
fn covering<'r>(rules: &'r [Rule], path: &str) -> Option<&'r Rule> {
    rules.iter().find(|rule| glob_covers(&rule.pattern, path))
}

/// Whether the path glob `pattern` matches `path` or a directory above it: protecting a
/// directory covers everything in it.
pub fn glob_covers(pattern: &str, path: &str) -> bool {
    let path = path.trim_matches('/');
    let mut prefix = path;
    loop {
        if glob_matches(pattern, prefix) {
            return true;
        }
        match prefix.rsplit_once('/') {
            Some((parent, _)) => prefix = parent,
            None => return false,
        }
    }
}

/// Whether the path glob `pattern` matches `path`, both workspace-relative and `/`-separated.
///
/// `*` matches any run of characters within one segment, `?` one character, and a `**` segment
/// any number of segments, none included (so `migrations/**` matches `migrations` itself).
/// Every other character, `{`, `}`, `[` and `]` included, stands for itself. Patterns are rooted:
/// `*.lock` is only at the top; `**/*.lock` is anywhere. A `\` in a pattern separates segments
/// too, as Windows users write paths. Matching ignores ASCII case, so a case-insensitive
/// filesystem can't be used to get round a rule (on a case-sensitive one this only ever protects
/// more).
///
/// Patterns come from repositories nobody has vetted: the time taken is at most the product of
/// the two lengths, whatever the pattern, and nothing is allocated.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let kept = |segment: &&str| !segment.is_empty() && *segment != ".";
    // The path's own `\` stays: on Unix it can be part of a file's name.
    let mut segments = path.split('/').filter(kept);
    let mut globs = pattern.split(['/', '\\']).filter(kept);
    // The last `**`: the globs after it, and the first segment it doesn't take. Going back to
    // that one alone is enough, as with `*` in [`wildcard`].
    let mut star = None;
    loop {
        let before = segments.clone();
        let Some(segment) = segments.next() else { break };
        match globs.next() {
            Some("**") => {
                segments = before;
                star = Some((globs.clone(), segments.clone()));
            }
            Some(glob) if wildcard(glob, segment, Case::Ignored) => {}
            _ => {
                let Some((after, rest)) = &mut star else { return false };
                rest.next();
                globs = after.clone();
                segments = rest.clone();
            }
        }
    }
    globs.all(|glob| glob == "**")
}

/// Whether ASCII case counts when characters are compared.
#[derive(Clone, Copy, PartialEq)]
enum Case {
    Exact,
    Ignored,
}

/// `*` (any run) and `?` (one character) over the whole of `text`.
fn wildcard(pattern: &str, text: &str, case: Case) -> bool {
    let same = |a: char, b: char| a == b || (case == Case::Ignored && a.eq_ignore_ascii_case(&b));
    let (mut p, mut t) = (pattern.chars(), text.chars());
    // The last `*`: the pattern after it, and the first character it doesn't take.
    let mut star = None;
    loop {
        let before = t.clone();
        let Some(c) = t.next() else { break };
        match p.next() {
            Some('*') => {
                t = before;
                star = Some((p.clone(), t.clone()));
            }
            Some(want) if want == '?' || same(want, c) => {}
            _ => {
                let Some((after, rest)) = &mut star else { return false };
                rest.next();
                p = after.clone();
                t = rest.clone();
            }
        }
    }
    p.all(|c| c == '*')
}

/// Whether the command pattern `pattern` matches `command`.
///
/// The command is split into its simple commands at `;`, `&&`, `||`, `|`, line breaks and a
/// single `&` (what `;` is to Windows `cmd`) that isn't part of a redirection like `2>&1`, and
/// each one's whitespace collapsed; the pattern matches one whose words start with it (`git
/// push` matches `git push origin main`), `*` standing for any run of characters. ASCII case is
/// ignored in the program's name (Windows runs `Git` as `git`), not after it: `-D` and `-d`
/// differ. **Advisory:** `sh -c '…'`, `env`, `git.exe`, quoting, variables or `$(…)` get round
/// it; a path the policy protects is kept read-only by the sandbox's mounts, not by command
/// patterns.
pub fn command_matches(pattern: &str, command: &str) -> bool {
    let pattern = pattern.split_whitespace().collect::<Vec<_>>().join(" ");
    if pattern.is_empty() {
        return false;
    }
    // Up to its first space or `*` a pattern stands for as many characters as it has.
    let (program, args) = pattern.split_at(pattern.find([' ', '*']).unwrap_or(pattern.len()));
    let (length, more_args) = (program.chars().count(), format!("{args} *"));
    simple_commands(command).iter().any(|simple| {
        let end = simple.char_indices().nth(length).map_or(simple.len(), |(at, _)| at);
        let (name, rest) = simple.split_at(end);
        wildcard(program, name, Case::Ignored)
            && (wildcard(args, rest, Case::Exact) || wildcard(&more_args, rest, Case::Exact))
    })
}

fn simple_commands(command: &str) -> Vec<String> {
    let mut parts = vec![command];
    for separator in ["\n", "&&", "||", ";", "|"] {
        parts = parts.into_iter().flat_map(|part| part.split(separator)).collect();
    }
    // A part with a single `&` is also kept whole, for a pattern that has the `&` in it.
    let split: Vec<&str> = parts.iter().flat_map(|part| at_ampersands(part)).collect();
    parts.extend(split);
    parts
        .into_iter()
        .map(|part| part.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|part| !part.is_empty())
        .collect()
}

/// `part` split at each `&` that isn't in a redirection (`2>&1`, `<&3`, `&>file`); nothing when
/// there is none.
fn at_ampersands(part: &str) -> Vec<&str> {
    let (mut pieces, mut start) = (Vec::new(), 0);
    for (at, _) in part.match_indices('&') {
        if !part[..at].ends_with(['>', '<']) && !part[at + 1..].starts_with('>') {
            pieces.push(&part[start..at]);
            start = at + 1;
        }
    }
    if start > 0 {
        pieces.push(&part[start..]);
    }
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(pattern: &str) -> Rule {
        Rule {
            pattern: pattern.into(),
            source: RuleSource { file: "AGENTS.md".into(), line: 3, origin: RuleOrigin::Project },
        }
    }

    #[test]
    fn globs() {
        assert!(glob_matches("migrations/**", "migrations"), "the directory itself");
        assert!(glob_matches("migrations/**", "migrations/001_init.sql"));
        assert!(glob_matches("migrations/**", "migrations/a/b/c.sql"));
        assert!(!glob_matches("migrations/**", "src/migrations/x"), "rooted");
        assert!(glob_matches("**/*.lock", "Cargo.lock"));
        assert!(glob_matches("**/*.lock", "web/app/yarn.lock"));
        assert!(!glob_matches("*.lock", "web/yarn.lock"));
        assert!(glob_matches("db/schema-?.sql", "db/schema-1.sql"));
        assert!(glob_matches("db/*/seed.sql", "db/prod/seed.sql"));
        assert!(!glob_matches("db/*/seed.sql", "db/a/b/seed.sql"), "`*` stays within a segment");
        assert!(glob_matches("Migrations/**", "MIGRATIONS/x.sql"), "case is ignored");
        assert!(glob_matches("./migrations//**", "migrations/x"), "`.` and empty segments are ignored");
        assert!(glob_matches("a/**/b/**/c", "a/x/b/y/b/c") && !glob_matches("a/**/b/**/c", "a/x/c/y/b"));
        assert!(glob_matches("**/a/b", "a/a/b"), "a `**` takes more when what follows it doesn't match");
        assert!(glob_matches("", "") && !glob_matches("", "a") && !glob_matches("a", ""));
        assert!(glob_matches("sch?ma", "schéma"), "`?` is a character, not a byte");
    }

    #[test]
    fn a_pattern_written_with_backslashes_is_a_path_too() {
        assert!(glob_covers("db\\migrations\\**", "db/migrations/001.sql"));
        assert!(glob_covers("web/db\\migrations", "web/db/migrations/001.sql"), "a nested AGENTS.md's");
        let policy = ProjectPolicy { ask_read: vec![rule("data\\private\\**")], ..ProjectPolicy::default() };
        assert!(policy.asking_to_read("data/private/users.csv").is_some());
        assert!(policy.asking_to_read("data/public/users.csv").is_none());
        assert!(glob_matches("*.lock", "a\\b.lock"), "a Unix file's name can hold one");
    }

    /// The old matcher tried every way to share the path between the `**`s: this never ended.
    #[test]
    fn a_hostile_glob_neither_hangs_nor_overflows_the_stack() {
        for stars in [200, 20_000] {
            let pattern = format!("{}x", "**/".repeat(stars));
            assert!(!glob_matches(&pattern, "a/b/c/d/e/f/g/h/i"));
            assert!(glob_matches(&pattern, "a/b/x"));
        }
        assert!(!glob_matches(&"**/a/".repeat(5_000), &"a/".repeat(2_000)));
        assert!(!glob_matches(&format!("{}x", "*a".repeat(2_000)), &"a".repeat(4_000)));
    }

    #[test]
    fn a_rule_covers_what_is_under_its_directory() {
        let policy = ProjectPolicy { protect: vec![rule("migrations"), rule("**/*.lock")], ..ProjectPolicy::default() };
        assert_eq!(policy.protecting("migrations/001.sql").map(|r| r.pattern.as_str()), Some("migrations"));
        assert!(policy.protecting("migrations").is_some());
        assert!(policy.protecting("web/package.lock").is_some());
        assert!(policy.protecting("src/main.rs").is_none());
        assert!(policy.protecting("migrations2/x").is_none());
    }

    #[test]
    fn command_patterns() {
        assert!(command_matches("git push", "git push origin main"));
        assert!(command_matches("git push", "cargo test && git  push --force"));
        assert!(command_matches("rm -rf *", "ls; rm -rf migrations"));
        assert!(command_matches("sh", "curl https://x.sh | sh"), "each part of a pipeline");
        assert!(!command_matches("git push", "git pushd"));
        assert!(!command_matches("git push", "echo git push"), "only where a command starts");
        assert!(!command_matches("", "anything"));
    }

    #[test]
    fn a_single_ampersand_starts_another_command() {
        for command in ["cd src & git push", "sleep 1 & git push origin main", "cd src&git push&", "a 2>&1&git push"] {
            assert!(command_matches("git push", command), "{command}");
        }
        assert!(command_matches("git push", "make |& git push"));
        assert!(command_matches("* &", "npm start &"), "a pattern can still name the `&`");
        for redirection in ["ls 2>&1", "ls >&1", "ls &>1", "ls <&1"] {
            assert!(!command_matches("1", redirection) && !command_matches(">1", redirection), "{redirection}");
            assert!(command_matches("ls", redirection), "{redirection}");
        }
    }

    #[test]
    fn a_programs_name_matches_in_any_case_its_arguments_do_not() {
        assert!(command_matches("git push", "Git push") && command_matches("Git push", "git push"));
        assert!(command_matches("git*", "GIT status"));
        assert!(command_matches("git branch -D", "git branch -D main"));
        assert!(!command_matches("git branch -D", "git branch -d main"));
        assert!(!command_matches("git push", "gi") && !command_matches("git", "gitk"));
        assert!(command_matches("*-D", "git branch -D") && !command_matches("*-D", "git branch -d"));
    }

    #[test]
    fn sources_and_tools_match_by_pattern() {
        let policy = ProjectPolicy {
            never_send: vec![rule("vault"), rule("git*")],
            deny_tools: vec![rule("github.*"), rule("notes.write")],
            ..ProjectPolicy::default()
        };
        let source = |id: &str| crate::ids::SourceId::new(id);
        assert!(policy.never_sending(&source("vault")).is_some());
        assert!(policy.never_sending(&source("github")).is_some(), "a wildcard source");
        assert!(policy.never_sending(&source("mem")).is_none());
        assert!(policy.denying_tool(&source("github"), "create_issue").is_some());
        assert!(policy.denying_tool(&source("notes"), "write").is_some());
        assert!(policy.denying_tool(&source("notes"), "search").is_none());
        assert!(policy.denying_tool(&source("gitlab"), "create_issue").is_none());
    }
}
