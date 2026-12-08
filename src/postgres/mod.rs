//! The PostgreSQL adapter: state-file parser, scratch database, build,
//! catalog reader, renderer, planner, prune and the target state.

mod analyze;
mod build;
mod catalog;
mod lex;
mod parse;
mod plan;
mod prune;
mod render;
mod scratch;
mod target;

pub use analyze::*;
pub use build::*;
pub use catalog::*;
pub use parse::*;
pub use plan::*;
pub use prune::*;
pub use render::*;
pub use scratch::*;
pub use target::*;

/// Adapter result: errors are boxed, messages are what the user sees.
pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

// Schemas that belong to rizome and are never part of a user schema.
pub const STATE_SCHEMA: &str = "rizome_migration"; // engine state on targets
pub const TOOLS_SCHEMA: &str = "rizome_tools"; // plpgsql_check on scratch databases
