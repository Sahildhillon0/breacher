//! Shared language for the Breacher blackbox modules.
//!
//! `breacher-contracts` owns the domain types, module traits, events, error enums and
//! conformance suites that every other Breacher module speaks. It owns no logic and no I/O.

#![warn(missing_docs)]

pub mod accounts;
pub mod action;
pub mod brain;
pub mod checkpoint;
#[cfg(feature = "conformance")]
pub mod conformance;
pub mod context;
pub mod engagement;
pub mod error;
pub mod event;
pub mod evidence;
pub mod ids;
pub mod knowledge;
pub mod message;
pub mod network;
pub mod observation;
pub mod plan;
pub mod policy;
pub mod ports;
pub mod project;
pub mod sandbox;
pub mod secrets;
pub mod service;
pub mod store;
pub mod target;
pub mod terminal;
pub mod types;
pub mod worker;

pub use accounts::*;
pub use action::*;
pub use async_trait::async_trait;
pub use brain::*;
pub use checkpoint::*;
pub use context::*;
pub use engagement::*;
pub use error::*;
pub use event::*;
pub use evidence::*;
pub use ids::*;
pub use knowledge::*;
pub use message::*;
pub use network::*;
pub use observation::*;
pub use plan::*;
pub use policy::*;
pub use ports::*;
pub use project::*;
pub use sandbox::*;
pub use secrets::*;
pub use service::*;
pub use store::*;
pub use target::*;
pub use terminal::*;
pub use types::*;
pub use worker::*;
