//! agnt — one list for local Claude Code and Codex sessions.
//!
//! Module map:
//! - `cli`: clap parsing and non-interactive output
//! - `app`: event loop, actions, in-memory state
//! - `model`: Session, RuntimeState, WorkflowState, Link, Capability
//! - `ui`: list, inputs, detail, dialogs
//! - `providers::{claude,codex}`: discovery, launch, attach, observation
//! - `shell`: the one-line shell behind the prompt's shell mode
//! - `terminal`: terminal ownership hand-off and restoration
//! - `transcript`: conversation turns read from the tools' own files
//! - `storage`: metadata, cache, locking, schema
//! - `git` / `github`: cwd git info and link enrichment
//! - `workspace`: what git last said about live directories
//! - `inferred`: pull requests `gh` suggests for live sessions' branches
//! - `approval`: permission prompts answered from the list, through a hook
//! - `hook_setup`: adding that hook to the tools' settings and taking it out

pub mod app;
pub mod approval;
pub mod cli;
pub mod git;
pub mod github;
pub mod hook_setup;
pub mod inferred;
pub mod model;
pub mod providers;
pub mod shell;
pub mod storage;
pub mod terminal;
pub mod transcript;
pub mod ui;
pub mod workspace;
