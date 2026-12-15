//! The YAML ruleset: per table, which rows to keep and what to put in place
//! of each column's values.
//!
//! ```yaml
//! tables:
//!   users:                     # or shop.users for one schema only
//!     keep: 100000             # the rows with the highest primary key
//!     columns:
//!       email:
//!         Email: qa+%s@example.com
//!       notes:
//!         - Condition:
//!             Contains: "@"
//!           Set: "[redacted]"
//!   logins:
//!     follow:
//!       user_id: users         # only the rows of the users kept
//!   orders:
//!     keep: 1000
//!     also:
//!       refunds: order_id      # and the orders of the refunds kept
//! ```

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_yaml_ng::{Mapping, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub tables: Vec<TableConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableConfig {
    /// As written: `table` or `schema.table`.
    pub key: String,
    pub schema: Option<String>,
    pub table: String,
    pub keep: Option<u64>,
    /// A column and the table it points at, as written: only rows that point
    /// at a row that table keeps stay.
    pub follow: Vec<(String, String)>,
    /// A table, as written, and its column that points at this table's
    /// primary key: beside the rows `keep` keeps, those that a row the other
    /// table keeps points at stay.
    pub also: Vec<(String, String)>,
    pub columns: Vec<ColumnConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnConfig {
    pub name: String,
    /// The first rule whose condition holds applies.
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub condition: Option<Condition>,
    pub action: Action,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    /// Case-insensitive.
    Contains(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// `%s` is replaced with 16 hex digits drawn from the value.
    Email(String),
    /// A prefix, `999` and 10 digits drawn from the value.
    Tel(Option<String>),
    /// A fixed value; `None` is NULL.
    Set(Option<String>),
    /// The value written to another column of the row.
    Ref(String),
    /// A number of this many digits drawn from the value.
    RandomInt(u32),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    tables: Mapping,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTable {
    keep: Option<u64>,
    follow: Option<Mapping>,
    also: Option<Mapping>,
    #[serde(default)]
    columns: Mapping,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    #[serde(rename = "Condition")]
    condition: Option<RawCondition>,
    #[serde(rename = "Email")]
    email: Option<String>,
    #[serde(rename = "Tel", default, deserialize_with = "present")]
    tel: Option<Value>,
    #[serde(rename = "Set", default, deserialize_with = "present")]
    set: Option<Value>,
    #[serde(rename = "Ref")]
    reference: Option<String>,
    #[serde(rename = "RandomInt")]
    random_int: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCondition {
    #[serde(rename = "Contains")]
    contains: String,
}

/// Tells a key given as `~` from one left out.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

fn scalar(value: Value) -> Result<Option<String>> {
    Ok(match value {
        Value::Null => None,
        Value::String(s) => Some(s),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if b { "1" } else { "0" }.to_string()),
        _ => bail!("takes a single value"),
    })
}

fn key_name(key: &Value) -> Result<String> {
    match key {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        other => Err(anyhow!("not a name: {other:?}")),
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).with_context(|| format!("{}", path.display()))?;
        Config::parse(&text).with_context(|| format!("{}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawConfig = serde_yaml_ng::from_str(text)?;
        let mut tables = Vec::new();
        for (key, value) in raw.tables {
            let key = key_name(&key)?;
            let table = parse_table(&key, value).with_context(|| format!("tables.{key}"))?;
            tables.push(table);
        }
        Ok(Config { tables })
    }
}

fn parse_table(key: &str, value: Value) -> Result<TableConfig> {
    let raw: RawTable = if value.is_null() {
        RawTable {
            keep: None,
            follow: None,
            also: None,
            columns: Mapping::new(),
        }
    } else {
        serde_yaml_ng::from_value(value)?
    };
    let (schema, table) = match key.split_once('.') {
        Some((s, t)) => (Some(s.to_string()), t.to_string()),
        None => (None, key.to_string()),
    };
    if table.is_empty() || schema.as_deref() == Some("") {
        bail!("not a table: {key}");
    }
    let mut follow = Vec::new();
    if let Some(mapping) = raw.follow {
        if raw.keep.is_some() {
            bail!("keep and follow do not go together");
        }
        if mapping.is_empty() {
            bail!("follow needs a column and the table it points at");
        }
        for (column, target) in mapping {
            let column = key_name(&column)?;
            let target = match target {
                Value::String(t) if !t.is_empty() => t,
                _ => bail!("follow.{column}: needs the table it points at"),
            };
            follow.push((column, target));
        }
    }
    let mut also = Vec::new();
    if let Some(mapping) = raw.also {
        if raw.keep.is_none() {
            bail!("also needs keep: without it every row stays");
        }
        if mapping.is_empty() {
            bail!("also needs a table and its column that points here");
        }
        for (source, columns) in mapping {
            let source = key_name(&source)?;
            let columns = match columns {
                Value::String(c) => vec![Value::String(c)],
                Value::Sequence(cs) if !cs.is_empty() => cs,
                _ => bail!("also.{source}: needs its column that points here"),
            };
            for column in columns {
                match column {
                    Value::String(c) if !c.is_empty() => also.push((source.clone(), c)),
                    _ => bail!("also.{source}: needs its column that points here"),
                }
            }
        }
    }
    let mut columns = Vec::new();
    for (name, value) in raw.columns {
        let name = key_name(&name)?;
        let rules = parse_rules(value).with_context(|| format!("columns.{name}"))?;
        columns.push(ColumnConfig { name, rules });
    }
    Ok(TableConfig {
        key: key.to_string(),
        schema,
        table,
        keep: raw.keep,
        follow,
        also,
        columns,
    })
}

fn parse_rules(value: Value) -> Result<Vec<Rule>> {
    let raws: Vec<RawRule> = match value {
        Value::Sequence(_) => serde_yaml_ng::from_value(value)?,
        Value::Mapping(_) => vec![serde_yaml_ng::from_value(value)?],
        _ => bail!("needs a rule, or a list of rules"),
    };
    if raws.is_empty() {
        bail!("needs a rule, or a list of rules");
    }
    raws.into_iter()
        .enumerate()
        .map(|(i, raw)| parse_rule(raw).with_context(|| format!("rule {}", i + 1)))
        .collect()
}

fn parse_rule(raw: RawRule) -> Result<Rule> {
    let mut actions = Vec::new();
    if let Some(pattern) = raw.email {
        if !pattern.contains("%s") {
            bail!("Email needs %s in its pattern: {pattern}");
        }
        actions.push(Action::Email(pattern));
    }
    if let Some(prefix) = raw.tel {
        actions.push(Action::Tel(scalar(prefix).context("Tel")?));
    }
    if let Some(value) = raw.set {
        actions.push(Action::Set(scalar(value).context("Set")?));
    }
    if let Some(column) = raw.reference {
        actions.push(Action::Ref(column));
    }
    if let Some(digits) = raw.random_int {
        if !(1..=18).contains(&digits) {
            bail!("RandomInt takes 1 to 18 digits: {digits}");
        }
        actions.push(Action::RandomInt(digits));
    }
    if actions.len() != 1 {
        bail!("needs exactly one of Email, Tel, Set, Ref, RandomInt");
    }
    let condition = match raw.condition {
        Some(c) if c.contains.is_empty() => bail!("Contains needs a value"),
        Some(c) => Some(Condition::Contains(c.contains)),
        None => None,
    };
    Ok(Rule {
        condition,
        action: actions.remove(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_rule() {
        let config = Config::parse(
            r#"
tables:
  users:
    keep: 100000
    columns:
      email:
        Email: qa+%s@example.com
      phone:
        Tel: "+27"
      fax:
        Tel:
      name:
        Set: Jane Doe
      note:
        Set: ~
      zero:
        Set: 0
      login:
        Ref: email
      pin:
        RandomInt: 4
      bio:
        - Condition:
            Contains: "@"
          Set: "[redacted]"
        - Set: ""
  shop.logs:
    keep: 10
  shop.plain:
  orders:
    follow:
      user_id: users
      shop_id: shop.shops
  shops:
    keep: 5
    also:
      orders: shop_id
      shop.moves: [from_id, to_id]
"#,
        )
        .unwrap();

        assert_eq!(config.tables.len(), 5);
        let users = &config.tables[0];
        assert_eq!(
            (users.schema.as_deref(), users.table.as_str()),
            (None, "users")
        );
        assert_eq!(users.keep, Some(100000));
        let actions: Vec<&Action> = users.columns.iter().map(|c| &c.rules[0].action).collect();
        assert_eq!(
            actions,
            vec![
                &Action::Email("qa+%s@example.com".into()),
                &Action::Tel(Some("+27".into())),
                &Action::Tel(None),
                &Action::Set(Some("Jane Doe".into())),
                &Action::Set(None),
                &Action::Set(Some("0".into())),
                &Action::Ref("email".into()),
                &Action::RandomInt(4),
                &Action::Set(Some("[redacted]".into())),
            ]
        );
        let bio = &users.columns[8];
        assert_eq!(bio.rules.len(), 2);
        assert_eq!(
            bio.rules[0].condition,
            Some(Condition::Contains("@".into()))
        );
        assert_eq!(bio.rules[1].condition, None);

        let logs = &config.tables[1];
        assert_eq!(
            (logs.schema.as_deref(), logs.table.as_str()),
            (Some("shop"), "logs")
        );
        assert_eq!(logs.keep, Some(10));
        assert!(logs.follow.is_empty());
        assert!(config.tables[2].columns.is_empty());
        assert_eq!(
            config.tables[3].follow,
            vec![
                ("user_id".to_string(), "users".to_string()),
                ("shop_id".to_string(), "shop.shops".to_string()),
            ]
        );
        assert!(config.tables[3].also.is_empty());
        assert_eq!(
            config.tables[4].also,
            vec![
                ("orders".to_string(), "shop_id".to_string()),
                ("shop.moves".to_string(), "from_id".to_string()),
                ("shop.moves".to_string(), "to_id".to_string()),
            ]
        );
    }

    fn error(yaml: &str) -> String {
        format!("{:#}", Config::parse(yaml).unwrap_err())
    }

    #[test]
    fn refuses_what_it_cannot_apply() {
        assert!(
            error("tables:\n  t:\n    columns:\n      c:\n        Email: x@example.com\n")
                .contains("Email needs %s")
        );
        assert!(
            error("tables:\n  t:\n    columns:\n      c:\n        Set: a\n        Tel: b\n")
                .contains("exactly one of")
        );
        assert!(error("tables:\n  t:\n    columns:\n      c: {}\n").contains("exactly one of"));
        assert!(
            error("tables:\n  t:\n    columns:\n      c:\n        Hash: x\n")
                .contains("unknown field `Hash`")
        );
        assert!(
            error("tables:\n  t:\n    columns:\n      c:\n        RandomInt: 19\n")
                .contains("1 to 18 digits")
        );
        assert!(
            error("tables:\n  t:\n    columns:\n      c:\n        Set: [a]\n")
                .contains("single value")
        );
        assert!(error("tables:\n  t:\n    columns:\n      c: x\n").contains("a list of rules"));
        assert!(error("tables:\n  t:\n    columns:\n      c: []\n").contains("a list of rules"));
        assert!(error("tables:\n  t:\n    kept: 1\n").contains("unknown field `kept`"));
        assert!(
            error("tables:\n  t:\n    keep: 1\n    follow:\n      a: b\n")
                .contains("keep and follow do not go together")
        );
        assert!(error("tables:\n  t:\n    follow: {}\n").contains("follow needs a column"));
        assert!(
            error("tables:\n  t:\n    follow:\n      a: [b]\n")
                .contains("follow.a: needs the table it points at")
        );
        assert!(error("tables:\n  t:\n    also:\n      a: b\n").contains("also needs keep"));
        assert!(
            error("tables:\n  t:\n    keep: 1\n    also: {}\n")
                .contains("also needs a table and its column")
        );
        for columns in ["[]", "~", "''", "[a, '']", "{b: c}"] {
            assert!(
                error(&format!(
                    "tables:\n  t:\n    keep: 1\n    also:\n      a: {columns}\n"
                ))
                .contains("also.a: needs its column that points here"),
                "{columns}"
            );
        }
        assert!(error("table:\n  t: {}\n").contains("unknown field `table`"));
        assert!(error("tables:\n  .t: {}\n").contains("not a table"));
        assert!(error(
            "tables:\n  t:\n    columns:\n      c:\n        Condition: {Contains: ''}\n        Set: x\n"
        )
        .contains("Contains needs a value"));
        assert!(
            error("tables:\n  t:\n    columns:\n      c:\n        Email: a\n")
                .starts_with("tables.t: columns.c: rule 1: ")
        );
    }

    #[test]
    fn an_empty_file_has_no_rules() {
        assert!(Config::parse("{}").unwrap().tables.is_empty());
    }
}
