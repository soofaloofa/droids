//! droids: long-running Claude Code droid personas you hand tasks and goals to.
//!
//! A small local scheduler wakes each droid up, runs a headless `claude -p`
//! session for it, and keeps going until the work is done. A droid's only
//! integration is the `droid` CLI, which it calls through its normal Bash tool.

pub mod actions;
pub mod cli;
pub mod config;
pub mod daemon;
pub mod db;
pub mod ledger;
pub mod notify;
pub mod paths;
pub mod prompts;
pub mod render;
pub mod runner;
pub mod text;
pub mod ui;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
