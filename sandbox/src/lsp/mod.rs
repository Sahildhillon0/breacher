//! The language-server client behind `Diagnostics`, `Definition`, `References` and `Hover` (#8).
//!
//! It lives on the sandbox's side of the protocol, where the files are: inside `breacher-sandboxd`
//! for the bubblewrap backend and in the process for the host backend (both include this
//! module). A language server runs the project's build scripts and macros, so for a sandboxed
//! place it never runs outside the sandbox.

mod client;
mod rpc;
mod servers;
mod service;
#[cfg(test)]
mod tests;
mod text;
mod uri;

pub(crate) use servers::on_path;
pub use servers::{LspConfig, LspLanguage};
pub(crate) use service::{Files, Lsp, Spawn, Transport};
