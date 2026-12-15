//! `myformer import`: the dump, cut and rewritten on the way, straight into
//! a server, as util.loadDump loads one: the same session settings, DDL in
//! the same order, and the rows through LOAD DATA LOCAL INFILE on several
//! connections at once. Nothing is written to disk.
//!
//! A table with rows to load is created without its secondary indexes and
//! foreign keys, as loadDump's `deferTableIndexes: 'all'` does: the server
//! builds each index once from the loaded rows, on the connection that
//! loaded the table's last file, rather than keeping every index up to
//! date row by row. The foreign keys follow once every table is in.
//!
//! `rename` loads a schema under another name: the scripts are rewritten
//! as they are run (`sql::rename_schemas`), and the rows go to the new name.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use mysql::prelude::Queryable;
use mysql::{Conn, LocalInfileHandler};

use crate::codec::Compression;
use crate::config::Config;
use crate::dump::{Dump, Part, Table};
use crate::plan::TablePlan;
use crate::rules::{Key, RowFilter, TableRules};
use crate::server::Server;
use crate::sql::{Deferred, defer_indexes, quote_name, quote_string, rename_schemas, statements};
use crate::stream::{self, Source};
use crate::{Log, pool, prepare};

pub struct Options {
    pub dump: PathBuf,
    pub server: Server,
    pub threads: usize,
    /// Drop the dump's schemas first where they exist.
    pub flush: bool,
    /// Schemas to load under another name: (in the dump, on the server).
    pub rename: Vec<(String, String)>,
}

/// The name each schema of the dump loads as.
struct Names(HashMap<String, String>);

impl Names {
    fn check(dump: &Dump, pairs: &[(String, String)]) -> Result<Names> {
        let mut map = HashMap::new();
        for (old, new) in pairs {
            if !dump.schemas.iter().any(|s| &s.name == old) {
                bail!("--rename-schema {old}: no such schema in the dump");
            }
            if new.is_empty() {
                bail!("--rename-schema {old}: needs a new name");
            }
            if new.chars().count() > 64 {
                bail!("--rename-schema {old}: {new} is longer than 64 characters");
            }
            if new.ends_with(' ') {
                bail!("--rename-schema {old}: a name cannot end with a space");
            }
            if map.insert(old.clone(), new.clone()).is_some() {
                bail!("--rename-schema {old}: given twice");
            }
        }
        map.retain(|old, new| old != new);
        let names = Names(map);
        let mut seen: HashMap<&str, &str> = HashMap::new();
        for schema in &dump.schemas {
            let to = names.of(&schema.name);
            if let Some(other) = seen.insert(to, &schema.name) {
                bail!(
                    "--rename-schema: {other} and {} would both load as {to}",
                    schema.name
                );
            }
        }
        Ok(names)
    }

    fn of<'a>(&'a self, schema: &'a str) -> &'a str {
        self.0.get(schema).map_or(schema, String::as_str)
    }

    fn table(&self, table: &Table) -> String {
        format!("{}.{}", self.of(&table.schema), table.name)
    }

    /// The table on the server, quoted for a statement.
    fn target(&self, table: &Table) -> String {
        format!(
            "{}.{}",
            quote_name(self.of(&table.schema)),
            quote_name(&table.name)
        )
    }
}

type Feed = Box<dyn FnOnce(&mut dyn Write) -> Result<()> + Send>;

struct Worker {
    conn: Conn,
    feed: Arc<Mutex<Option<Feed>>>,
    failure: Arc<Mutex<Option<anyhow::Error>>>,
}

struct Load {
    plan: usize,
    part: usize,
    src: String,
    skip: u64,
    size: u64,
}

