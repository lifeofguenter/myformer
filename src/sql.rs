//! Splits a dump's SQL scripts into statements as the mysql client does:
//! `DELIMITER` lines, quoted strings and names, and comments. Executable
//! comments (`/*!50003 ... */`) and hints are part of their statement;
//! other comments are dropped.

use std::borrow::Cow;
use std::collections::HashMap;

/// Quoting and escaping as the server reads it with its default sql_mode.
pub fn quote_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            '\x1a' => out.push_str("\\Z"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

pub fn quote_name(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

pub fn statements(script: &str) -> Vec<String> {
    let b = script.as_bytes();
    let n = b.len();
    let mut delimiter: Vec<u8> = b";".to_vec();
    let mut out = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut blank = true;
    let mut i = 0;

    let mut finish = |cur: &mut Vec<u8>, blank: &mut bool| {
        if !*blank {
            let s = String::from_utf8(std::mem::take(cur)).expect("split at ASCII");
            out.push(s.trim().to_string());
        }
        cur.clear();
        *blank = true;
    };
    let line_end = |from: usize| {
        b[from..]
            .iter()
            .position(|&c| c == b'\n')
            .map_or(n, |p| from + p)
    };

    while i < n {
        if blank
            && starts_with_ci(&b[i..], b"delimiter")
            && b.get(i + 9).is_some_and(|c| *c == b' ' || *c == b'\t')
        {
            let end = line_end(i);
            let new = script[i + 9..end].trim();
            if !new.is_empty() {
                delimiter = new.as_bytes().to_vec();
            }
            cur.clear();
            i = end;
            continue;
        }
        let c = b[i];
        match c {
            b'\'' | b'"' | b'`' => {
                let mut j = i + 1;
                while j < n {
                    if b[j] == c {
                        if b.get(j + 1) == Some(&c) {
                            j += 2;
                            continue;
                        }
                        break;
                    }
                    if c != b'`' && b[j] == b'\\' {
                        j += 2;
                        continue;
                    }
                    j += 1;
                }
                let end = (j + 1).min(n);
                cur.extend_from_slice(&b[i..end]);
                blank = false;
                i = end;
            }
            b'-' if b.get(i + 1) == Some(&b'-')
                && b.get(i + 2)
                    .is_none_or(|c| c.is_ascii_whitespace() || c.is_ascii_control()) =>
            {
                i = line_end(i);
            }
            b'#' => i = line_end(i),
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = b[i + 2..]
                    .windows(2)
                    .position(|w| w == b"*/")
                    .map_or(n, |p| i + 2 + p + 2);
                if matches!(b.get(i + 2), Some(b'!') | Some(b'+')) {
                    cur.extend_from_slice(&b[i..end]);
                    blank = false;
                } else {
                    cur.push(b' ');
                }
                i = end;
            }
            _ if b[i..].starts_with(&delimiter) => {
                finish(&mut cur, &mut blank);
                i += delimiter.len();
            }
            _ => {
                if !c.is_ascii_whitespace() {
                    blank = false;
                }
                cur.push(c);
                i += 1;
            }
        }
    }
    finish(&mut cur, &mut blank);
    out
}

/// Renames schemas in one statement of a dump's scripts, to load the dump
/// under other names: a name in front of a dot that is not itself behind
/// one (`shop`.`users`, shop.users), and the name after DATABASE, SCHEMA
/// or USE. Strings, comments and optimizer hints stay as they are; an
/// executable comment (`/*!50001 ... */`) is read as the SQL it holds.
///
/// A table alias, or a table named like a renamed schema, in front of a
/// column (`shop.id`) reads the same as a schema and is renamed too.
pub fn rename_schemas<'a>(stmt: &'a str, renames: &HashMap<String, String>) -> Cow<'a, str> {
    if renames.is_empty() {
        return Cow::Borrowed(stmt);
    }
    let toks = tokens(stmt);
    let text = |t: &Tok| &stmt[t.start..t.end];
    // The tokens that are not space or comment.
    let sig: Vec<usize> = (0..toks.len())
        .filter(|&i| toks[i].kind != Kind::Space)
        .collect();
    let mut edits = Vec::new();
    for (k, &i) in sig.iter().enumerate() {
        let t = &toks[i];
        let name = match t.kind {
            Kind::Name => Cow::Borrowed(text(t)),
            Kind::Quoted => Cow::Owned(stmt[t.start + 1..t.end - 1].replace("``", "`")),
            _ => continue,
        };
        let Some(new) = renames.get(name.as_ref()) else {
            continue;
        };
        // A user variable (@shop.x), or the host of user@host.
        if i > 0 && toks[i - 1].kind == Kind::At {
            continue;
        }
        if k > 0 && toks[sig[k - 1]].kind == Kind::Dot {
            continue;
        }
        let qualifies = sig.get(k + 1).is_some_and(|&n| toks[n].kind == Kind::Dot);
        let mut named = false;
        for &p in sig[..k].iter().rev() {
            if toks[p].kind != Kind::Name {
                break;
            }
            let word = text(&toks[p]);
            if ["IF", "NOT", "EXISTS"]
                .iter()
                .any(|w| word.eq_ignore_ascii_case(w))
            {
                continue;
            }
            named = ["DATABASE", "SCHEMA", "USE"]
                .iter()
                .any(|w| word.eq_ignore_ascii_case(w));
            break;
        }
        if qualifies || named {
            edits.push((t.start, t.end, quote_name(new)));
        }
    }
    if edits.is_empty() {
        return Cow::Borrowed(stmt);
    }
    let mut out = String::with_capacity(stmt.len() + 16);
    let mut at = 0;
    for (start, end, new) in edits {
        out.push_str(&stmt[at..start]);
        out.push_str(&new);
        at = end;
    }
    out.push_str(&stmt[at..]);
    Cow::Owned(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Whitespace, a comment, a hint, or the marks around an executable
    /// comment.
    Space,
    Name,
    /// A name in backticks.
    Quoted,
    Dot,
    At,
    /// A string, or any other character.
    Other,
}

