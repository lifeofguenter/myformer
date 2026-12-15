//! The ruleset bound to a dump's tables, and applied to a row at a time.
//!
//! Every replacement is drawn from a keyed hash of the original value, so a
//! value gets the same replacement in every column and table it appears in,
//! with nothing kept in memory. Without the key the replacements say nothing
//! about the originals.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use anyhow::{Result, bail};
use data_encoding::{BASE64, HEXUPPER_PERMISSIVE};
use memchr::memchr_iter;
use memchr::memmem;

use crate::config::{Action, Condition, Config, TableConfig};
use crate::dump::{Dump, Table};
use crate::tsv;

/// The key replacements are drawn with.
#[derive(Clone)]
pub struct Key([u8; 32]);

impl Key {
    /// The same secret gives the same replacements on every run.
    pub fn from_secret(secret: &[u8]) -> Self {
        Key(blake3::derive_key("myformer replacement values v1", secret))
    }

    /// A key of this run only.
    pub fn random() -> Result<Self> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| anyhow::anyhow!("random key: {e}"))?;
        Ok(Key(key))
    }

    fn draw(&self, domain: &[u8], value: &[u8]) -> [u8; 32] {
        let mut h = blake3::Hasher::new_keyed(&self.0);
        h.update(domain);
        h.update(&(value.len() as u64).to_le_bytes());
        h.update(value);
        *h.finalize().as_bytes()
    }

    fn draw_u64(&self, domain: &[u8], value: &[u8]) -> u64 {
        let bytes = self.draw(domain, value);
        u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"))
    }
}

/// What the ruleset asks of one table.
#[derive(Debug, Default)]
pub struct TableSettings {
    pub keep: Option<u64>,
    pub follow: Vec<Follow>,
    pub also: Vec<Also>,
    pub rules: Option<Arc<TableRules>>,
}

/// A column of a table, read from the rows the table keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Pick {
    /// As an index into `dump.tables`.
    pub table: usize,
    /// As an index into the table's columns.
    pub column: usize,
    encoding: Encoding,
}

/// Values of a column, decoded.
pub type Keys = HashSet<Vec<u8>>;

impl Pick {
    /// Adds the column's value in `row`, a row the table keeps, to `values`.
    /// NULL is no value.
    pub fn add(&self, row: &[u8], values: &mut Keys) -> Result<()> {
        let Some(field) = nth_field(row, self.column) else {
            bail!("row has fewer than {} fields", self.column + 1);
        };
        if field != tsv::NULL {
            let value = decoded(self.encoding, field)?;
            if !values.contains(value.as_ref()) {
                values.insert(value.into_owned());
            }
        }
        Ok(())
    }
}

/// A column that points at the one-column primary key of another table, the
/// followed one: a row stays only where the column is NULL or holds the key
/// of a row the followed table keeps.
#[derive(Debug, Clone)]
pub struct Follow {
    column: usize,
    encoding: Encoding,
    /// The followed table's primary key.
    pub key: Pick,
}

/// A column of another table that points at this table's one-column primary
/// key: of the rows `keep` leaves out, those a row the other table keeps
/// points at stay.
#[derive(Debug, Clone)]
pub struct Also {
    /// The other table's column.
    pub from: Pick,
    key: usize,
    key_encoding: Encoding,
}

/// Which rows of a table stay, by what they point at (`follow`: every check
/// holds) or what points at them (`also`: any one does).
#[derive(Debug)]
pub struct RowFilter {
    checks: Vec<(usize, Encoding, Arc<Keys>)>,
    any: bool,
}

impl RowFilter {
    /// `keys` gives the kept keys of each followed table.
    pub fn new(follow: &[Follow], keys: impl Fn(&Pick) -> Arc<Keys>) -> Self {
        RowFilter {
            checks: follow
                .iter()
                .map(|f| (f.column, f.encoding, keys(&f.key)))
                .collect(),
            any: false,
        }
    }

    /// `values` gives the values of each column that points here.
    pub fn also(also: &[Also], values: impl Fn(&Pick) -> Arc<Keys>) -> Self {
        RowFilter {
            checks: also
                .iter()
                .map(|a| (a.key, a.key_encoding, values(&a.from)))
                .collect(),
            any: true,
        }
    }

    /// Whether `row`, without its newline, stays.
    pub fn keeps(&self, row: &[u8]) -> Result<bool> {
        for (column, encoding, keys) in &self.checks {
            let Some(field) = nth_field(row, *column) else {
                bail!("row has fewer than {} fields", column + 1);
            };
            let held = field != tsv::NULL && keys.contains(decoded(*encoding, field)?.as_ref());
            if self.any && held {
                return Ok(true);
            }
            // NULL points nowhere: follow keeps it.
            if !self.any && !held && field != tsv::NULL {
                return Ok(false);
            }
        }
        Ok(!self.any)
    }
}

/// The field at `index` of a row, as written.
fn nth_field(row: &[u8], index: usize) -> Option<&[u8]> {
    let mut tabs = memchr_iter(b'\t', row);
    let mut start = 0;
    for _ in 0..index {
        start = tabs.next()? + 1;
    }
    Some(&row[start..tabs.next().unwrap_or(row.len())])
}

