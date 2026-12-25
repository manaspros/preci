//! Shared contracts for preci: config model, run report, hashing, git access, state paths.
//!
//! Every other preci crate builds on the names defined here.

pub mod agent;
pub mod atomic;
pub mod config;
pub mod git;
pub mod hash;
pub mod inside;
pub mod lock;
pub mod paths;
pub mod policy;
pub mod proc;
pub mod repo_name;
pub mod report;
pub mod retry;
pub mod starter;
