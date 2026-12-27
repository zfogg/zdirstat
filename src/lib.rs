#![cfg_attr(windows, feature(windows_by_handle))]

pub mod api;
pub mod appearance;
pub mod archive;
pub mod candidates;
pub mod cleanup;
pub mod config;
pub mod daemon;
pub mod docker;
pub mod file_type;
pub mod index;
pub mod map;
pub mod palette;
pub mod png_export;
pub mod profile;
pub mod query;
pub mod scan;
pub mod snapshot;
pub mod telemetry;
pub mod tree;
pub mod tui;
pub mod util;
pub mod utils;
pub mod volumes;

mod accounting;
pub mod flow;
pub mod loading;
mod operation_metrics;