pub fn run(config: &Config, key: &Key, opts: &Options, log: &Log) -> Result<()> {
    let started = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let (dump, plans) = prepare(config, &opts.dump, opts.threads, &stop)?;
    let names = Names::check(&dump, &opts.rename)?;
    opts.server.check()?;

    let mut admin = session(&opts.server, &dump)?;
    let infile: Option<i64> = admin.query_first("SELECT @@GLOBAL.local_infile")?;
    if infile != Some(1) {
        bail!("local_infile is OFF on the server");
    }
    let mut existing = Vec::new();
    for schema in &dump.schemas {
        let name = names.of(&schema.name);
        let found: Option<String> = admin.exec_first(
            "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
            (name,),
        )?;
        if found.is_some() {
            existing.push(name.to_string());
        }
    }
    if !existing.is_empty() && !opts.flush {
        bail!(
            "schema exists: {} (--flush drops it first)",
            existing.join(", ")
        );
    }
    for name in &existing {
        admin.query_drop(format!("DROP DATABASE {}", quote_name(name)))?;
        log.line(format_args!("{name}: dropped"));
    }

    let run = |conn: &mut Conn, name: &str, schema: Option<&str>| {
        script(conn, &dump, &names, name, schema, false).map(drop)
    };
    run(&mut admin, "@.sql", None)?;
    for schema in dump.schemas.iter().filter(|s| s.includes_ddl) {
        run(&mut admin, &format!("{}.sql", schema.basename), None)?;
    }
    let mut deferred: Vec<Option<Deferred>> = dump.tables.iter().map(|_| None).collect();
    for plan in &plans {
        let table = &dump.tables[plan.table];
        if table.includes_ddl {
            let defer = plan.files().any(|f| f.src.is_some());
            let name = format!("{}.sql", table.basename);
            deferred[plan.table] =
                script(&mut admin, &dump, &names, &name, Some(&table.schema), defer)?;
        }
    }
    for schema in dump.schemas.iter().filter(|s| s.includes_views_ddl) {
        for (_, base) in &schema.views {
            run(&mut admin, &format!("{base}.pre.sql"), Some(&schema.name))?;
        }
    }

    load(&dump, &names, &plans, &deferred, key, opts, log, &stop)?;

    for (table, d) in dump.tables.iter().zip(&deferred) {
        for fk in d.iter().flat_map(|d| &d.foreign_keys) {
            admin
                .query_drop(format!("ALTER TABLE {} ADD {fk}", names.target(table)))
                .with_context(|| format!("{}: {fk}", names.table(table)))?;
        }
    }
    for table in dump.tables.iter().filter(|t| t.has_triggers) {
        run(
            &mut admin,
            &format!("{}.triggers.sql", table.basename),
            Some(&table.schema),
        )?;
    }
    for schema in dump.schemas.iter().filter(|s| s.includes_views_ddl) {
        for (_, base) in &schema.views {
            run(&mut admin, &format!("{base}.sql"), Some(&schema.name))?;
        }
    }
    run(&mut admin, "@.post.sql", None)?;

    log.line(format_args!(
        "Done: {} tables, {:.1}s",
        plans.len(),
        started.elapsed().as_secs_f64()
    ));
    Ok(())
}

fn session(server: &Server, dump: &Dump) -> Result<Conn> {
    let mut conn = server.connect()?;
    // As util.loadDump sets up each of its sessions.
    for s in [
        "SET SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO'",
        "SET SESSION net_read_timeout = 1800",
        "SET SESSION wait_timeout = 31536000",
        "SET sql_quote_show_create = 1",
        "SET foreign_key_checks = 0",
        "SET unique_checks = 0",
    ] {
        conn.query_drop(s)?;
    }
    conn.query_drop(format!("SET NAMES {}", quote_string(&dump.charset)))?;
    if dump.tz_utc {
        conn.query_drop("SET TIME_ZONE = '+00:00'")?;
    }
    Ok(conn)
}

