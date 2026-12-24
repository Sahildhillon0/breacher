//! `breacher-knowledge` — connects to external memory and context sources.
//!
//! The contract lives in `breacher-contracts`. A private MCP client (stdio and streamable HTTP)
//! reaches the servers that sources are built on; CodeGraph and Context7 were the first (Stage
//! 10), claude-mem and the Obsidian vault followed in Stage 11, and skills and user MCP servers
//! in Stage 12, and the agent's own memory as layered git notes in Stage 16.

mod claude_mem;
mod codegraph;
mod context7;
pub mod fake;
mod mcp;
mod memory;
mod obsidian;
mod paths;
mod skills;
mod sources;
mod user_mcp;

pub use claude_mem::ClaudeMem;
pub use codegraph::CodeGraph;
pub use context7::Context7;
pub use memory::Memory;
pub use obsidian::Obsidian;
pub use skills::{SkillInfo, Skills};
pub use sources::Sources;
pub use user_mcp::{ServerConfig, Transport, UserMcp};
