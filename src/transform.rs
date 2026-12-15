//! `myformer transform`: a new dump, which util.loadDump loads like the one
//! it was made from. Files of tables nothing applies to are copied as they
//! are; only cut and rewritten tables are read.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::codec::{DataWriter, Written};
use crate::config::Config;
use crate::dump::{self, Dump};
use crate::plan::{FilePlan, TablePlan};
use crate::rules::Key;
use crate::stream::{self, Source};
use crate::{Log, codec, pool, prepare, tsv};

pub struct Options {
    pub dump: PathBuf,
    pub out: PathBuf,
    pub threads: usize,
    pub zstd_level: i32,
}

struct Job<'a> {
    plan: &'a TablePlan,
    file: &'a FilePlan,
    size: u64,
}

pub fn run(config: &Config, key: &Key, opts: &Options, log: &Log) -> Result<()> {
    let started = Instant::now();
    if opts.out.exists() {
        bail!("output exists: {}", opts.out.display());
    }
    let stop = AtomicBool::new(false);
    let (dump, plans) = prepare(config, &opts.dump, opts.threads, &stop)?;
    fs::create_dir(&opts.out).with_context(|| format!("{}", opts.out.display()))?;

    copy_metadata(&dump, &opts.out)?;

    let mut jobs: Vec<Job<'_>> = Vec::new();
    for plan in &plans {
        for file in plan.files() {
            let size = match &file.src {
                Some(src) => fs::metadata(dump.path(src)).map(|m| m.len()).unwrap_or(0),
                None => 0,
            };
            jobs.push(Job { plan, file, size });
        }
    }
    // The biggest first, so no thread is left with one at the end.
    jobs.sort_by_key(|j| std::cmp::Reverse(j.size));

    let left: Vec<AtomicUsize> = plans
        .iter()
        .map(|p| AtomicUsize::new(p.files().count()))
        .collect();
    let rows: Vec<AtomicU64> = plans.iter().map(|_| AtomicU64::new(0)).collect();
    let index_of: HashMap<usize, usize> = plans
        .iter()
        .enumerate()
        .map(|(i, p)| (p.table, i))
        .collect();

    let results = pool::run(
        jobs,
        opts.threads,
        &stop,
        || Ok(()),
        |_, job| {
            let table = &dump.tables[job.plan.table];
            let written = write_file(&dump, job.plan, job.file, key, opts, &stop)
                .with_context(|| table.id())?;
            let i = index_of[&job.plan.table];
            if let Some(w) = written {
                rows[i].fetch_add(w.rows, Ordering::Relaxed);
            }
            if left[i].fetch_sub(1, Ordering::AcqRel) == 1 && job.plan.changed {
                let kept = rows[i].load(Ordering::Relaxed);
                match job.plan.rows_before {
                    Some(before) if before != kept => {
                        log.line(format_args!("{}: {kept} of {before} rows", table.id()))
                    }
                    _ => log.line(format_args!("{}: {kept} rows", table.id())),
                }
            }
            Ok((job.plan.table, job.file.dst.clone(), written))
        },
    )?;

    write_done(&dump, &plans, &results, &opts.out)?;
    let changed = plans.iter().filter(|p| p.changed).count();
    log.line(format_args!(
        "Done: {changed} tables changed, {} copied, {:.1}s",
        plans.len() - changed,
        started.elapsed().as_secs_f64()
    ));
    Ok(())
}

/// Everything but the data, with checksums off: they no longer match.
fn copy_metadata(dump: &Dump, out: &Path) -> Result<()> {
    let mut data: HashSet<String> = HashSet::new();
    for table in &dump.tables {
        for part in &table.parts {
            for f in &part.files {
                data.insert(f.clone());
                data.insert(format!("{f}.idx"));
            }
        }
    }
    for name in &dump.files {
        if data.contains(name) || name == dump::DONE || name == dump::CHECKSUMS {
            continue;
        }
        if name == dump::META {
            let mut meta: Value = serde_json::from_slice(&fs::read(dump.path(name))?)
                .with_context(|| name.clone())?;
            if let Some(m) = meta.as_object_mut()
                && m.contains_key("checksum")
            {
                m.insert("checksum".into(), Value::Bool(false));
            }
            fs::write(out.join(name), serde_json::to_vec_pretty(&meta)?)?;
            continue;
        }
        fs::copy(dump.path(name), out.join(name)).with_context(|| name.clone())?;
    }
    Ok(())
}