/// Runs one of the dump's scripts, where the dump has it. With `defer`, its
/// CREATE TABLE goes without the secondary indexes and foreign keys, and
/// they are what comes back.
fn script(
    conn: &mut Conn,
    dump: &Dump,
    names: &Names,
    name: &str,
    schema: Option<&str>,
    defer: bool,
) -> Result<Option<Deferred>> {
    if !dump.files.contains(name) {
        return Ok(None);
    }
    let text = fs::read_to_string(dump.path(name)).with_context(|| name.to_string())?;
    if let Some(schema) = schema {
        conn.query_drop(format!("USE {}", quote_name(names.of(schema))))?;
    }
    let mut deferred = None;
    for stmt in statements(&text) {
        let stmt = rename_schemas(&stmt, &names.0);
        let taken = if defer { defer_indexes(&stmt) } else { None };
        let sql = taken.as_ref().map_or(stmt.as_ref(), |d| d.create.as_str());
        conn.query_drop(sql).with_context(|| {
            let first = stmt.lines().next().unwrap_or_default();
            format!("{name}: {first}")
        })?;
        deferred = deferred.or(taken);
    }
    Ok(deferred)
}

/// Adds the indexes `defer_indexes` took out of a table's CREATE TABLE, as
/// util.loadDump does once the table's rows are in. Where the server runs
/// out of room for its sort files, a batch is split in two and tried again.
fn add_indexes(conn: &mut Conn, target: &str, deferred: &Deferred) -> Result<()> {
    /// ER_TEMP_FILE_WRITE_FAILURE
    const TEMP_FILE_FULL: u16 = 1878;
    let parallel = conn.server_version() >= (8, 0, 27);
    let mut batches: VecDeque<Vec<&str>> = deferred.index_batches(parallel).into();
    while let Some(batch) = batches.pop_front() {
        let adds: Vec<String> = batch.iter().map(|c| format!("ADD {c}")).collect();
        match conn.query_drop(format!("ALTER TABLE {target} {}", adds.join(", "))) {
            Ok(()) => {}
            Err(mysql::Error::MySqlError(e)) if e.code == TEMP_FILE_FULL && batch.len() > 1 => {
                let (a, b) = batch.split_at(batch.len() / 2);
                batches.push_front(b.to_vec());
                batches.push_front(a.to_vec());
            }
            Err(e) => return Err(anyhow::Error::from(e).context("adding indexes")),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn load(
    dump: &Dump,
    names: &Names,
    plans: &[TablePlan],
    deferred: &[Option<Deferred>],
    key: &Key,
    opts: &Options,
    log: &Log,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    let mut loads = Vec::new();
    for (i, plan) in plans.iter().enumerate() {
        for (p, part) in plan.parts.iter().enumerate() {
            for file in &part.files {
                if let Some(src) = &file.src {
                    loads.push(Load {
                        plan: i,
                        part: p,
                        src: src.clone(),
                        skip: file.skip,
                        size: fs::metadata(dump.path(src)).map(|m| m.len()).unwrap_or(0),
                    });
                }
            }
        }
    }
    loads.sort_by_key(|l| std::cmp::Reverse(l.size));

    let left: Vec<AtomicUsize> = plans
        .iter()
        .map(|p| AtomicUsize::new(p.files().filter(|f| f.src.is_some()).count()))
        .collect();
    let rows: Vec<AtomicU64> = plans.iter().map(|_| AtomicU64::new(0)).collect();
    let warnings: Vec<AtomicU64> = plans.iter().map(|_| AtomicU64::new(0)).collect();
    for (i, plan) in plans.iter().enumerate() {
        if left[i].load(Ordering::Relaxed) == 0 {
            log.line(format_args!(
                "{}: 0 rows",
                names.table(&dump.tables[plan.table])
            ));
        }
    }

    pool::run(
        loads,
        opts.threads,
        stop,
        || worker(&opts.server, dump),
        |w, job| {
            let plan = &plans[job.plan];
            let table = &dump.tables[plan.table];
            let part = &table.parts[plan.parts[job.part].part];
            let id = names.table(table);
            let statement = load_statement(dump, table, part, &job.src, names.of(&table.schema));
            let (n, warned) = load_one(
                w,
                dump,
                table,
                &id,
                statement,
                plan.rules.clone(),
                [plan.filter.clone(), plan.also.clone()],
                &job,
                key,
                stop,
                log,
            )
            .with_context(|| id.clone())?;
            rows[job.plan].fetch_add(n, Ordering::Relaxed);
            warnings[job.plan].fetch_add(warned, Ordering::Relaxed);
            if left[job.plan].fetch_sub(1, Ordering::AcqRel) == 1 {
                if let Some(d) = &deferred[plan.table] {
                    add_indexes(&mut w.conn, &names.target(table), d)
                        .with_context(|| id.clone())?;
                }
                let n = rows[job.plan].load(Ordering::Relaxed);
                match warnings[job.plan].load(Ordering::Relaxed) {
                    0 => log.line(format_args!("{id}: {n} rows")),
                    w => log.line(format_args!("{id}: {n} rows, {w} warnings")),
                }
            }
            Ok(())
        },
    )?;
    Ok(())
}

fn worker(server: &Server, dump: &Dump) -> Result<Worker> {
    let mut conn = session(server, dump)?;
    let feed: Arc<Mutex<Option<Feed>>> = Arc::new(Mutex::new(None));
    let failure: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
    let (slot, failed) = (feed.clone(), failure.clone());
    // Only ever the rows this connection was asked to send: a file the
    // server names is never read.
    conn.set_local_infile_handler(Some(LocalInfileHandler::new(move |_, infile| {
        let Some(feed) = slot.lock().expect("feed").take() else {
            return Err(io::Error::other("server asked for a file it was not sent"));
        };
        let mut w = BufWriter::with_capacity(256 * 1024, infile);
        let result = feed(&mut w).and_then(|()| w.flush().map_err(anyhow::Error::from));
        result.map_err(|e| {
            let message = format!("{e:#}");
            *failed.lock().expect("failure") = Some(e);
            io::Error::other(message)
        })
    })));
    Ok(Worker {
        conn,
        feed,
        failure,
    })
}

#[allow(clippy::too_many_arguments)]
fn load_one(
    w: &mut Worker,
    dump: &Dump,
    table: &Table,
    id: &str,
    statement: String,
    rules: Option<Arc<TableRules>>,
    [filter, also]: [Option<Arc<RowFilter>>; 2],
    job: &Load,
    key: &Key,
    stop: &Arc<AtomicBool>,
    log: &Log,
) -> Result<(u64, u64)> {
    let path = dump.path(&job.src);
    let compression: Compression = table.compression;
    let (skip, key, stop) = (job.skip, key.clone(), stop.clone());
    let feed: Feed = Box::new(move |out: &mut dyn Write| {
        stream::each_row(
            &Source {
                path: &path,
                compression,
                skip,
                filter: filter.as_deref(),
                also: also.as_deref(),
                rules: rules.as_deref().map(|r| (r, &key)),
                stop: &stop,
            },
            |row| {
                out.write_all(row)?;
                out.write_all(b"\n")
            },
        )
    });
    *w.feed.lock().expect("feed") = Some(feed);
    let result = w.conn.query_drop(statement);
    w.feed.lock().expect("feed").take();
    if let Err(e) = result {
        if let Some(cause) = w.failure.lock().expect("failure").take() {
            return Err(cause);
        }
        return Err(anyhow::Error::from(e).context(job.src.clone()));
    }

    let info = w.conn.info_str().into_owned();
    let records = info_number(&info, "Records:");
    let warned = info_number(&info, "Warnings:");
    if warned > 0 {
        let shown: Vec<(String, u32, String)> = w.conn.query("SHOW WARNINGS LIMIT 3")?;
        for (level, code, message) in shown {
            log.line(format_args!("{id}: {}: {level} {code}: {message}", job.src));
        }
    }
    Ok((records, warned))
}

/// A number from the server's "Records: 3  Deleted: 0  Skipped: 0
/// Warnings: 0".
fn info_number(info: &str, label: &str) -> u64 {
    info.split(label)
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// As util.loadDump builds it, from the table's metadata, into the table
/// in `schema`.
pub fn load_statement(dump: &Dump, table: &Table, part: &Part, file: &str, schema: &str) -> String {
    let d = &table.dialect;
    let mut s = format!(
        "LOAD DATA LOCAL INFILE {} REPLACE INTO TABLE {}.{} ",
        quote_string(file),
        quote_name(schema),
        quote_name(&table.name)
    );
    if let Some(p) = &part.partition {
        s += &format!("PARTITION ({}) ", quote_name(p));
    }
    s += &format!(
        "CHARACTER SET {} FIELDS TERMINATED BY {}",
        quote_string(table.charset.as_deref().unwrap_or(&dump.charset)),
        quote_string(&d.fields_terminated_by)
    );
    if !d.fields_enclosed_by.is_empty() {
        if d.fields_optionally_enclosed {
            s += " OPTIONALLY";
        }
        s += &format!(" ENCLOSED BY {}", quote_string(&d.fields_enclosed_by));
    }
    s += &format!(
        " ESCAPED BY {} LINES STARTING BY '' TERMINATED BY {}",
        quote_string(&d.fields_escaped_by),
        quote_string(&d.lines_terminated_by)
    );
    let decoded = |c: &str| {
        table
            .decode
            .iter()
            .find(|(d, _)| d == c)
            .map(|(_, f)| f.as_str())
    };
    let columns: Vec<String> = table
        .columns
        .iter()
        .map(|c| match decoded(c) {
            Some(_) => format!("@{}", quote_name(c)),
            None => quote_name(c),
        })
        .collect();
    s += &format!(" ({})", columns.join(", "));
    let sets: Vec<String> = table
        .decode
        .iter()
        .filter(|(_, f)| !f.is_empty())
        .map(|(c, f)| match f.as_str() {
            "UNHEX" | "FROM_BASE64" => format!("{} = {f}(@{})", quote_name(c), quote_name(c)),
            expr => format!("{} = ({expr})", quote_name(c)),
        })
        .collect();
    if !sets.is_empty() {
        s += &format!(" SET {}", sets.join(", "));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn statement_as_load_dump_builds_it() {
        let dump =
            Dump::open(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dump")).unwrap();
        let users = dump.tables.iter().find(|t| t.name == "users").unwrap();
        assert_eq!(
            load_statement(
                &dump,
                users,
                &users.parts[0],
                "shop@users@@0.tsv.zst",
                "shop"
            ),
            "LOAD DATA LOCAL INFILE 'shop@users@@0.tsv.zst' REPLACE INTO TABLE `shop`.`users` \
             CHARACTER SET 'utf8mb4' FIELDS TERMINATED BY '\\t' ESCAPED BY '\\\\' \
             LINES STARTING BY '' TERMINATED BY '\\n' \
             (`id`, `email`, `login`, `name`, `phone`, `pin`, `bio`, @`avatar`, @`ip`, @`flags`, \
             @`loc`, `meta`, `price`, `created_at`, `seen_at`) \
             SET `avatar` = FROM_BASE64(@`avatar`), `ip` = FROM_BASE64(@`ip`), \
             `flags` = FROM_BASE64(@`flags`), `loc` = FROM_BASE64(@`loc`)"
        );
        let events = dump.tables.iter().find(|t| t.name == "events").unwrap();
        assert!(
            load_statement(&dump, events, &events.parts[2], "f", "shop_dev")
                .contains("INTO TABLE `shop_dev`.`events` PARTITION (`p2`) CHARACTER SET")
        );
    }

    #[test]
    fn server_info_numbers() {
        let info = "Records: 1500  Deleted: 0  Skipped: 0  Warnings: 2";
        assert_eq!(info_number(info, "Records:"), 1500);
        assert_eq!(info_number(info, "Warnings:"), 2);
        assert_eq!(info_number("", "Records:"), 0);
    }
}
