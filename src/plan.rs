//! Which rows of which data files go where.
//!
//! mysqlsh dumps a table's rows in primary key order, chunk after chunk, so
//! the newest rows are at the end of the last chunk. `keep` counts rows from
//! the last chunk backwards until it has enough: only the chunks it keeps
//! are ever read.
//!
//! `follow` reads the keys of the rows a followed table keeps into memory,
//! once per followed table, and every row of the following table is checked
//! against them on its way out. `also` reads the values of a column from the
//! rows another table keeps, and the rows `keep` leaves out are read and
//! checked against them instead of skipped.
//!
//! A table's filters are built once the tables they read are settled, so a
//! table that follows one with `also`, or that `also` reads from a following
//! one, sees the rows that table ends up with.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, bail};

use crate::codec;
use crate::dump::{Dump, Table};
use crate::pool;
use crate::rules::{Keys, Pick, RowFilter, TableRules, TableSettings};
use crate::stream::{self, Source};
use crate::tsv;

#[derive(Debug)]
pub struct TablePlan {
    /// Index into `dump.tables`.
    pub table: usize,
    pub rules: Option<Arc<TableRules>>,
    /// Leaves out the rows that point at rows a followed table does not keep.
    pub filter: Option<Arc<RowFilter>>,
    /// Keeps, of the rows `keep` leaves out, those that rows other tables
    /// keep point at.
    pub also: Option<Arc<RowFilter>>,
    /// Rows are cut or rewritten: the dump's numbers for it no longer hold.
    pub changed: bool,
    /// Rows in the dump, where known.
    pub rows_before: Option<u64>,
    pub parts: Vec<PartPlan>,
}

#[derive(Debug)]
pub struct PartPlan {
    /// Index into the table's parts.
    pub part: usize,
    /// In row order. Never empty: a part with no rows left gets one empty
    /// file, as mysqlsh writes for an empty table.
    pub files: Vec<FilePlan>,
}

#[derive(Debug, Clone)]
pub struct FilePlan {
    /// None: an empty file.
    pub src: Option<String>,
    /// Rows at the start of `src` that `keep` leaves out: never read, or
    /// with `also` read for the rows it keeps.
    pub skip: u64,
    /// Rows and bytes of what is kept, where counted.
    pub counted: Option<(u64, u64)>,
    /// Its name in a dump that is written.
    pub dst: String,
}

impl TablePlan {
    pub fn files(&self) -> impl Iterator<Item = &FilePlan> {
        self.parts.iter().flat_map(|p| p.files.iter())
    }
}

/// Plans every table of the dump. Tables with `keep` are counted in
/// parallel, then the filters of `follow` and `also` are built.
pub fn plan(
    dump: &Dump,
    settings: &HashMap<usize, TableSettings>,
    threads: usize,
    stop: &AtomicBool,
) -> Result<Vec<TablePlan>> {
    let mut plans: Vec<Option<TablePlan>> = (0..dump.tables.len()).map(|_| None).collect();
    let mut cuts = Vec::new();
    for (i, table) in dump.tables.iter().enumerate() {
        let s = settings.get(&i);
        let rules = s.and_then(|s| s.rules.clone());
        let keep = s.and_then(|s| s.keep);
        let every_file = s.is_some_and(|s| !s.also.is_empty());
        let rows_before = dump.rows_of(table);
        match keep {
            // Nothing to leave out, mysqlsh counted.
            Some(n) if rows_before.is_some_and(|rows| rows <= n) => {
                plans[i] = Some(whole(i, table, rules, rows_before));
            }
            Some(n) => cuts.push((i, n, every_file, rules)),
            None => plans[i] = Some(whole(i, table, rules, rows_before)),
        }
    }

    let counted = pool::run(
        cuts,
        threads,
        stop,
        || Ok(()),
        |_, (i, n, every_file, rules)| {
            let table = &dump.tables[i];
            cut(dump, i, table, n, every_file, rules, dump.rows_of(table))
                .with_context(|| table.id())
                .map(|p| (i, p))
        },
    )?;
    for (i, p) in counted {
        plans[i] = Some(p);
    }
    let mut plans: Vec<TablePlan> = plans.into_iter().map(|p| p.expect("planned")).collect();
    settle(dump, settings, &mut plans, threads, stop)?;
    Ok(plans)
}

