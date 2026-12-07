//! A finished mysqlsh dump (util.dumpInstance, dumpSchemas or dumpTables):
//! its metadata, and the data files of every table in row order.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::codec::Compression;

pub const META: &str = "@.json";
pub const DONE: &str = "@.done.json";
pub const CHECKSUMS: &str = "@.checksums.json";

#[derive(Debug)]
pub struct Dump {
    pub dir: PathBuf,
    pub tz_utc: bool,
    pub charset: String,
    pub schemas: Vec<Schema>,
    pub tables: Vec<Table>,
    /// Every file name in the directory.
    pub files: BTreeSet<String>,
    /// Rows per table as mysqlsh counted them, keyed by schema and table.
    pub rows: HashMap<(String, String), u64>,
}

#[derive(Debug)]
pub struct Schema {
    pub name: String,
    pub basename: String,
    pub includes_ddl: bool,
    pub includes_views_ddl: bool,
    /// Names and file basenames.
    pub views: Vec<(String, String)>,
}

#[derive(Debug)]
pub struct Table {
    pub schema: String,
    pub name: String,
    pub basename: String,
    pub columns: Vec<String>,
    /// The primary key's columns, as mysqlsh records them; empty where it
    /// records none.
    pub primary_key: Vec<String>,
    /// Column and the function LOAD DATA decodes it with, as `decodeColumns`.
    pub decode: Vec<(String, String)>,
    pub charset: Option<String>,
    pub dialect: Dialect,
    pub includes_ddl: bool,
    pub has_triggers: bool,
    pub compression: Compression,
    pub extension: String,
    pub parts: Vec<Part>,
}

/// A table's data, or one partition's.
#[derive(Debug)]
pub struct Part {
    pub partition: Option<String>,
    /// File names start with this.
    pub prefix: String,
    pub chunked: bool,
    /// Data files in row order.
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialect {
    pub fields_terminated_by: String,
    pub fields_enclosed_by: String,
    pub fields_optionally_enclosed: bool,
    pub fields_escaped_by: String,
    pub lines_terminated_by: String,
}

impl Dialect {
    /// mysqlsh's own: what rows and rules are read with.
    pub fn is_default(&self) -> bool {
        self.fields_terminated_by == "\t"
            && self.fields_enclosed_by.is_empty()
            && self.fields_escaped_by == "\\"
            && self.lines_terminated_by == "\n"
    }
}

impl Table {
    pub fn id(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }

    pub fn file_name(&self, prefix: &str, chunked: bool, index: usize, last: bool) -> String {
        match (chunked, last) {
            (false, _) => format!("{prefix}.{}", self.extension),
            (true, true) => format!("{prefix}@@{index}.{}", self.extension),
            (true, false) => format!("{prefix}@{index}.{}", self.extension),
        }
    }
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMeta {
    schemas: Vec<String>,
    #[serde(default)]
    basenames: HashMap<String, String>,
    #[serde(default)]
    tz_utc: bool,
    #[serde(default)]
    default_character_set: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSchema {
    #[serde(default)]
    tables: Vec<String>,
    #[serde(default)]
    views: Vec<String>,
    #[serde(default)]
    basenames: HashMap<String, String>,
    #[serde(default = "yes")]
    includes_ddl: bool,
    #[serde(default = "yes")]
    includes_views_ddl: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTable {
    options: RawOptions,
    #[serde(default)]
    triggers: Vec<String>,
    #[serde(default = "yes")]
    includes_data: bool,
    #[serde(default = "yes")]
    includes_ddl: bool,
    extension: String,
    #[serde(default = "yes")]
    chunking: bool,
    #[serde(default)]
    compression: String,
    #[serde(default)]
    partitions: Vec<String>,
    #[serde(default)]
    basenames: HashMap<String, String>,
    #[serde(default)]
    primary_index: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOptions {
    columns: Vec<String>,
    #[serde(default)]
    decode_columns: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    default_character_set: Option<String>,
    fields_terminated_by: String,
    fields_enclosed_by: String,
    #[serde(default)]
    fields_optionally_enclosed: bool,
    fields_escaped_by: String,
    lines_terminated_by: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDone {
    #[serde(default)]
    table_rows: HashMap<String, HashMap<String, u64>>,
}

fn read_json<T: for<'de> Deserialize<'de>>(dir: &Path, name: &str) -> Result<T> {
    let path = dir.join(name);
    let text = fs::read(&path).with_context(|| format!("{}", path.display()))?;
    serde_json::from_slice(&text).with_context(|| format!("{}", path.display()))
}

impl Dump {
    pub fn open(dir: &Path) -> Result<Self> {
        let mut files = BTreeSet::new();
        for entry in fs::read_dir(dir).with_context(|| format!("{}", dir.display()))? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            match entry.file_name().into_string() {
                Ok(name) => files.insert(name),
                Err(name) => bail!("file name is not UTF-8: {}", name.to_string_lossy()),
            };
        }
        if !files.contains(META) {
            bail!("not a mysqlsh dump, no {META}: {}", dir.display());
        }
        if !files.contains(DONE) {
            bail!("dump is not finished, no {DONE}: {}", dir.display());
        }

        let meta: RawMeta = read_json(dir, META)?;
        let done: RawDone = read_json(dir, DONE)?;
        let mut rows = HashMap::new();
        for (schema, tables) in done.table_rows {
            for (table, n) in tables {
                rows.insert((schema.clone(), table), n);
            }
        }

        let mut dump = Dump {
            dir: dir.to_path_buf(),
            tz_utc: meta.tz_utc,
            charset: meta
                .default_character_set
                .unwrap_or_else(|| "utf8mb4".to_string()),
            schemas: Vec::new(),
            tables: Vec::new(),
            files,
            rows,
        };

        for name in meta.schemas {
            let basename = meta
                .basenames
                .get(&name)
                .cloned()
                .unwrap_or_else(|| name.clone());
            let raw: RawSchema = read_json(dir, &format!("{basename}.json"))?;
            let base_of = |object: &str| -> String {
                raw.basenames
                    .get(object)
                    .cloned()
                    .unwrap_or_else(|| format!("{basename}@{object}"))
            };
            for table in &raw.tables {
                let t = dump.read_table(&name, table, &base_of(table))?;
                dump.tables.push(t);
            }
            let views = raw.views.iter().map(|v| (v.clone(), base_of(v))).collect();
            dump.schemas.push(Schema {
                name,
                basename,
                includes_ddl: raw.includes_ddl,
                includes_views_ddl: raw.includes_views_ddl,
                views,
            });
        }
        Ok(dump)
    }

    fn read_table(&self, schema: &str, name: &str, basename: &str) -> Result<Table> {
        let raw: RawTable = read_json(&self.dir, &format!("{basename}.json"))?;
        let o = raw.options;
        let decode = o
            .decode_columns
            .into_iter()
            .map(|(column, f)| (column, f.as_str().unwrap_or_default().to_string()))
            .collect();
        let mut table = Table {
            schema: schema.to_string(),
            name: name.to_string(),
            basename: basename.to_string(),
            columns: o.columns,
            primary_key: raw.primary_index,
            decode,
            charset: o.default_character_set,
            dialect: Dialect {
                fields_terminated_by: o.fields_terminated_by,
                fields_enclosed_by: o.fields_enclosed_by,
                fields_optionally_enclosed: o.fields_optionally_enclosed,
                fields_escaped_by: o.fields_escaped_by,
                lines_terminated_by: o.lines_terminated_by,
            },
            includes_ddl: raw.includes_ddl,
            has_triggers: !raw.triggers.is_empty(),
            compression: Compression::parse(&raw.compression)
                .with_context(|| format!("{basename}.json"))?,
            extension: raw.extension,
            parts: Vec::new(),
        };
        if !raw.includes_data {
            return Ok(table);
        }
        let parts: Vec<(Option<String>, String)> = if raw.partitions.is_empty() {
            vec![(None, basename.to_string())]
        } else {
            raw.partitions
                .iter()
                .map(|p| {
                    let prefix = raw
                        .basenames
                        .get(p)
                        .cloned()
                        .unwrap_or_else(|| format!("{basename}@{p}"));
                    (Some(p.clone()), prefix)
                })
                .collect()
        };
        for (partition, prefix) in parts {
            let files = if raw.chunking {
                self.chunk_files(&table, &prefix)?
            } else {
                let name = table.file_name(&prefix, false, 0, true);
                if !self.files.contains(&name) {
                    bail!("data file missing: {name}");
                }
                vec![name]
            };
            table.parts.push(Part {
                partition,
                prefix,
                chunked: raw.chunking,
                files,
            });
        }
        Ok(table)
    }

    /// `<prefix>@0.<ext>` up to the last one, `<prefix>@@<n>.<ext>`.
    fn chunk_files(&self, table: &Table, prefix: &str) -> Result<Vec<String>> {
        let start = format!("{prefix}@");
        let suffix = format!(".{}", table.extension);
        let mut found: Vec<(u64, bool, String)> = Vec::new();
        for name in self.files.range(start.clone()..) {
            let Some(rest) = name.strip_prefix(&start) else {
                break;
            };
            let Some(number) = rest.strip_suffix(&suffix) else {
                continue;
            };
            let (last, digits) = match number.strip_prefix('@') {
                Some(d) => (true, d),
                None => (false, number),
            };
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            found.push((digits.parse()?, last, name.clone()));
        }
        found.sort();
        if found.is_empty() {
            bail!("no data files for {}: {prefix}@@0{suffix}", table.id());
        }
        for (i, (n, last, name)) in found.iter().enumerate() {
            if *n != i as u64 {
                bail!(
                    "data file missing: {}",
                    table.file_name(prefix, true, i, false)
                );
            }
            if *last != (i + 1 == found.len()) {
                bail!("data files of {} out of order at {name}", table.id());
            }
        }
        Ok(found.into_iter().map(|(_, _, name)| name).collect())
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub fn rows_of(&self, table: &Table) -> Option<u64> {
        self.rows
            .get(&(table.schema.clone(), table.name.clone()))
            .copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Dump {
        Dump::open(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dump")).unwrap()
    }

    #[test]
    fn reads_the_fixture() {
        let dump = fixture();
        assert!(dump.tz_utc);
        assert_eq!(dump.charset, "utf8mb4");
        assert_eq!(dump.schemas.len(), 1);
        assert_eq!(
            dump.schemas[0].views,
            vec![("user_emails".to_string(), "shop@user_emails".to_string())]
        );

        let names: Vec<String> = dump.tables.iter().map(Table::id).collect();
        assert_eq!(
            names,
            [
                "shop.nothing",
                "shop.odd name",
                "shop.events",
                "shop.orders",
                "shop.users"
            ]
        );

        let orders = dump.tables.iter().find(|t| t.name == "orders").unwrap();
        assert!(orders.has_triggers);
        assert_eq!(orders.parts.len(), 1);
        assert_eq!(orders.parts[0].files.len(), 20);
        assert_eq!(orders.parts[0].files[2], "shop@orders@2.tsv.zst");
        assert_eq!(orders.parts[0].files[19], "shop@orders@@19.tsv.zst");
        assert_eq!(dump.rows_of(orders), Some(30000));

        let events = dump.tables.iter().find(|t| t.name == "events").unwrap();
        let prefixes: Vec<&str> = events.parts.iter().map(|p| p.prefix.as_str()).collect();
        assert_eq!(
            prefixes,
            ["shop@events@p0", "shop@events@p1", "shop@events@p2"]
        );
        assert_eq!(events.parts[1].partition.as_deref(), Some("p1"));

        let odd = dump.tables.iter().find(|t| t.name == "odd name").unwrap();
        assert_eq!(odd.parts[0].files, ["shop@odd%20name@@0.tsv.zst"]);

        let users = dump.tables.iter().find(|t| t.name == "users").unwrap();
        assert!(users.dialect.is_default());
        assert_eq!(users.compression, Compression::Zstd);
        assert!(
            users
                .decode
                .contains(&("avatar".to_string(), "FROM_BASE64".to_string()))
        );
    }

    #[test]
    fn refuses_unfinished_and_broken_dumps() {
        let src = fixture();
        let dir = tempfile::tempdir().unwrap();
        for name in &src.files {
            fs::copy(src.path(name), dir.path().join(name)).unwrap();
        }
        fs::remove_file(dir.path().join("shop@orders@5.tsv.zst")).unwrap();
        let err = Dump::open(dir.path()).unwrap_err().to_string();
        assert_eq!(err, "data file missing: shop@orders@5.tsv.zst");

        fs::remove_file(dir.path().join(DONE)).unwrap();
        let err = Dump::open(dir.path()).unwrap_err().to_string();
        assert!(err.starts_with("dump is not finished"), "{err}");

        let err = Dump::open(Path::new(env!("CARGO_MANIFEST_DIR")))
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("not a mysqlsh dump"), "{err}");
    }
}
