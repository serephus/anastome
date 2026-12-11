pub mod commands;
pub mod config;
pub mod engine;
pub mod git;
pub mod github;
pub mod pathfilter;
pub mod policy;
pub mod server;
pub mod storage;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