/// Rows and bytes of the written file, where they are known.
fn write_file(
    dump: &Dump,
    plan: &TablePlan,
    file: &FilePlan,
    key: &Key,
    opts: &Options,
    stop: &AtomicBool,
) -> Result<Option<Written>> {
    let table = &dump.tables[plan.table];
    let dst = opts.out.join(&file.dst);
    let Some(src) = &file.src else {
        let w = DataWriter::create(&dst, table.compression, opts.zstd_level)?;
        return Ok(Some(w.finish()?));
    };
    if plan.rules.is_none() && plan.filter.is_none() && file.skip == 0 {
        fs::copy(dump.path(src), &dst).with_context(|| src.clone())?;
        let idx = format!("{src}.idx");
        if dump.files.contains(&idx) {
            fs::copy(dump.path(&idx), opts.out.join(format!("{}.idx", file.dst)))
                .with_context(|| idx.clone())?;
        }
        if !plan.changed {
            return Ok(None);
        }
        return Ok(Some(match file.counted {
            Some((rows, bytes)) => Written { rows, bytes },
            None => {
                let mut r = codec::reader(&dump.path(src), table.compression)?;
                let (rows, bytes) = tsv::count_lines(&mut r).with_context(|| src.clone())?;
                Written { rows, bytes }
            }
        }));
    }
    let mut w = DataWriter::create(&dst, table.compression, opts.zstd_level)
        .with_context(|| file.dst.clone())?;
    let path = dump.path(src);
    stream::each_row(
        &Source {
            path: &path,
            compression: table.compression,
            skip: file.skip,
            filter: plan.filter.as_deref(),
            also: plan.also.as_deref(),
            rules: plan.rules.as_deref().map(|r| (r, key)),
            stop,
        },
        |row| w.row(row),
    )?;
    Ok(Some(w.finish().with_context(|| file.dst.clone())?))
}

/// mysqlsh's record of what the dump holds, with the changed tables'
/// rows, bytes and files. Written last: a dump without it is not loaded.
fn write_done(
    dump: &Dump,
    plans: &[TablePlan],
    results: &[(usize, String, Option<Written>)],
    out: &Path,
) -> Result<()> {
    let mut done: Value =
        serde_json::from_slice(&fs::read(dump.path(dump::DONE))?).with_context(|| dump::DONE)?;
    let root = done
        .as_object_mut()
        .with_context(|| format!("{}: not an object", dump::DONE))?;

    let mut by_table: HashMap<usize, Vec<(&str, Written)>> = HashMap::new();
    for (table, dst, written) in results {
        if let Some(w) = written {
            by_table.entry(*table).or_default().push((dst.as_str(), *w));
        }
    }

    let mut data_bytes = root.get("dataBytes").and_then(Value::as_u64).unwrap_or(0);
    for plan in plans.iter().filter(|p| p.changed) {
        let table = &dump.tables[plan.table];
        let files = by_table.remove(&plan.table).unwrap_or_default();
        let rows: u64 = files.iter().map(|(_, w)| w.rows).sum();
        let bytes: u64 = files.iter().map(|(_, w)| w.bytes).sum();

        let old = entry(root, "tableDataBytes", &table.schema)
            .get(&table.name)
            .and_then(Value::as_u64)
            .unwrap_or(0);
        data_bytes = data_bytes.saturating_sub(old) + bytes;
        entry(root, "tableDataBytes", &table.schema).insert(table.name.clone(), json!(bytes));
        entry(root, "tableRows", &table.schema).insert(table.name.clone(), json!(rows));

        let chunks = root
            .entry("chunkFileBytes")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .with_context(|| format!("{}: chunkFileBytes", dump::DONE))?;
        for part in &table.parts {
            for f in &part.files {
                chunks.remove(f);
            }
        }
        for (dst, w) in files {
            chunks.insert(dst.to_string(), json!(w.bytes));
        }
    }
    root.insert("dataBytes".into(), json!(data_bytes));
    fs::write(out.join(dump::DONE), serde_json::to_vec_pretty(&done)?)?;
    Ok(())
}

fn entry<'a>(
    root: &'a mut Map<String, Value>,
    key: &str,
    schema: &str,
) -> &'a mut Map<String, Value> {
    let outer = root.entry(key).or_insert_with(|| Value::Object(Map::new()));
    if !outer.is_object() {
        *outer = Value::Object(Map::new());
    }
    let inner = outer
        .as_object_mut()
        .expect("object")
        .entry(schema)
        .or_insert_with(|| Value::Object(Map::new()));
    if !inner.is_object() {
        *inner = Value::Object(Map::new());
    }
    inner.as_object_mut().expect("object")
}