/// Builds each table's `follow` and `also` filters once the tables they
/// read are settled: what those keep is then final. Each column is read
/// once, whoever needs it, and those that are ready are read in parallel.
fn settle(
    dump: &Dump,
    settings: &HashMap<usize, TableSettings>,
    plans: &mut [TablePlan],
    threads: usize,
    stop: &AtomicBool,
) -> Result<()> {
    // `also` only where `keep` leaves rows out for it to look at.
    let needs = |i: usize, s: &TableSettings| -> Vec<Pick> {
        let also = plans[i].files().any(|f| f.skip > 0);
        s.follow
            .iter()
            .map(|f| f.key)
            .chain(s.also.iter().filter(|_| also).map(|a| a.from))
            .collect()
    };
    let mut waiting: Vec<(usize, &TableSettings, Vec<Pick>)> = Vec::new();
    for (&i, s) in settings {
        let picks = needs(i, s);
        if !picks.is_empty() {
            waiting.push((i, s, picks));
        }
    }
    waiting.sort_by_key(|(i, _, _)| *i);
    let mut unsettled: HashSet<usize> = waiting.iter().map(|(i, _, _)| *i).collect();
    let mut read: HashMap<Pick, Arc<Keys>> = HashMap::new();
    while !waiting.is_empty() {
        let mut seen = HashSet::new();
        let ready: Vec<Pick> = waiting
            .iter()
            .flat_map(|(_, _, picks)| picks.iter().copied())
            .filter(|p| !unsettled.contains(&p.table) && !read.contains_key(p) && seen.insert(*p))
            .collect();
        let found = pool::run(
            ready,
            threads,
            stop,
            || Ok(()),
            |_, p| {
                values(dump, &plans[p.table], &p, stop)
                    .with_context(|| dump.tables[p.table].id())
                    .map(|v| (p, Arc::new(v)))
            },
        )?;
        let mut moved = !found.is_empty();
        read.extend(found);

        let mut still = Vec::new();
        for (i, s, picks) in waiting {
            if !picks.iter().all(|p| read.contains_key(p)) {
                still.push((i, s, picks));
                continue;
            }
            let get = |p: &Pick| read[p].clone();
            if !s.follow.is_empty() {
                plans[i].filter = Some(Arc::new(RowFilter::new(&s.follow, get)));
                plans[i].changed = true;
            }
            if picks.len() > s.follow.len() {
                plans[i].also = Some(Arc::new(RowFilter::also(&s.also, get)));
            }
            unsettled.remove(&i);
            moved = true;
        }
        waiting = still;
        if !moved {
            // bind refuses these first.
            bail!("follow and also go in a circle");
        }
    }
    Ok(())
}

/// The values of `pick`'s column in the rows `plan` keeps.
fn values(dump: &Dump, plan: &TablePlan, pick: &Pick, stop: &AtomicBool) -> Result<Keys> {
    let table = &dump.tables[plan.table];
    let mut values = Keys::new();
    for file in plan.files() {
        let Some(src) = &file.src else {
            continue;
        };
        stream::each_row(
            &Source {
                path: &dump.path(src),
                compression: table.compression,
                skip: file.skip,
                filter: plan.filter.as_deref(),
                also: plan.also.as_deref(),
                rules: None,
                stop,
            },
            |row| {
                pick.add(row, &mut values)
                    .map_err(|e| io::Error::other(format!("{e:#}")))
            },
        )?;
    }
    Ok(values)
}

fn whole(
    i: usize,
    table: &Table,
    rules: Option<Arc<TableRules>>,
    rows_before: Option<u64>,
) -> TablePlan {
    let parts = table
        .parts
        .iter()
        .enumerate()
        .map(|(p, part)| PartPlan {
            part: p,
            files: part
                .files
                .iter()
                .map(|f| FilePlan {
                    src: Some(f.clone()),
                    skip: 0,
                    counted: None,
                    dst: f.clone(),
                })
                .collect(),
        })
        .collect();
    TablePlan {
        table: i,
        changed: rules.is_some(),
        rules,
        filter: None,
        also: None,
        rows_before,
        parts,
    }
}

