//! preci structured parsers and agent digest.

pub mod budget;
pub mod command;
mod compiler;
pub mod fallback;
mod log_tests;
pub mod not_found;
pub mod old;
pub mod parse;
pub mod render_agent;
pub mod render_human;
pub mod shortage;

pub use budget::{MAX_CHARS, estimate_tokens};
pub use compiler::compiler_errors;
pub use fallback::{fallback_failures, without_colors};
pub use log_tests::log_tests;
pub use not_found::{missing_program, real_failures};
pub use parse::{ParseInput, Parsed, inject_reporter, parse, parse_in};
pub use render_agent::{
    HOSTED_NOTE, guard_finding, render_agent, render_agent_within, render_for_sending,
};
pub use render_human::render_human;
