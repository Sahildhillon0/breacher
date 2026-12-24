//! The network proxy off Linux (D-180): there is none. The allowlist proxy listens on a Unix
//! socket bound into the sandbox, and on macOS and Windows the container runs in the engine's
//! VM, which a host Unix socket can't reach through a bind mount. So the network stays off,
//! and turning it on is refused with the reason rather than opened without the allowlist.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;

use breacher_contracts::{HttpExchange, NetRequest, NetworkPolicy, ReplayRequest, SandboxEvent};
use tokio::sync::broadcast;

pub(crate) struct Proxy;

impl Proxy {
    pub(crate) fn new(
        _base: &Path,
        _hosts: HashMap<String, Vec<IpAddr>>,
        _events: broadcast::Sender<SandboxEvent>,
    ) -> Self {
        Proxy
    }

    pub(crate) fn dir(&self) -> Option<&Path> {
        None
    }

    pub(crate) fn usable(&self) -> Result<(), String> {
        Err("the network can't be turned on here: the allowlist proxy needs a Linux host (its Unix socket \
             can't reach the container in the engine's VM)"
            .into())
    }

    pub(crate) fn serve(&self) -> Result<(), String> {
        self.usable()
    }

    pub(crate) fn policy(&self) -> NetworkPolicy {
        NetworkPolicy::Off
    }

    /// Only `Off` is ever set: `set_network` checks [`Proxy::usable`] first.
    pub(crate) fn set_policy(&self, _policy: NetworkPolicy) {}

    /// Stored for parity with the Linux proxy; nothing is enforced here (the network is off).
    pub(crate) fn set_scope(&self, _scope: Option<breacher_contracts::Scope>) {}

    /// No interception off Linux (the network is off): no CA, no captures, no replay, no tubes.
    pub(crate) fn ca_pem(&self) -> Option<String> {
        None
    }

    pub(crate) fn intercepted(&self) -> Vec<HttpExchange> {
        Vec::new()
    }

    pub(crate) fn tube_allowed(&self, _host: &str, _port: u16) -> Result<(), String> {
        Err("target tubes need a Linux host (the network is off here)".into())
    }

    pub(crate) async fn replay(&self, _request: ReplayRequest) -> Result<HttpExchange, String> {
        Err("the intercepting proxy needs a Linux host (the network is off here)".into())
    }

    pub(crate) fn begin_foreground(&self) {}

    pub(crate) async fn end_foreground(&self) -> Vec<NetRequest> {
        Vec::new()
    }
}