struct Tok {
    kind: Kind,
    start: usize,
    end: usize,
}

fn tokens(s: &str) -> Vec<Tok> {
    let b = s.as_bytes();
    let n = b.len();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80;
    let run = |from: usize, f: &dyn Fn(u8) -> bool| {
        b[from..]
            .iter()
            .position(|&c| !f(c))
            .map_or(n, |p| from + p)
    };
    let line_end = |from: usize| run(from, &|c| c != b'\n');
    let mut out = Vec::new();
    let mut executable = false;
    let mut i = 0;
    while i < n {
        let c = b[i];
        let (kind, end) = match c {
            _ if c.is_ascii_whitespace() => (Kind::Space, run(i, &|c| c.is_ascii_whitespace())),
            b'-' if b.get(i + 1) == Some(&b'-')
                && b.get(i + 2)
                    .is_none_or(|c| c.is_ascii_whitespace() || c.is_ascii_control()) =>
            {
                (Kind::Space, line_end(i))
            }
            b'#' => (Kind::Space, line_end(i)),
            b'/' if b.get(i + 1) == Some(&b'*') && b.get(i + 2) == Some(&b'!') => {
                executable = true;
                (Kind::Space, run(i + 3, &|c| c.is_ascii_digit()))
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = b[i + 2..]
                    .windows(2)
                    .position(|w| w == b"*/")
                    .map_or(n, |p| i + 2 + p + 2);
                (Kind::Space, end)
            }
            b'*' if executable && b.get(i + 1) == Some(&b'/') => {
                executable = false;
                (Kind::Space, i + 2)
            }
            b'\'' | b'"' | b'`' => {
                let mut j = i + 1;
                while j < n {
                    if b[j] == c {
                        if b.get(j + 1) == Some(&c) {
                            j += 2;
                            continue;
                        }
                        break;
                    }
                    if c != b'`' && b[j] == b'\\' {
                        j += 2;
                        continue;
                    }
                    j += 1;
                }
                let kind = if c == b'`' && j < n {
                    Kind::Quoted
                } else {
                    Kind::Other
                };
                (kind, (j + 1).min(n))
            }
            b'.' => (Kind::Dot, i + 1),
            b'@' => (Kind::At, i + 1),
            _ if word(c) => (Kind::Name, run(i, &word)),
            _ => (Kind::Other, i + 1),
        };
        out.push(Tok {
            kind,
            start: i,
            end,
        });
        i = end;
    }
    out
}

