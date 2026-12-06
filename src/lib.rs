//! Anonymises and cuts mysqlsh dumps, into a new dump or straight into a
//! server.

pub mod codec;
pub mod config;
pub mod dump;
pub mod import;
pub mod log;
pub mod plan;
pub mod pool;
pub mod rules;
pub mod server;
pub mod sql;
pub mod stream;
pub mod transform;
pub mod tsv;

use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::Result;

pub use crate::config::Config;
pub use crate::log::Log;
pub use crate::rules::Key;

/// Reads the dump, binds the ruleset to it and plans every table.
pub fn prepare(
    config: &Config,
    dir: &Path,
    threads: usize,
    stop: &AtomicBool,
) -> Result<(dump::Dump, Vec<plan::TablePlan>)> {
    let dump = dump::Dump::open(dir)?;
    let settings = rules::bind(config, &dump)?;
    let plans = plan::plan(&dump, &settings, threads, stop)?;
    Ok((dump, plans))
}