/// The newest `keep` rows. With `every_file` (`also`), the files before them
/// are planned too, every row of them left out until `also` looks at it.
fn cut(
    dump: &Dump,
    i: usize,
    table: &Table,
    keep: u64,
    every_file: bool,
    rules: Option<Arc<TableRules>>,
    rows_before: Option<u64>,
) -> Result<TablePlan> {
    if !table.dialect.is_default() {
        anyhow::bail!("keep needs the default dialect (tab separated, backslash escaped)");
    }
    let mut need = keep;
    let mut kept: Vec<Vec<FilePlan>> = table.parts.iter().map(|_| Vec::new()).collect();
    let mut total = 0u64;
    let mut cut_any = false;
    'parts: for (p, part) in table.parts.iter().enumerate().rev() {
        for name in part.files.iter().rev() {
            if need == 0 && !every_file {
                cut_any = true;
                break 'parts;
            }
            let mut r =
                codec::reader(&dump.path(name), table.compression).with_context(|| name.clone())?;
            let (rows, bytes) = tsv::count_lines(&mut r).with_context(|| name.clone())?;
            total += rows;
            let (skip, counted) = if rows <= need {
                (0, Some((rows, bytes)))
            } else {
                cut_any = true;
                (rows - need, None)
            };
            need -= rows - skip;
            kept[p].push(FilePlan {
                src: Some(name.clone()),
                skip,
                counted,
                dst: String::new(),
            });
            if skip > 0 && !every_file {
                break 'parts;
            }
        }
    }

    let counted_all = !cut_any || every_file;
    let rows_before = rows_before.or(if counted_all { Some(total) } else { None });
    let parts = table
        .parts
        .iter()
        .enumerate()
        .map(|(p, part)| {
            let mut files = std::mem::take(&mut kept[p]);
            files.reverse();
            if files.is_empty() {
                files.push(FilePlan {
                    src: None,
                    skip: 0,
                    counted: Some((0, 0)),
                    dst: String::new(),
                });
            }
            let last = files.len() - 1;
            for (n, f) in files.iter_mut().enumerate() {
                f.dst = table.file_name(&part.prefix, part.chunked, n, n == last);
            }
            PartPlan { part: p, files }
        })
        .collect();
    Ok(TablePlan {
        table: i,
        changed: cut_any || rules.is_some(),
        rules,
        filter: None,
        also: None,
        rows_before,
        parts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::rules;
    use std::path::Path;

    fn fixture() -> Dump {
        Dump::open(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dump")).unwrap()
    }

    fn plans(yaml: &str) -> (Dump, Vec<TablePlan>) {
        let dump = fixture();
        let settings = rules::bind(&Config::parse(yaml).unwrap(), &dump).unwrap();
        let plans = plan(&dump, &settings, 2, &AtomicBool::new(false)).unwrap();
        (dump, plans)
    }

    fn by_name<'a>(dump: &Dump, plans: &'a [TablePlan], name: &str) -> &'a TablePlan {
        plans
            .iter()
            .find(|p| dump.tables[p.table].name == name)
            .unwrap()
    }

    #[test]
    fn keep_takes_the_newest_rows_and_renumbers() {
        let (dump, plans) = plans("tables:\n  orders:\n    keep: 2000\n");
        let orders = by_name(&dump, &plans, "orders");
        assert!(orders.changed);
        assert_eq!(orders.rows_before, Some(30000));
        let files: Vec<&FilePlan> = orders.files().collect();
        // About 1500 rows per chunk.
        assert_eq!(files.len(), 2, "{files:?}");
        assert_eq!(files[0].src.as_deref(), Some("shop@orders@18.tsv.zst"));
        assert_eq!(files[0].dst, "shop@orders@0.tsv.zst");
        assert_eq!(files[1].src.as_deref(), Some("shop@orders@@19.tsv.zst"));
        assert_eq!(files[1].dst, "shop@orders@@1.tsv.zst");
        assert_eq!(files[1].skip, 0);
        let last_rows = files[1].counted.unwrap().0;
        let mut r = codec::reader(
            &dump.path("shop@orders@18.tsv.zst"),
            dump.tables[orders.table].compression,
        )
        .unwrap();
        let (rows_18, _) = tsv::count_lines(&mut r).unwrap();
        assert_eq!(files[0].skip, rows_18 - (2000 - last_rows));
        assert!(files[0].counted.is_none());

        let users = by_name(&dump, &plans, "users");
        assert!(!users.changed);
        assert_eq!(users.files().next().unwrap().dst, "shop@users@@0.tsv.zst");
    }

    #[test]
    fn keep_across_partitions_and_down_to_nothing() {
        let (dump, plans) = plans(
            "tables:\n  events:\n    keep: 3\n  orders:\n    keep: 0\n  users:\n    keep: 4\n",
        );
        let events = by_name(&dump, &plans, "events");
        let parts: Vec<Vec<(Option<&str>, u64, &str)>> = events
            .parts
            .iter()
            .map(|p| {
                p.files
                    .iter()
                    .map(|f| (f.src.as_deref(), f.skip, f.dst.as_str()))
                    .collect()
            })
            .collect();
        assert_eq!(
            parts,
            vec![
                vec![(None, 0, "shop@events@p0@@0.tsv.zst")],
                vec![(
                    Some("shop@events@p1@@0.tsv.zst"),
                    0,
                    "shop@events@p1@@0.tsv.zst"
                )],
                vec![(
                    Some("shop@events@p2@@0.tsv.zst"),
                    0,
                    "shop@events@p2@@0.tsv.zst"
                )],
            ]
        );

        let orders = by_name(&dump, &plans, "orders");
        assert!(orders.changed);
        let files: Vec<&FilePlan> = orders.files().collect();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].src, None);
        assert_eq!(files[0].dst, "shop@orders@@0.tsv.zst");

        // As many rows as there are: nothing to do.
        assert!(!by_name(&dump, &plans, "users").changed);
    }

    #[test]
    fn follow_keeps_the_rows_that_point_at_kept_rows() {
        let (dump, plans) =
            plans("tables:\n  users:\n    keep: 2\n  orders:\n    follow:\n      user_id: users\n");
        let orders = by_name(&dump, &plans, "orders");
        assert!(orders.changed);
        assert_eq!(orders.rows_before, Some(30000));
        let files: Vec<&FilePlan> = orders.files().collect();
        assert_eq!(files.len(), 20, "every chunk is read");
        assert!(files.iter().all(|f| f.skip == 0 && f.src.is_some()));

        // users keeps 3 and 4; orders go to users 1 to 4 in turn.
        assert_eq!(
            per(&dump, orders, 1),
            HashMap::from([("3".to_string(), 7500), ("4".to_string(), 7500)])
        );
        assert!(by_name(&dump, &plans, "users").filter.is_none());
    }

    /// How many kept rows hold each value of a column.
    fn per(dump: &Dump, plan: &TablePlan, column: usize) -> HashMap<String, u64> {
        let table = &dump.tables[plan.table];
        let stop = AtomicBool::new(false);
        let mut out: HashMap<String, u64> = HashMap::new();
        for file in plan.files() {
            let Some(src) = &file.src else {
                continue;
            };
            stream::each_row(
                &Source {
                    path: &dump.path(src),
                    compression: table.compression,
                    skip: file.skip,
                    filter: plan.filter.as_deref(),
                    also: plan.also.as_deref(),
                    rules: None,
                    stop: &stop,
                },
                |row| {
                    let value = String::from_utf8_lossy(row)
                        .split('\t')
                        .nth(column)
                        .unwrap()
                        .to_string();
                    *out.entry(value).or_default() += 1;
                    Ok(())
                },
            )
            .unwrap();
        }
        out
    }

    fn ids(dump: &Dump, plan: &TablePlan) -> Vec<String> {
        let mut ids: Vec<String> = per(dump, plan, 0).into_keys().collect();
        ids.sort_by_key(|id| id.parse::<u64>().unwrap());
        ids
    }

    #[test]
    fn also_keeps_the_rows_kept_rows_point_at() {
        // orders keeps 29999 and 30000, of users 4 and 1.
        let (dump, planned) = plans(
            "tables:\n  orders:\n    keep: 2\n  users:\n    keep: 1\n    also:\n      orders: user_id\n",
        );
        let users = by_name(&dump, &planned, "users");
        assert!(users.changed && users.also.is_some() && users.filter.is_none());
        assert_eq!(users.rows_before, Some(4));
        assert_eq!(ids(&dump, users), ["1", "4"]);

        // Nothing left out: nothing to look at.
        let (dump, planned) = plans(
            "tables:\n  orders:\n    keep: 2\n  users:\n    keep: 4\n    also:\n      orders: user_id\n",
        );
        let users = by_name(&dump, &planned, "users");
        assert!(users.also.is_none());
        assert_eq!(ids(&dump, users), ["1", "2", "3", "4"]);
    }

    #[test]
    fn each_table_waits_for_the_tables_it_reads() {
        // events (5, nothing cut) point users 1 and 2 back in beside 4, and
        // orders follow all three.
        let (dump, planned) = plans(
            "tables:\n  orders:\n    follow:\n      user_id: users\n  users:\n    keep: 1\n    also:\n      events: id\n  events:\n    keep: 5\n",
        );
        let users = by_name(&dump, &planned, "users");
        assert_eq!(ids(&dump, users), ["1", "2", "4"]);
        let orders = by_name(&dump, &planned, "orders");
        assert_eq!(
            per(&dump, orders, 1),
            HashMap::from([
                ("1".to_string(), 7500),
                ("2".to_string(), 7500),
                ("4".to_string(), 7500)
            ])
        );

        // A followed table that is not cut: rows pointing at none of its
        // rows go, here none.
        let (dump, planned) = plans("tables:\n  orders:\n    follow:\n      user_id: users\n");
        let orders = by_name(&dump, &planned, "orders");
        assert!(orders.changed);
        assert_eq!(per(&dump, orders, 1).values().sum::<u64>(), 30000);
    }
}
