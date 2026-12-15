//! The kept rows of one data file, through the rules, a row at a time.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};

use crate::codec::{self, Compression};
use crate::rules::{Key, RowEditor, RowFilter, TableRules};
use crate::tsv;

/// How often a long file checks whether to stop, in rows.
const CHECK_EVERY: u64 = 64 * 1024;

pub struct Source<'a> {
    pub path: &'a Path,
    pub compression: Compression,
    /// Rows at the start of the file that `keep` leaves out.
    pub skip: u64,
    /// Decides the rows after `skip` (`follow`).
    pub filter: Option<&'a RowFilter>,
    /// Decides the `skip` rows, which are otherwise never read (`also`).
    pub also: Option<&'a RowFilter>,
    pub rules: Option<(&'a TableRules, &'a Key)>,
    pub stop: &'a AtomicBool,
}

/// Calls `row` with every row written, without its newline: those the
/// filters keep, through the rules.
pub fn each_row(src: &Source<'_>, mut row: impl FnMut(&[u8]) -> io::Result<()>) -> Result<()> {
    let name = src
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut r = codec::reader(src.path, src.compression).with_context(|| name.clone())?;
    let mut n = 0;
    if src.also.is_none() {
        tsv::skip_lines(&mut r, src.skip).with_context(|| name.clone())?;
        n = src.skip;
    }
    let mut editor = src.rules.map(|(rules, key)| RowEditor::new(rules, key));
    let mut failure = None;
    let result = tsv::for_each_line(&mut r, |line| {
        n += 1;
        if n.is_multiple_of(CHECK_EVERY) && src.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other("stopped"));
        }
        let filter = if n <= src.skip { src.also } else { src.filter };
        if let Some(filter) = filter {
            match filter.keeps(line) {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(e) => {
                    failure = Some(e.context(format!("row {n}")));
                    return Err(io::Error::other("filter failed"));
                }
            }
        }
        match &mut editor {
            None => row(line),
            Some(editor) => match editor.apply(line) {
                Ok(out) => row(out),
                Err(e) => {
                    failure = Some(e.context(format!("row {n}")));
                    Err(io::Error::other("rule failed"))
                }
            },
        }
    });
    match (result, failure) {
        (Ok(()), _) => Ok(()),
        (Err(_), Some(e)) => Err(e.context(name)),
        (Err(e), None) => Err(anyhow::Error::from(e).context(name)),
    }
}