/// Binds the ruleset to the dump's tables, keyed by their index in
/// `dump.tables`. Anything the ruleset names that the dump does not have is
/// an error: a renamed column would otherwise go through as it is.
pub fn bind(config: &Config, dump: &Dump) -> Result<HashMap<usize, TableSettings>> {
    let mut out: HashMap<usize, TableSettings> = HashMap::new();
    let mut claimed: HashMap<usize, &str> = HashMap::new();
    let mut bound: Vec<(usize, &TableConfig)> = Vec::new();
    let mut problems = Vec::new();
    for tc in &config.tables {
        let matches: Vec<usize> = dump
            .tables
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.name == tc.table && tc.schema.as_ref().is_none_or(|s| *s == t.schema)
            })
            .map(|(i, _)| i)
            .collect();
        if matches.is_empty() {
            problems.push(format!("{}: no such table in the dump", tc.key));
            continue;
        }
        for i in matches {
            let table = &dump.tables[i];
            if let Some(other) = claimed.insert(i, &tc.key) {
                problems.push(format!("{}: also matched by {other}", table.id()));
                continue;
            }
            match compile(tc, table) {
                Ok(rules) => {
                    out.insert(
                        i,
                        TableSettings {
                            keep: tc.keep,
                            follow: Vec::new(),
                            also: Vec::new(),
                            rules: rules.map(Arc::new),
                        },
                    );
                    bound.push((i, tc));
                }
                Err(e) => problems.push(format!("{}: {e}", table.id())),
            }
        }
    }
    // Once every table is bound.
    for (i, tc) in bound {
        let resolved = follows(tc, i, dump).and_then(|f| Ok((f, alsos(tc, i, dump)?)));
        match resolved {
            Ok((follow, also)) => {
                let s = out.get_mut(&i).expect("bound");
                (s.follow, s.also) = (follow, also);
            }
            Err(e) => problems.push(format!("{}: {e}", dump.tables[i].id())),
        }
    }
    if problems.is_empty()
        && let Some(circle) = circle(&out)
    {
        let ids: Vec<String> = circle.iter().map(|&i| dump.tables[i].id()).collect();
        problems.push(format!(
            "{}: follow and also go in a circle: {}",
            ids[0],
            ids.join(" -> ")
        ));
    }
    if !problems.is_empty() {
        bail!("{}", problems.join("\n"));
    }
    Ok(out)
}

/// The tables a table's kept rows depend on: those it follows, and those
/// whose rows its `also` reads.
fn waits_for(s: &TableSettings) -> impl Iterator<Item = usize> + '_ {
    s.follow
        .iter()
        .map(|f| f.key.table)
        .chain(s.also.iter().map(|a| a.from.table))
}

/// Tables whose kept rows depend on each other's, as the path round, first
/// table last again. A table's rows are settled before any table reads them,
/// which such tables cannot be.
fn circle(settings: &HashMap<usize, TableSettings>) -> Option<Vec<usize>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Open,
        Done,
    }
    fn visit(
        i: usize,
        settings: &HashMap<usize, TableSettings>,
        marks: &mut HashMap<usize, Mark>,
        path: &mut Vec<usize>,
    ) -> Option<Vec<usize>> {
        match marks.get(&i) {
            Some(Mark::Done) => return None,
            Some(Mark::Open) => {
                let start = path.iter().position(|&t| t == i).expect("on the path");
                let mut circle = path[start..].to_vec();
                circle.push(i);
                return Some(circle);
            }
            None => {}
        }
        marks.insert(i, Mark::Open);
        path.push(i);
        if let Some(s) = settings.get(&i) {
            let mut next: Vec<usize> = waits_for(s).collect();
            next.sort_unstable();
            for t in next {
                if let Some(found) = visit(t, settings, marks, path) {
                    return Some(found);
                }
            }
        }
        path.pop();
        marks.insert(i, Mark::Done);
        None
    }
    let mut marks = HashMap::new();
    let mut tables: Vec<usize> = settings.keys().copied().collect();
    tables.sort_unstable();
    tables
        .into_iter()
        .find_map(|i| visit(i, settings, &mut marks, &mut Vec::new()))
}

/// A table named in the ruleset, in `from`'s schema unless it names one.
fn find(dump: &Dump, from: &Table, name: &str) -> std::result::Result<usize, String> {
    let (schema, name) = name.split_once('.').unwrap_or((from.schema.as_str(), name));
    dump.tables
        .iter()
        .position(|x| x.schema == schema && x.name == name)
        .ok_or_else(|| format!("{schema}.{name}"))
}

/// The one-column primary key of a table whose rows are read, as an index
/// into its columns.
fn single_key(table: &Table) -> std::result::Result<(usize, &str), &'static str> {
    let [key] = table.primary_key.as_slice() else {
        return Err("whose primary key is not one column");
    };
    match table.columns.iter().position(|c| c == key) {
        Some(index) => Ok((index, key.as_str())),
        None => Err("which has no column of its primary key"),
    }
}

