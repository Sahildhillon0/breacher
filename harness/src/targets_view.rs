//! The targets screen (`/targets`, Stage 19, #22): the engagement's open tubes, the SOCKS proxy
//! port, and the web exchanges the intercepting proxy captured — all read-only. Opening tubes,
//! the proxy and the capture live in the sandbox; this only surfaces what is there, so the user
//! can see at a glance how in-scope targets are reached.

use breacher_contracts::{HttpExchange, TubeInfo};

/// The targets screen's state: whether it is open, how far it is scrolled, and the connection data
/// gathered from the sandbox (tubes and the SOCKS port at session start, exchanges on each open).
#[derive(Debug, Default)]
pub(crate) struct TargetsView {
    pub(crate) open: bool,
    /// Rows scrolled down (`pgup`/`pgdn`), when the view is too long for the screen.
    pub(crate) scroll: usize,
    /// Raw tubes opened to in-scope targets at session start.
    pub(crate) tubes: Vec<TubeInfo>,
    /// The scope-checked SOCKS proxy's port inside the sandbox, if it runs one.
    pub(crate) socks_port: Option<u16>,
    /// The web exchanges the intercepting proxy captured, newest last; refreshed when the view
    /// opens. URLs are already secret-scrubbed when stored.
    pub(crate) exchanges: Vec<HttpExchange>,
    /// Why the captured exchanges couldn't be read, if the last refresh failed.
    pub(crate) error: Option<String>,
}

/// The status bar's targets part: the open tubes and the SOCKS port, e.g. `targets: 2 tubes,
/// socks :1080`. `None` when there is nothing to show (no tubes and no proxy), so nothing is drawn.
pub(crate) fn status(view: &TargetsView) -> Option<String> {
    let mut parts = Vec::new();
    match view.tubes.len() {
        0 => {}
        1 => parts.push("1 tube".to_string()),
        n => parts.push(format!("{n} tubes")),
    }
    if let Some(port) = view.socks_port {
        parts.push(format!("socks :{port}"));
    }
    if parts.is_empty() { None } else { Some(format!("targets: {}", parts.join(", "))) }
}

/// One captured exchange as a single line for the view: `METHOD url → status`. The URL is shown as
/// stored (already secret-scrubbed); the caller runs it through `safe::line` for the terminal.
pub(crate) fn exchange_line(exchange: &HttpExchange) -> String {
    format!("{} {} → {}", exchange.method, exchange.url, exchange.status)
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{ExchangeId, Timestamp, TubeInfo, TubeTarget};

    use super::*;

    fn tube(local_port: u16, host: &str, port: u16) -> TubeInfo {
        TubeInfo { local_port, target: TubeTarget { host: host.into(), port, tls: false } }
    }

    fn exchange(method: &str, url: &str, status: u16) -> HttpExchange {
        HttpExchange {
            id: ExchangeId::new("x1"),
            method: method.into(),
            url: url.into(),
            request_headers: Vec::new(),
            request_body: Vec::new(),
            status,
            response_headers: Vec::new(),
            response_body: Vec::new(),
            at: Timestamp(0),
        }
    }

    #[test]
    fn the_status_counts_tubes_and_names_the_socks_port_or_is_none() {
        assert_eq!(status(&TargetsView::default()), None, "nothing open: nothing shown");
        let one = TargetsView { tubes: vec![tube(40001, "a.com", 1337)], ..TargetsView::default() };
        assert_eq!(status(&one).as_deref(), Some("targets: 1 tube"));
        let both = TargetsView {
            tubes: vec![tube(40001, "a.com", 1337), tube(40002, "b.com", 22)],
            socks_port: Some(1080),
            ..TargetsView::default()
        };
        assert_eq!(status(&both).as_deref(), Some("targets: 2 tubes, socks :1080"));
        let socks_only = TargetsView { socks_port: Some(1080), ..TargetsView::default() };
        assert_eq!(status(&socks_only).as_deref(), Some("targets: socks :1080"));
    }

    #[test]
    fn an_exchange_is_one_line_of_method_url_and_status() {
        assert_eq!(exchange_line(&exchange("GET", "https://a.com/x", 200)), "GET https://a.com/x → 200");
    }
}
