//! The preci org server. It hands out signed policy bundles, checks signed run results, and decides
//! what the GitHub App posts as `preci/verified`.

pub mod admin;
pub mod app;
pub mod auth;
pub mod bundles;
pub mod clock;
pub mod decide;
pub mod dispatch;
pub mod evaluate;
pub mod fingerprints;
pub mod forge;
pub mod github;
pub mod hosts;
pub mod http;
pub mod identity;
pub mod intake;
pub mod jobs;
pub mod llm_proxy;
pub mod overrides;
pub mod savings;
pub mod scim;
pub mod serve;
pub mod settings;
pub mod setup;
pub mod store;
#[cfg(feature = "testutil")]
pub mod testutil;
pub mod ui;

pub use app::{App, PullRequest, router, routes};
pub use store::crypto_provider;