/// Resolves `tc.follow` for table `i`.
fn follows(tc: &TableConfig, i: usize, dump: &Dump) -> Result<Vec<Follow>> {
    let table = &dump.tables[i];
    if tc.follow.is_empty() {
        return Ok(Vec::new());
    }
    if !table.dialect.is_default() {
        bail!("follow needs the default dialect (tab separated, backslash escaped)");
    }
    let mut out = Vec::new();
    for (column, target) in &tc.follow {
        let Some(index) = table.columns.iter().position(|c| c == column) else {
            bail!("no column {column}");
        };
        let t = match find(dump, table, target) {
            Ok(t) => t,
            Err(name) => bail!("{column}: follows {name}, which the dump does not have"),
        };
        let followed = &dump.tables[t];
        if t == i {
            bail!("{column}: follows its own table");
        }
        if !followed.dialect.is_default() {
            bail!(
                "{column}: follows {}, whose rows are not in the default dialect",
                followed.id()
            );
        }
        let (key, key_name) = match single_key(followed) {
            Ok(k) => k,
            Err(why) => bail!("{column}: follows {}, {why}", followed.id()),
        };
        out.push(Follow {
            column: index,
            encoding: encoding_of(table, column)?,
            key: Pick {
                table: t,
                column: key,
                encoding: encoding_of(followed, key_name)?,
            },
        });
    }
    Ok(out)
}

