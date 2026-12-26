//! The preci command line as a library: the run pipeline and the command implementations.
//!
//! `main.rs` is a thin wrapper. Other crates (the MCP server, the hook handlers) call the
//! pipeline through this library.

mod agent_yes;
mod alive;
pub mod approvals;
mod background;
mod ci_change;
pub mod cmd;
mod contacts;
mod drift;
pub mod evals;
mod fix;
mod foreign;
mod given;
mod gone;
mod heavy;
mod hint;
pub mod host;
mod hosted_mark;
mod install_state;
mod machine;
pub mod main_branch;
pub mod output;
pub mod parts;
pub mod pipeline;
mod prep;
mod probe;
mod repo_file;
mod repo_parts;
pub mod resolve;
mod select;
mod shared;
#[cfg(debug_assertions)]
mod test_root;
pub mod trust;
pub mod ux;
pub mod verify;
mod worktree_record;

pub use pipeline::{
    PipelineError, PipelineOpts, RunOutcome, new_run_id, run_pipeline, run_pipeline_full,
};
pub use resolve::resolve_config;
