//! Model providers, one folder each, and the code they share.

pub(crate) mod anthropic;
pub(crate) mod common;
pub(crate) mod gemini;
pub(crate) mod openai;
pub(crate) mod openai_compat;

#[cfg(all(test, feature = "replay"))]
mod switching_tests;
