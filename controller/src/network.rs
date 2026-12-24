//! The network policy, in the words the agent's instructions use.

use breacher_contracts::{NetworkAccess, NetworkPolicy};

/// One paragraph for the agent's instructions, rebuilt every step so it is always the current
/// policy. Only the user changes it: there is no tool for it. `isolated` is the sandbox's: one
/// that is, but has no control over the network, grants commands none (D-173).
pub(crate) fn instructions(access: &NetworkAccess, isolated: bool) -> String {
    let rest = "Blocked requests show in the command's result with the reason. Only the user can change \
                the network policy; if a task needs a host that isn't allowed, ask them to allow it.";
    match access {
        NetworkAccess::Unrestricted if isolated => {
            "Network: this sandbox gives commands no network access, and it can't be turned on here, so expect \
             installing packages or fetching anything to fail. If a task needs the network, tell the user."
                .into()
        }
        NetworkAccess::Unrestricted => {
            "Network: not restricted. This place isn't isolated, so commands reach whatever this machine can.".into()
        }
        NetworkAccess::Controlled(NetworkPolicy::Off) => format!(
            "Network: off. Commands can't reach the internet (installing packages or fetching anything fails). {rest}"
        ),
        NetworkAccess::Controlled(NetworkPolicy::Allow(rules)) => {
            let hosts: Vec<String> = rules.iter().map(ToString::to_string).collect();
            format!(
                "Network: only these hosts are reachable, through a proxy that commands use automatically \
                 (HTTPS and plain HTTP; ports 443 and 80 unless shown): {}. Local and private addresses \
                 never are. {rest}",
                hosts.join(", ")
            )
        }
        NetworkAccess::Controlled(NetworkPolicy::Open) => format!(
            "Network: open to public hosts through a proxy that logs every request (HTTPS and plain HTTP on \
             ports 443 and 80). Local and private addresses and raw IP addresses are blocked. {rest}"
        ),
    }
}

/// One paragraph for the agent's instructions about reaching the engagement's targets (Stage 19,
/// #22), added only while an engagement is active (`engaged`). In-scope hosts are reachable as raw
/// tubes and, when the sandbox runs one, through a scope-checked SOCKS proxy on `socks_port`; the
/// intercepting proxy's captured web traffic can be listed and a request replayed. `None` when no
/// engagement is active, so nothing is added to the instructions.
pub(crate) fn targets(engaged: bool, socks_port: Option<u16>) -> Option<String> {
    if !engaged {
        return None;
    }
    let socks = match socks_port {
        Some(port) => format!(
            " A scope-checked SOCKS proxy listens on 127.0.0.1:{port}; drive other tools through it with \
             proxychains (e.g. `proxychains -q nmap …`) to reach in-scope hosts, including web ones."
        ),
        None => String::new(),
    };
    Some(format!(
        "Targets: an engagement is active, so its in-scope hosts are reachable from here. Each in-scope raw \
         target is opened as a local tube on a `127.0.0.1` port (its number is shown in the session and under \
         /targets), so `nc 127.0.0.1 <port>` or pwntools `remote(\"127.0.0.1\", <port>)` reach it \
         directly.{socks} The intercepting web proxy captures requests and responses: use the intercept tools \
         to list the captured web exchanges and to replay a request after mutating it. Only in-scope hosts are \
         reachable; anything else is refused by the scope."
    ))
}

#[cfg(test)]
mod tests {
    use breacher_contracts::DomainRule;

    use super::*;

    #[test]
    fn targets_are_described_only_while_engaged() {
        assert_eq!(targets(false, Some(1080)), None, "no engagement: nothing added");
        let with_socks = targets(true, Some(1080)).expect("engaged");
        assert!(with_socks.contains("127.0.0.1:1080"), "{with_socks}");
        assert!(with_socks.contains("proxychains"), "{with_socks}");
        assert!(with_socks.contains("tube") && with_socks.contains("intercept"), "{with_socks}");
        // Without a SOCKS proxy the tubes and intercept tools are still described.
        let no_socks = targets(true, None).expect("engaged");
        assert!(!no_socks.contains("SOCKS"), "{no_socks}");
        assert!(no_socks.contains("tube") && no_socks.contains("intercept"), "{no_socks}");
    }

    #[test]
    fn each_policy_is_described() {
        let rules = vec![DomainRule::parse("crates.io").unwrap(), DomainRule::parse("ssh.example.com:22").unwrap()];
        let allow = instructions(&NetworkAccess::Controlled(NetworkPolicy::Allow(rules)), true);
        assert!(allow.contains("crates.io, ssh.example.com:22"), "{allow}");
        assert!(allow.contains("ask them to allow it"), "{allow}");
        assert!(instructions(&NetworkAccess::Controlled(NetworkPolicy::Off), true).starts_with("Network: off."));
        assert!(instructions(&NetworkAccess::Controlled(NetworkPolicy::Open), true).starts_with("Network: open"));
        assert!(instructions(&NetworkAccess::Unrestricted, false).contains("not restricted"));
        // The Windows sandbox (D-173): not open, and not claimed to be proved off.
        let windows = instructions(&NetworkAccess::Unrestricted, true);
        assert!(windows.contains("no network access") && windows.contains("can't be turned on"), "{windows}");
        assert!(!windows.contains("isn't isolated") && !windows.contains("ask them to allow"), "{windows}");
    }
}