/// Resolves `tc.also` for table `i`.
fn alsos(tc: &TableConfig, i: usize, dump: &Dump) -> Result<Vec<Also>> {
    let table = &dump.tables[i];
    if tc.also.is_empty() {
        return Ok(Vec::new());
    }
    if !table.dialect.is_default() {
        bail!("also needs the default dialect (tab separated, backslash escaped)");
    }
    let (key, key_name) = match single_key(table) {
        Ok(k) => k,
        Err(_) => bail!("also needs a primary key of one column"),
    };
    let key_encoding = encoding_of(table, key_name)?;
    let mut out = Vec::new();
    for (source, column) in &tc.also {
        let t = match find(dump, table, source) {
            Ok(t) => t,
            Err(name) => bail!("also {name}: the dump does not have it"),
        };
        let from = &dump.tables[t];
        if t == i {
            bail!("also {}: its own table", from.id());
        }
        if !from.dialect.is_default() {
            bail!(
                "also {}: its rows are not in the default dialect",
                from.id()
            );
        }
        let Some(index) = from.columns.iter().position(|c| c == column) else {
            bail!("also {}: no column {column}", from.id());
        };
        out.push(Also {
            from: Pick {
                table: t,
                column: index,
                encoding: encoding_of(from, column)?,
            },
            key,
            key_encoding,
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Encoding {
    Text,
    Base64,
    Hex,
}

/// How a column's values are written: a column LOAD DATA decodes some other
/// way can only be left alone.
fn encoding_of(table: &Table, column: &str) -> Result<Encoding> {
    let decoded_with = table
        .decode
        .iter()
        .find(|(c, _)| c == column)
        .map(|(_, f)| f.as_str())
        .unwrap_or_default();
    match decoded_with {
        "" => Ok(Encoding::Text),
        "FROM_BASE64" => Ok(Encoding::Base64),
        "UNHEX" => Ok(Encoding::Hex),
        other => bail!("column {column} is decoded with {other}, which rules cannot write"),
    }
}

#[derive(Debug)]
pub struct TableRules {
    /// In the order they apply: Ref last, so it copies what the other
    /// column ends up with.
    columns: Vec<ColumnRules>,
    encodings: Vec<Encoding>,
    /// Fields a row is split into: one past the last column a rule reads or
    /// writes.
    width: usize,
}

#[derive(Debug)]
struct ColumnRules {
    index: usize,
    name: String,
    alternatives: Vec<Alternative>,
}

#[derive(Debug)]
struct Alternative {
    contains: Option<Vec<u8>>,
    action: Compiled,
}

#[derive(Debug)]
enum Compiled {
    Email(Vec<Vec<u8>>),
    Tel(Vec<u8>),
    Set(Option<Vec<u8>>),
    Ref(usize),
    RandomInt(u32),
}

fn compile(tc: &TableConfig, table: &Table) -> Result<Option<TableRules>> {
    if tc.columns.is_empty() {
        return Ok(None);
    }
    if !table.dialect.is_default() {
        bail!("rules need the default dialect (tab separated, backslash escaped)");
    }
    if table.parts.is_empty() {
        return Ok(None);
    }
    let index_of = |name: &str| table.columns.iter().position(|c| c == name);
    let mut encodings = vec![Encoding::Text; table.columns.len()];

    let mut columns = Vec::new();
    let mut refs = Vec::new();
    let mut width = 0;
    for cc in &tc.columns {
        let Some(index) = index_of(&cc.name) else {
            bail!("no column {}", cc.name);
        };
        encodings[index] = encoding_of(table, &cc.name)?;
        width = width.max(index + 1);
        let mut alternatives = Vec::new();
        let mut is_ref = false;
        for rule in &cc.rules {
            let action = match &rule.action {
                Action::Email(pattern) => {
                    Compiled::Email(pattern.split("%s").map(|p| p.as_bytes().to_vec()).collect())
                }
                Action::Tel(prefix) => {
                    Compiled::Tel(prefix.clone().unwrap_or_default().into_bytes())
                }
                Action::Set(value) => Compiled::Set(value.clone().map(String::into_bytes)),
                Action::RandomInt(digits) => Compiled::RandomInt(*digits),
                Action::Ref(source) => {
                    let Some(src) = index_of(source) else {
                        bail!("{}: Ref to no column {source}", cc.name);
                    };
                    if src == index {
                        bail!("{}: Ref to itself", cc.name);
                    }
                    encodings[src] = encoding_of(table, source)?;
                    width = width.max(src + 1);
                    is_ref = true;
                    Compiled::Ref(src)
                }
            };
            let contains = rule.condition.as_ref().map(|c| match c {
                Condition::Contains(s) => s.as_bytes().to_ascii_lowercase(),
            });
            alternatives.push(Alternative { contains, action });
        }
        let rules = ColumnRules {
            index,
            name: cc.name.clone(),
            alternatives,
        };
        if is_ref {
            refs.push(rules);
        } else {
            columns.push(rules);
        }
    }
    columns.extend(refs);
    Ok(Some(TableRules {
        columns,
        encodings,
        width,
    }))
}

fn decode(encoding: Encoding, field: &[u8]) -> Result<Vec<u8>> {
    Ok(decoded(encoding, field)?.into_owned())
}

/// A field's value, borrowed where it is written as it is.
fn decoded(encoding: Encoding, field: &[u8]) -> Result<Cow<'_, [u8]>> {
    let text = tsv::unescape(field);
    Ok(match encoding {
        Encoding::Text => text,
        Encoding::Base64 => Cow::Owned(BASE64.decode(&text)?),
        Encoding::Hex => Cow::Owned(HEXUPPER_PERMISSIVE.decode(&text)?),
    })
}

fn encode_into(encoding: Encoding, value: &[u8], out: &mut Vec<u8>) {
    match encoding {
        Encoding::Text => tsv::escape_into(value, out),
        Encoding::Base64 => out.extend_from_slice(BASE64.encode(value).as_bytes()),
        Encoding::Hex => out.extend_from_slice(data_encoding::HEXUPPER.encode(value).as_bytes()),
    }
}

/// Rewrites rows of one table. Holds its buffers between rows.
pub struct RowEditor<'a> {
    rules: &'a TableRules,
    key: &'a Key,
    /// Start and end of each of the first `width` fields.
    fields: Vec<(usize, usize)>,
    /// Replacements, as written: a range of `values`, or none.
    replaced: Vec<Option<(usize, usize)>>,
    values: Vec<u8>,
    raw: Vec<u8>,
    out: Vec<u8>,
}

impl<'a> RowEditor<'a> {
    pub fn new(rules: &'a TableRules, key: &'a Key) -> Self {
        RowEditor {
            rules,
            key,
            fields: Vec::with_capacity(rules.width),
            replaced: vec![None; rules.width],
            values: Vec::new(),
            raw: Vec::new(),
            out: Vec::new(),
        }
    }

    /// The row as it is written, `line` without its newline.
    pub fn apply<'b>(&'b mut self, line: &'b [u8]) -> Result<&'b [u8]> {
        let width = self.rules.width;
        self.fields.clear();
        let mut start = 0;
        for tab in memchr_iter(b'\t', line) {
            self.fields.push((start, tab));
            start = tab + 1;
            if self.fields.len() == width {
                break;
            }
        }
        if self.fields.len() < width {
            self.fields.push((start, line.len()));
        }
        if self.fields.len() < width {
            bail!("row has {} fields, rules need {width}", self.fields.len());
        }

        self.values.clear();
        self.replaced.iter_mut().for_each(|r| *r = None);
        let mut changed = false;
        for column in &self.rules.columns {
            let (s, e) = self.fields[column.index];
            let original = &line[s..e];
            if original.is_empty() || original == tsv::NULL {
                continue;
            }
            let encoding = self.rules.encodings[column.index];
            let value = decode(encoding, original).map_err(|err| {
                anyhow::anyhow!("column {}: cannot read value: {err}", column.name)
            })?;
            let Some(alt) = column.alternatives.iter().find(|a| match &a.contains {
                None => true,
                Some(needle) => memmem::find(&value.to_ascii_lowercase(), needle).is_some(),
            }) else {
                continue;
            };
            let at = self.values.len();
            match &alt.action {
                Compiled::Ref(src) => {
                    let current = match self.replaced[*src] {
                        Some((a, b)) => &self.values[a..b],
                        None => {
                            let (a, b) = self.fields[*src];
                            &line[a..b]
                        }
                    };
                    let src_encoding = self.rules.encodings[*src];
                    if current == tsv::NULL || src_encoding == encoding {
                        self.raw.clear();
                        self.raw.extend_from_slice(current);
                        self.values.extend_from_slice(&self.raw);
                    } else {
                        let decoded = decode(src_encoding, current)?;
                        encode_into(encoding, &decoded, &mut self.values);
                    }
                }
                Compiled::Set(None) => self.values.extend_from_slice(tsv::NULL),
                action => {
                    self.raw.clear();
                    replacement(self.key, action, &value, &mut self.raw);
                    encode_into(encoding, &self.raw, &mut self.values);
                }
            }
            self.replaced[column.index] = Some((at, self.values.len()));
            changed = true;
        }
        if !changed {
            return Ok(line);
        }

        self.out.clear();
        for (i, &(s, e)) in self.fields.iter().enumerate() {
            if i > 0 {
                self.out.push(b'\t');
            }
            match self.replaced[i] {
                Some((a, b)) => self.out.extend_from_slice(&self.values[a..b]),
                None => self.out.extend_from_slice(&line[s..e]),
            }
        }
        let end = self.fields[width - 1].1;
        self.out.extend_from_slice(&line[end..]);
        Ok(&self.out)
    }
}

fn replacement(key: &Key, action: &Compiled, value: &[u8], out: &mut Vec<u8>) {
    match action {
        Compiled::Email(pieces) => {
            let bytes = key.draw(b"email", value);
            let mut hex = String::with_capacity(16);
            for b in &bytes[..8] {
                write!(hex, "{b:02x}").expect("write to String");
            }
            for (i, piece) in pieces.iter().enumerate() {
                if i > 0 {
                    out.extend_from_slice(hex.as_bytes());
                }
                out.extend_from_slice(piece);
            }
        }
        Compiled::Tel(prefix) => {
            let n = 1_000_000_000 + key.draw_u64(b"tel", value) % 9_000_000_000;
            out.extend_from_slice(prefix);
            out.extend_from_slice(format!("999{n}").as_bytes());
        }
        Compiled::RandomInt(digits) => {
            let low = 10u64.pow(digits - 1);
            let span = 9 * low;
            let n = low + key.draw_u64(b"int", value) % span;
            out.extend_from_slice(n.to_string().as_bytes());
        }
        Compiled::Set(Some(v)) => out.extend_from_slice(v),
        Compiled::Set(None) | Compiled::Ref(_) => unreachable!("handled by the caller"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dump::{Dialect, Part};

    fn table(columns: &[&str], decode: &[(&str, &str)]) -> Table {
        Table {
            schema: "shop".into(),
            name: "users".into(),
            basename: "shop@users".into(),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            primary_key: vec!["id".into()],
            decode: decode
                .iter()
                .map(|(c, f)| (c.to_string(), f.to_string()))
                .collect(),
            charset: None,
            dialect: Dialect {
                fields_terminated_by: "\t".into(),
                fields_enclosed_by: String::new(),
                fields_optionally_enclosed: false,
                fields_escaped_by: "\\".into(),
                lines_terminated_by: "\n".into(),
            },
            includes_ddl: true,
            has_triggers: false,
            compression: crate::codec::Compression::Zstd,
            extension: "tsv.zst".into(),
            parts: vec![Part {
                partition: None,
                prefix: "shop@users".into(),
                chunked: true,
                files: vec!["shop@users@@0.tsv.zst".into()],
            }],
        }
    }

    fn named(mut t: Table, name: &str) -> Table {
        t.name = name.into();
        t
    }

    fn dump_of(tables: Vec<Table>) -> Dump {
        Dump {
            dir: std::path::PathBuf::new(),
            tz_utc: true,
            charset: "utf8mb4".into(),
            schemas: Vec::new(),
            tables,
            files: Default::default(),
            rows: HashMap::new(),
        }
    }

    fn rules_for(yaml_columns: &str, t: &Table) -> Result<TableRules> {
        let config = Config::parse(&format!("tables:\n  users:\n    columns:\n{yaml_columns}"))?;
        Ok(compile(&config.tables[0], t)?.expect("rules"))
    }

    fn apply(rules: &TableRules, key: &Key, line: &str) -> String {
        let mut editor = RowEditor::new(rules, key);
        String::from_utf8(editor.apply(line.as_bytes()).unwrap().to_vec()).unwrap()
    }

    fn key() -> Key {
        Key::from_secret(b"test")
    }

    #[test]
    fn every_action_and_null_and_empty_stay() {
        let t = table(
            &["id", "email", "phone", "name", "pin", "note", "login"],
            &[],
        );
        let rules = rules_for(
            "      login:\n        Ref: email\n      email:\n        Email: qa+%s@example.com\n      phone:\n        Tel: '+27'\n      name:\n        Set: \"Jane\\tDoe\"\n      pin:\n        RandomInt: 4\n      note:\n        Set: ~\n",
            &t,
        )
        .unwrap();
        let k = key();
        let out = apply(
            &rules,
            &k,
            "1\talice@example.com\t555\tAlice\t1\tsome note\talice\textra\tfields",
        );
        let f: Vec<&str> = out.split('\t').collect();
        assert_eq!(f.len(), 9, "{out}");
        assert_eq!(f[0], "1");
        assert!(
            f[1].starts_with("qa+") && f[1].ends_with("@example.com"),
            "{}",
            f[1]
        );
        assert_eq!(f[1].len(), "qa+@example.com".len() + 16);
        assert!(
            f[2].starts_with("+27999") && f[2].len() == 3 + 3 + 10,
            "{}",
            f[2]
        );
        assert_eq!(f[3], "Jane\\tDoe");
        assert_eq!(f[4].len(), 4);
        assert!(f[4].parse::<u32>().unwrap() >= 1000);
        assert_eq!(f[5], "\\N");
        // Ref copies the replaced email, though listed first.
        assert_eq!(f[6], f[1]);
        assert_eq!(&f[7..], ["extra", "fields"]);

        // NULL and empty values are left as they are, by every rule.
        let out = apply(&rules, &k, "2\t\\N\t\t\\N\t\\N\t\t\\N");
        assert_eq!(out, "2\t\\N\t\t\\N\t\\N\t\t\\N");
    }

    #[test]
    fn same_value_same_replacement_and_the_key_matters() {
        let t = table(&["a", "b"], &[]);
        let rules = rules_for(
            "      a:\n        Email: '%s'\n      b:\n        Email: 'x-%s'\n",
            &t,
        )
        .unwrap();
        let k = key();
        let out = apply(&rules, &k, "v\tv");
        let (a, b) = out.split_once('\t').unwrap();
        assert_eq!(format!("x-{a}"), b);
        assert_eq!(a.len(), 16);
        assert_ne!(apply(&rules, &k, "w\tw"), out);
        assert_ne!(apply(&rules, &Key::from_secret(b"other"), "v\tv"), out);
        assert_eq!(apply(&rules, &key(), "v\tv"), out);
        assert_ne!(apply(&rules, &Key::random().unwrap(), "v\tv"), out);
    }

    #[test]
    fn conditions_pick_the_first_rule_that_holds() {
        let t = table(&["id", "bio"], &[]);
        let rules = rules_for(
            "      bio:\n        - Condition: {Contains: SECRET}\n          Set: hidden\n        - Condition: {Contains: '@'}\n          Set: mail\n",
            &t,
        )
        .unwrap();
        let k = key();
        assert_eq!(apply(&rules, &k, "1\tmy secret"), "1\thidden");
        assert_eq!(apply(&rules, &k, "1\tSecret first"), "1\thidden");
        assert_eq!(apply(&rules, &k, "1\ta@b"), "1\tmail");
        assert_eq!(apply(&rules, &k, "1\tnothing"), "1\tnothing");
        // Matched against the value, not its escaped form.
        let rules = rules_for(
            "      bio:\n        Condition: {Contains: \"a\\nb\"}\n        Set: nl\n",
            &t,
        )
        .unwrap();
        assert_eq!(apply(&rules, &k, "1\txa\\nbx"), "1\tnl");
    }

    #[test]
    fn binary_columns_are_written_as_base64_and_hex() {
        let t = table(
            &["id", "ip", "raw", "label"],
            &[("ip", "FROM_BASE64"), ("raw", "UNHEX")],
        );
        let rules = rules_for(
            "      ip:\n        Set: 127.0.0.1\n      raw:\n        Set: ab\n      label:\n        Ref: ip\n",
            &t,
        )
        .unwrap();
        let k = key();
        let out = apply(&rules, &k, "1\tCgAAAQ==\t00FF\tx");
        assert_eq!(out, "1\tMTI3LjAuMC4x\t6162\t127.0.0.1");
    }

    #[test]
    fn a_row_too_short_for_the_rules_is_an_error() {
        let t = table(&["a", "b", "c"], &[]);
        let rules = rules_for("      c:\n        Set: x\n", &t).unwrap();
        let k = key();
        let mut editor = RowEditor::new(&rules, &k);
        assert!(editor.apply(b"1\t2").is_err());
        assert_eq!(editor.apply(b"1\t2\t3").unwrap(), b"1\t2\tx");
    }

    #[test]
    fn compile_refuses_what_the_table_does_not_have() {
        let t = table(&["id", "email"], &[("blob", "ST_GeomFromWKB")]);
        assert!(
            rules_for("      mail:\n        Set: x\n", &t)
                .unwrap_err()
                .to_string()
                .contains("no column mail")
        );
        assert!(
            rules_for("      email:\n        Ref: other\n", &t)
                .unwrap_err()
                .to_string()
                .contains("Ref to no column other")
        );
        assert!(
            rules_for("      email:\n        Ref: email\n", &t)
                .unwrap_err()
                .to_string()
                .contains("Ref to itself")
        );

        let t = table(&["id", "geo"], &[("geo", "ST_GeomFromWKB(@geo)")]);
        assert!(
            rules_for("      geo:\n        Set: x\n", &t)
                .unwrap_err()
                .to_string()
                .contains("which rules cannot write")
        );
        // Untouched, such a column is no obstacle.
        assert!(rules_for("      id:\n        Set: 1\n", &t).is_ok());

        let mut t = table(&["id"], &[]);
        t.dialect.fields_enclosed_by = "\"".into();
        assert!(
            rules_for("      id:\n        Set: 1\n", &t)
                .unwrap_err()
                .to_string()
                .contains("default dialect")
        );
    }

    #[test]
    fn fields_by_index() {
        assert_eq!(nth_field(b"a\tbb\t", 0), Some(&b"a"[..]));
        assert_eq!(nth_field(b"a\tbb\t", 1), Some(&b"bb"[..]));
        assert_eq!(nth_field(b"a\tbb\t", 2), Some(&b""[..]));
        assert_eq!(nth_field(b"a\tbb\t", 3), None);
        assert_eq!(nth_field(b"", 0), Some(&b""[..]));
    }

    #[test]
    fn follow_keeps_rows_that_point_at_kept_keys_or_nowhere() {
        let follow = Follow {
            column: 1,
            encoding: Encoding::Text,
            key: Pick {
                table: 0,
                column: 0,
                encoding: Encoding::Text,
            },
        };
        let mut keys = Keys::new();
        for row in [
            "3\ta@example.com",
            "4\tb@example.com",
            "a\\tb\tx",
            "\\\\N\tx",
            "\\N\tnull",
        ] {
            follow.key.add(row.as_bytes(), &mut keys).unwrap();
        }
        let keys = Arc::new(keys);
        let filter = RowFilter::new(std::slice::from_ref(&follow), |_| keys.clone());
        assert!(filter.keeps(b"1\t3\tx").unwrap());
        assert!(filter.keeps(b"2\t4").unwrap());
        assert!(!filter.keeps(b"3\t2\tx").unwrap());
        assert!(!filter.keeps(b"4\t33\tx").unwrap());
        assert!(filter.keeps(b"5\t\\N\tx").unwrap(), "NULL points nowhere");
        assert!(filter.keeps(b"6\ta\\tb").unwrap(), "compared unescaped");
        assert!(
            filter.keeps(b"7\t\\\\N").unwrap(),
            "a backslash and N is a value"
        );
        assert!(filter.keeps(b"8").is_err());

        // Both sides decoded: base64 here, hex there.
        let follow = Follow {
            column: 0,
            encoding: Encoding::Base64,
            key: Pick {
                table: 0,
                column: 1,
                encoding: Encoding::Hex,
            },
        };
        let mut keys = Keys::new();
        follow.key.add(b"1\t3132", &mut keys).unwrap();
        assert!(follow.key.add(b"1", &mut keys).is_err());
        let keys = Arc::new(keys);
        let filter = RowFilter::new(std::slice::from_ref(&follow), |_| keys.clone());
        assert!(filter.keeps(b"MTI=").unwrap());
        assert!(!filter.keeps(b"MTM=").unwrap());
    }

    #[test]
    fn also_keeps_rows_any_column_points_at() {
        let pick = |table, encoding| Pick {
            table,
            column: 1,
            encoding,
        };
        let also = [
            Also {
                from: pick(1, Encoding::Text),
                key: 0,
                key_encoding: Encoding::Text,
            },
            Also {
                from: pick(2, Encoding::Base64),
                key: 0,
                key_encoding: Encoding::Text,
            },
        ];
        let mut a = Keys::new();
        let mut b = Keys::new();
        also[0].from.add(b"x\t3", &mut a).unwrap();
        also[0].from.add(b"y\t\\\\N", &mut a).unwrap();
        also[0].from.add(b"z\t\\N", &mut a).unwrap();
        also[1].from.add(b"x\tNQ==", &mut b).unwrap();
        assert_eq!(a.len(), 2, "NULL is no value");
        let (a, b) = (Arc::new(a), Arc::new(b));
        let filter = RowFilter::also(&also, |p| if p.table == 1 { a.clone() } else { b.clone() });
        assert!(filter.keeps(b"3\tthree").unwrap());
        assert!(filter.keeps(b"5").unwrap(), "decoded on both sides");
        assert!(
            filter.keeps(b"\\\\N\tx").unwrap(),
            "a backslash and N is a value"
        );
        assert!(!filter.keeps(b"4\tfour").unwrap());
        assert!(
            !filter.keeps(b"\\N\tnull").unwrap(),
            "NULL is pointed at by nothing"
        );
        let none = RowFilter::also(&[], |_| a.clone());
        assert!(!none.keeps(b"3").unwrap());
        let short = RowFilter::also(
            &[Also {
                from: pick(1, Encoding::Text),
                key: 3,
                key_encoding: Encoding::Text,
            }],
            |_| a.clone(),
        );
        assert!(short.keeps(b"3\tx").is_err());
    }

    #[test]
    fn bind_refuses_a_follow_it_cannot_keep_to() {
        let videos = named(table(&["id", "title"], &[]), "videos");
        let mut pair = named(table(&["a", "b"], &[]), "pair");
        pair.primary_key = vec!["a".into(), "b".into()];
        let tags = named(table(&["tag_id", "video_id"], &[]), "tags_videos");
        let mut quoted = named(table(&["id", "video_id"], &[]), "quoted");
        quoted.dialect.fields_enclosed_by = "\"".into();
        let dump = dump_of(vec![videos, pair, tags, quoted]);
        let err = |yaml: &str| {
            bind(&Config::parse(yaml).unwrap(), &dump)
                .unwrap_err()
                .to_string()
        };
        let follows = |target: &str| {
            err(&format!(
                "tables:\n  videos:\n    keep: 1\n  pair:\n    keep: 1\n  tags_videos:\n    follow:\n      video_id: {target}\n"
            ))
        };
        assert_eq!(
            follows("films"),
            "shop.tags_videos: video_id: follows shop.films, which the dump does not have"
        );
        assert_eq!(
            follows("other.videos"),
            "shop.tags_videos: video_id: follows other.videos, which the dump does not have"
        );
        assert_eq!(
            follows("tags_videos"),
            "shop.tags_videos: video_id: follows its own table"
        );
        assert_eq!(
            follows("pair"),
            "shop.tags_videos: video_id: follows shop.pair, whose primary key is not one column"
        );
        assert_eq!(
            err(
                "tables:\n  videos:\n    keep: 1\n  tags_videos:\n    follow:\n      vid: videos\n"
            ),
            "shop.tags_videos: no column vid"
        );
        assert!(
            err(
                "tables:\n  videos:\n    keep: 1\n  quoted:\n    follow:\n      video_id: videos\n"
            )
            .starts_with("shop.quoted: follow needs the default dialect")
        );

        // The followed table may come after its follower, and name its schema.
        let settings = bind(
            &Config::parse(
                "tables:\n  tags_videos:\n    follow:\n      video_id: shop.videos\n  videos:\n    keep: 1\n",
            )
            .unwrap(),
            &dump,
        )
        .unwrap();
        let follow = &settings[&2].follow;
        assert_eq!(
            (follow.len(), follow[0].key.table, follow[0].key.column),
            (1, 0, 0)
        );

        // A followed table that is not cut.
        let settings = bind(
            &Config::parse("tables:\n  tags_videos:\n    follow:\n      video_id: videos\n")
                .unwrap(),
            &dump,
        )
        .unwrap();
        assert_eq!(settings[&2].follow[0].key.table, 0);
        assert_eq!(
            err("tables:\n  tags_videos:\n    follow:\n      video_id: quoted\n"),
            "shop.tags_videos: video_id: follows shop.quoted, whose rows are not in the default dialect"
        );
    }

    #[test]
    fn bind_refuses_an_also_it_cannot_read() {
        let videos = named(table(&["id", "title"], &[]), "videos");
        let mut pair = named(table(&["a", "b"], &[]), "pair");
        pair.primary_key = vec!["a".into(), "b".into()];
        let items = named(table(&["id", "video_id"], &[]), "items");
        let mut quoted = named(table(&["id", "video_id"], &[]), "quoted");
        quoted.dialect.fields_enclosed_by = "\"".into();
        let dump = dump_of(vec![videos, pair, items, quoted]);
        let err = |yaml: &str| {
            bind(&Config::parse(yaml).unwrap(), &dump)
                .unwrap_err()
                .to_string()
        };
        let also = |table: &str, from: &str| {
            err(&format!(
                "tables:\n  {table}:\n    keep: 1\n    also:\n      {from}\n"
            ))
        };
        assert_eq!(
            also("videos", "films: video_id"),
            "shop.videos: also shop.films: the dump does not have it"
        );
        assert_eq!(
            also("videos", "other.items: video_id"),
            "shop.videos: also other.items: the dump does not have it"
        );
        assert_eq!(
            also("videos", "videos: id"),
            "shop.videos: also shop.videos: its own table"
        );
        assert_eq!(
            also("videos", "items: vid"),
            "shop.videos: also shop.items: no column vid"
        );
        assert_eq!(
            also("videos", "quoted: video_id"),
            "shop.videos: also shop.quoted: its rows are not in the default dialect"
        );
        assert_eq!(
            also("pair", "items: video_id"),
            "shop.pair: also needs a primary key of one column"
        );
        assert!(
            also("quoted", "items: video_id")
                .starts_with("shop.quoted: also needs the default dialect")
        );

        // Each table's rows are settled before the tables that read them.
        assert_eq!(
            err(
                "tables:\n  videos:\n    keep: 1\n    also:\n      items: video_id\n  items:\n    follow:\n      video_id: videos\n"
            ),
            "shop.videos: follow and also go in a circle: shop.videos -> shop.items -> shop.videos"
        );

        let settings = bind(
            &Config::parse(
                "tables:\n  videos:\n    keep: 1\n    also:\n      shop.items: [video_id, id]\n  pair:\n    follow:\n      a: videos\n",
            )
            .unwrap(),
            &dump,
        )
        .unwrap();
        let also: Vec<(usize, usize)> = settings[&0]
            .also
            .iter()
            .map(|a| (a.from.table, a.from.column))
            .collect();
        assert_eq!(also, [(2, 1), (2, 0)]);
    }

    #[test]
    fn a_row_too_short_for_follow_stops_its_file() {
        let follow = Follow {
            column: 50,
            encoding: Encoding::Text,
            key: Pick {
                table: 0,
                column: 0,
                encoding: Encoding::Text,
            },
        };
        let filter = RowFilter::new(std::slice::from_ref(&follow), |_| Arc::new(Keys::new()));
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/dump/shop@users@@0.tsv.zst");
        let err = crate::stream::each_row(
            &crate::stream::Source {
                path: &path,
                compression: crate::codec::Compression::Zstd,
                skip: 0,
                filter: Some(&filter),
                also: None,
                rules: None,
                stop: &std::sync::atomic::AtomicBool::new(false),
            },
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "shop@users@@0.tsv.zst: row 1: row has fewer than 51 fields"
        );
    }
}
