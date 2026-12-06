//! The ruleset bound to a dump's tables, and applied to a row at a time.
//!
//! Every replacement is drawn from a keyed hash of the original value, so a
//! value gets the same replacement in every column and table it appears in,
//! with nothing kept in memory. Without the key the replacements say nothing
//! about the originals.

use std::collections::HashMap;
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
    pub rules: Option<Arc<TableRules>>,
}

/// Binds the ruleset to the dump's tables, keyed by their index in
/// `dump.tables`. Anything the ruleset names that the dump does not have is
/// an error: a renamed column would otherwise go through as it is.
pub fn bind(config: &Config, dump: &Dump) -> Result<HashMap<usize, TableSettings>> {
    let mut out: HashMap<usize, TableSettings> = HashMap::new();
    let mut claimed: HashMap<usize, &str> = HashMap::new();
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
                            rules: rules.map(Arc::new),
                        },
                    );
                }
                Err(e) => problems.push(format!("{}: {e}", table.id())),
            }
        }
    }
    if !problems.is_empty() {
        bail!("{}", problems.join("\n"));
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Text,
    Base64,
    Hex,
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
    let decoded_with = |column: &str| {
        table
            .decode
            .iter()
            .find(|(c, _)| c == column)
            .map(|(_, f)| f.as_str())
            .unwrap_or_default()
    };
    // A column LOAD DATA decodes some other way can only be left alone.
    let encoding_of = |column: &str| -> Result<Encoding> {
        match decoded_with(column) {
            "" => Ok(Encoding::Text),
            "FROM_BASE64" => Ok(Encoding::Base64),
            "UNHEX" => Ok(Encoding::Hex),
            other => bail!("column {column} is decoded with {other}, which rules cannot write"),
        }
    };
    let mut encodings = vec![Encoding::Text; table.columns.len()];

    let mut columns = Vec::new();
    let mut refs = Vec::new();
    let mut width = 0;
    for cc in &tc.columns {
        let Some(index) = index_of(&cc.name) else {
            bail!("no column {}", cc.name);
        };
        encodings[index] = encoding_of(&cc.name)?;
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
                    encodings[src] = encoding_of(source)?;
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
    let text = tsv::unescape(field);
    Ok(match encoding {
        Encoding::Text => text.into_owned(),
        Encoding::Base64 => BASE64.decode(&text)?,
        Encoding::Hex => HEXUPPER_PERMISSIVE.decode(&text)?,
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
}
