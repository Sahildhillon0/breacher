//! A source's connection to its server: up, or why not and when to try again.

use std::time::{Duration, Instant};

use super::{Client, McpTool};

/// How long a server that did not start is left alone before the tool list tries it again; a
/// direct call still tries at once (D-145).
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(30);

/// A running connection and what it offers.
pub(crate) struct Up {
    pub client: Client,
    pub tools: Vec<McpTool>,
}

/// The connection, started when it is first needed and again after it breaks.
#[derive(Default)]
pub(crate) struct Link {
    pub up: Option<Up>,
    /// What stopped it last, for the source's status.
    pub failed: Option<String>,
    /// When a server that did not start may be tried again by the tool list.
    pub retry_at: Option<Instant>,
}

impl Link {
    /// Whether the server should be left alone for now: the tool list, asked for on every step,
    /// would otherwise wait out a dead server's timeout each time.
    pub(crate) fn cooling(&self) -> bool {
        self.up.is_none() && self.retry_at.is_some_and(|at| at > Instant::now())
    }

    pub(crate) fn started(&mut self, up: Up) {
        *self = Self { up: Some(up), ..Self::default() };
    }

    pub(crate) fn did_not_start(&mut self, why: String) {
        *self = Self { up: None, failed: Some(why), retry_at: Some(Instant::now() + RETRY_AFTER) };
    }

    /// The connection broke in use. It worked until now, so the next use starts it again at once.
    pub(crate) fn broke(&mut self, why: String) {
        *self = Self { failed: Some(why), ..Self::default() };
    }
}
