#![allow(
    clippy::assigning_clones,
    clippy::if_not_else,
    clippy::match_same_arms,
    clippy::needless_pass_by_value,
    clippy::too_many_lines,
    clippy::wildcard_imports
)]

mod approval;
mod context_bridge;
mod interaction;
pub mod plugin;

pub use plugin::{PLUGIN_ID, RUNNER_ID, plugin, runner};
