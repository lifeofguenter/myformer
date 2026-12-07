//! Which rows of which data files go where.
//!
//! mysqlsh dumps a table's rows in primary key order, chunk after chunk, so
//! the newest rows are at the end of the last chunk. `keep` counts rows from
//! the last chunk backwards until it has enough: only the chunks it keeps
//! are ever read.
//!
//! `follow` reads the keys of the rows a followed table keeps into memory,
//! once per followed table, and every row of the following table is checked
//! against them on its way out.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result};

use crate::codec;
use crate::dump::{Dump, Table};
use crate::pool;
use crate::rules::{Follow, Keys, RowFilter, TableRules, TableSettings};
use crate::tsv;

#[derive(Debug)]
pub struct TablePlan {
    /// Index into `dump.tables`.
    pub table: usize,
    pub rules: Option<Arc<TableRules>>,
    /// Leaves out the rows that point at rows a followed table does not keep.
    pub filter: Option<Arc<RowFilter>>,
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
    /// Rows at the start of `src` to leave out.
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
/// parallel, then the keys of the tables others follow are read.
pub fn plan(
    dump: &Dump,
    settings: &HashMap<usize, TableSettings>,
    threads: usize,
    stop: &AtomicBool,
) -> Result<Vec<TablePlan>> {
    let mut plans: Vec<Option<TablePlan>> = (0..dump.tables.len()).map(|_| None).collect();
    let mut cuts = Vec::new();
    let mut following: Vec<(usize, &[Follow])> = Vec::new();
    for (i, table) in dump.tables.iter().enumerate() {
        let s = settings.get(&i);
        if let Some(s) = s.filter(|s| !s.follow.is_empty()) {
            following.push((i, &s.follow));
        }
        let rules = s.and_then(|s| s.rules.clone());
        let keep = s.and_then(|s| s.keep);
        let rows_before = dump.rows_of(table);
        match keep {
            // Nothing to leave out, mysqlsh counted.
            Some(n) if rows_before.is_some_and(|rows| rows <= n) => {
                plans[i] = Some(whole(i, table, rules, rows_before));
            }
            Some(n) => cuts.push((i, n, rules)),
            None => plans[i] = Some(whole(i, table, rules, rows_before)),
        }
    }

    let counted = pool::run(
        cuts,
        threads,
        stop,
        || Ok(()),
        |_, (i, n, rules)| {
            let table = &dump.tables[i];
            cut(dump, i, table, n, rules, dump.rows_of(table))
                .with_context(|| table.id())
                .map(|p| (i, p))
        },
    )?;
    for (i, p) in counted {
        plans[i] = Some(p);
    }
    let mut plans: Vec<TablePlan> = plans.into_iter().map(|p| p.expect("planned")).collect();

    // Each followed table once, whoever follows it.
    let mut seen = HashSet::new();
    let followed: Vec<&Follow> = following
        .iter()
        .flat_map(|(_, f)| f.iter())
        .filter(|f| seen.insert((f.table, f.key)))
        .collect();
    let read = pool::run(
        followed,
        threads,
        stop,
        || Ok(()),
        |_, f| {
            let table = &dump.tables[f.table];
            kept_keys(dump, &plans[f.table], f)
                .with_context(|| table.id())
                .map(|keys| ((f.table, f.key), Arc::new(keys)))
        },
    )?;
    let keys: HashMap<(usize, usize), Arc<Keys>> = read.into_iter().collect();
    for (i, follow) in following {
        let filter = RowFilter::new(follow, |f| keys[&(f.table, f.key)].clone());
        plans[i].filter = Some(Arc::new(filter));
        plans[i].changed = true;
    }
    Ok(plans)
}

/// The keys of the rows `plan` keeps of the table `follow` points at.
fn kept_keys(dump: &Dump, plan: &TablePlan, follow: &Follow) -> Result<Keys> {
    let table = &dump.tables[plan.table];
    let mut keys = Keys::new();
    for file in plan.files() {
        let Some(src) = &file.src else {
            continue;
        };
        let mut r =
            codec::reader(&dump.path(src), table.compression).with_context(|| src.clone())?;
        tsv::skip_lines(&mut r, file.skip).with_context(|| src.clone())?;
        let mut failure = None;
        let result = tsv::for_each_line(&mut r, |row| {
            follow.add_key(row, &mut keys).map_err(|e| {
                failure = Some(e);
                std::io::Error::other("key")
            })
        });
        if let Err(e) = result {
            return Err(failure.unwrap_or_else(|| e.into()).context(src.clone()));
        }
    }
    Ok(keys)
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
        rows_before,
        parts,
    }
}

fn cut(
    dump: &Dump,
    i: usize,
    table: &Table,
    keep: u64,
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
            if need == 0 {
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
            if skip > 0 {
                break 'parts;
            }
        }
    }

    let rows_before = rows_before.or(if cut_any { None } else { Some(total) });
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

        let table = &dump.tables[orders.table];
        let (key, stop) = (
            crate::rules::Key::from_secret(b"test"),
            AtomicBool::new(false),
        );
        let mut per_user: HashMap<String, u64> = HashMap::new();
        for file in files {
            let path = dump.path(file.src.as_deref().unwrap());
            crate::stream::each_row(
                &crate::stream::Source {
                    path: &path,
                    compression: table.compression,
                    skip: file.skip,
                    filter: orders.filter.as_deref(),
                    rules: None,
                    key: &key,
                    stop: &stop,
                },
                |row| {
                    let user = String::from_utf8_lossy(row)
                        .split('\t')
                        .nth(1)
                        .unwrap()
                        .to_string();
                    *per_user.entry(user).or_default() += 1;
                    Ok(())
                },
            )
            .unwrap();
        }
        // users keeps 3 and 4; orders go to users 1 to 4 in turn.
        assert_eq!(
            per_user,
            HashMap::from([("3".to_string(), 7500), ("4".to_string(), 7500)])
        );
        assert!(by_name(&dump, &plans, "users").filter.is_none());
    }
}