fn starts_with_ci(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_like_the_mysql_client() {
        let script = r#"-- header comment
--
/*!40101 SET @saved_cs_client = @@character_set_client */;
CREATE TABLE `a;b` (
  `x` varchar(10) DEFAULT 'it''s; \' fine', # trailing
  /* plain; comment */ `y` int
);
delimiter ;;
CREATE PROCEDURE p() BEGIN SELECT ';'; SELECT "a;"; END ;;
/*!50003 CREATE*/ /*!50003 TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET NEW.x = 1; END */;;
DELIMITER ;
SELECT 1--1;
SELECT 2;
-- only a comment
"#;
        assert_eq!(
            statements(script),
            vec![
                "/*!40101 SET @saved_cs_client = @@character_set_client */",
                "CREATE TABLE `a;b` (\n  `x` varchar(10) DEFAULT 'it''s; \\' fine', \n    `y` int\n)",
                "CREATE PROCEDURE p() BEGIN SELECT ';'; SELECT \"a;\"; END",
                "/*!50003 CREATE*/ /*!50003 TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET NEW.x = 1; END */",
                "SELECT 1--1",
                "SELECT 2",
            ]
        );
    }

    #[test]
    fn nothing_but_comments() {
        assert!(statements("-- x\n/* y */\n# z\n").is_empty());
        assert!(statements("").is_empty());
    }

    fn renames(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn renames_schema_references() {
        let r = renames(&[("shop", "shop_dev"), ("odd`one", "b")]);
        let cases = [
            (
                "CREATE DATABASE /*!32312 IF NOT EXISTS*/ `shop` /*!40100 DEFAULT CHARACTER SET utf8mb4 */",
                "CREATE DATABASE /*!32312 IF NOT EXISTS*/ `shop_dev` /*!40100 DEFAULT CHARACTER SET utf8mb4 */",
            ),
            ("USE `shop`", "USE `shop_dev`"),
            (
                "/*!50003 ALTER DATABASE shop CHARACTER SET latin1 */",
                "/*!50003 ALTER DATABASE `shop_dev` CHARACTER SET latin1 */",
            ),
            (
                "/*!50001 CREATE VIEW `v` AS select `u`.`id` from `shop` . `users` `u` join `odd``one`.`t` */",
                "/*!50001 CREATE VIEW `v` AS select `u`.`id` from `shop_dev` . `users` `u` join `b`.`t` */",
            ),
            (
                "CREATE FUNCTION f() RETURNS INT RETURN (SELECT COUNT(*) FROM shop.users WHERE shop.users.id > 0)",
                "CREATE FUNCTION f() RETURNS INT RETURN (SELECT COUNT(*) FROM `shop_dev`.users WHERE `shop_dev`.users.id > 0)",
            ),
            (
                "GRANT SELECT ON shop.* TO x",
                "GRANT SELECT ON `shop_dev`.* TO x",
            ),
        ];
        for (stmt, want) in cases {
            assert_eq!(rename_schemas(stmt, &r), want);
        }
    }

    #[test]
    fn leaves_what_is_not_a_schema() {
        let r = renames(&[("shop", "shop_dev")]);
        for stmt in [
            "SELECT shop FROM t",
            "SELECT t.shop, x.shop.y FROM t",
            "SELECT 'shop.users', \"shop.users\" FROM t",
            "SELECT 1 -- shop.users\nFROM t /* shop.users */",
            "SELECT /*+ BKA(shop.users) */ 1",
            "SET @shop.total = 1, @`shop`.x = 2",
            "CREATE DEFINER=`root`@`shop` PROCEDURE p() BEGIN END",
            "CREATE TABLE shop_items (id INT)",
            "SELECT `shop",
        ] {
            assert!(
                matches!(rename_schemas(stmt, &r), Cow::Borrowed(s) if s == stmt),
                "{stmt}"
            );
        }
        assert!(matches!(
            rename_schemas("USE shop", &HashMap::new()),
            Cow::Borrowed("USE shop")
        ));
    }

    #[test]
    fn quoting() {
        assert_eq!(quote_string("a'b\\c\n\t\0"), "'a\\'b\\\\c\\n\\t\\0'");
        assert_eq!(quote_name("odd`name"), "`odd``name`");
    }
}
