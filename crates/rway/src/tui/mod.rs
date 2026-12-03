pub mod app;
pub mod colab;
pub mod data;
pub mod dump_html;
pub mod entry;
pub mod gpu;
pub mod markdown;
pub mod model;
pub mod ui;
pub(crate) mod ui_compute;
pub(crate) mod ui_events;
pub(crate) mod ui_modals;
pub(crate) mod ui_overview;
pub(crate) mod ui_quota;
pub(crate) mod ui_work;
pub mod width;

use crate::common::Res;

/// Entry point for `rway tui [OPTIONS]` (in-process; no external TUI binary).
pub fn command(args: &[String]) -> Res<i32> {
    Ok(entry::run_args(args))
}
