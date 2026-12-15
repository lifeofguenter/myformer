//! `import` of the fixture dump into the test MySQL.
//!
//! One test per schema the imports go into: `shop`, `shop_copy` for
//! --rename-schema, `shop_follow` for a ruleset with `follow`, `shop_also`
//! for one with `also`, and `shop_unique` for one that breaks a unique key.

mod common;

use std::fs;

use myformer::import::{self, Options};
use myformer::server::Server;
use myformer::{Config, Log};
use mysql::Conn;
use mysql::prelude::Queryable;

/// A table as SHOW CREATE TABLE has it, without the AUTO_INCREMENT counter.
fn created(conn: &mut Conn, schema: &str, table: &str) -> String {
    let (_, create): (String, String) = conn
        .query_first(format!("SHOW CREATE TABLE `{schema}`.`{table}`"))
        .unwrap()
        .unwrap();
    without_counter(&create)
}

/// The CREATE TABLE in one of the fixture dump's table scripts.
fn dumped(script: &str) -> String {
    let sql = fs::read_to_string(common::fixture("dump").join(script)).unwrap();
    let start = sql.find("CREATE TABLE").unwrap();
    let end = start + sql[start..].find(";\n").unwrap();
    without_counter(&sql[start..end].replace("CREATE TABLE IF NOT EXISTS", "CREATE TABLE"))
}

fn without_counter(create: &str) -> String {
    create
        .split(' ')
        .filter(|w| !w.starts_with("AUTO_INCREMENT="))
        .collect::<Vec<_>>()
        .join(" ")
}

fn opts(server: &Server, flush: bool) -> Options {
    Options {
        dump: common::fixture("dump"),
        server: server.clone(),
        threads: 3,
        flush,
        rename: Vec::new(),
    }
}

fn renamed(server: &Server, flush: bool, rename: &[(&str, &str)]) -> Options {
    Options {
        rename: rename
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect(),
        ..opts(server, flush)
    }
}

fn text(v: &[&str]) -> Vec<Option<String>> {
    v.iter()
        .map(|s| {
            if *s == "NULL" {
                None
            } else {
                Some(s.to_string())
            }
        })
        .collect()
}

#[test]
fn imports_the_dump_as_load_dump_would() {
    let Some((server, mut conn)) = common::mysql() else {
        return;
    };
    conn.query_drop("DROP DATABASE IF EXISTS shop").unwrap();
    let config = common::config();
    let key = common::key();
    import::run(&config, &key, &opts(&server, false), &Log::discard()).unwrap();

    conn.query_drop("SET time_zone = '+00:00'").unwrap();
    let counts = common::rows(
        &mut conn,
        "SELECT (SELECT COUNT(*) FROM shop.users), (SELECT COUNT(*) FROM shop.orders), \
         (SELECT MIN(id) FROM shop.orders), (SELECT COUNT(*) FROM shop.events), \
         (SELECT COUNT(*) FROM shop.`odd name`), (SELECT COUNT(*) FROM shop.nothing)",
    );
    assert_eq!(counts, [text(&["4", "2000", "28001", "3", "2", "0"])]);
    // The indexes and the foreign key come back after the rows, as the dump
    // has them.
    for (table, script) in [
        ("users", "shop@users.sql"),
        ("orders", "shop@orders.sql"),
        ("events", "shop@events.sql"),
        ("odd name", "shop@odd%20name.sql"),
        ("nothing", "shop@nothing.sql"),
    ] {
        assert_eq!(created(&mut conn, "shop", table), dumped(script), "{table}");
    }

    let users = common::rows(
        &mut conn,
        "SELECT id, email = login, name, LEFT(phone, 6), LENGTH(pin), HEX(avatar), ip, \
         HEX(flags), ST_AsText(loc), meta, HEX(bio), created_at, seen_at FROM shop.users ORDER BY id",
    );
    assert_eq!(
        users,
        [
            text(&[
                "1",
                "1",
                "Jane Doe",
                "+27999",
                "4",
                "NULL",
                "127.0.0.1",
                "AA",
                "POINT(1 2)",
                "{\"a\": \"b\\\"c\"}",
                "6C696E65310A6C696E6532097461625C6261636B0D001A",
                "2024-01-01 10:00:00.123456",
                "2024-01-01 10:00:00",
            ]),
            text(&[
                "2",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
                "",
                "2024-01-02 10:00:00.000000",
                "NULL",
            ]),
            text(&[
                "3",
                "1",
                "O'Neil",
                "",
                "4",
                "",
                "NULL",
                "0",
                "NULL",
                "[]",
                "5B72656461637465645D",
                "2024-01-03 10:00:00.000000",
                "NULL",
            ]),
            text(&[
                "4",
                "1",
                "Jane Doe",
                "+27999",
                "4",
                "NULL",
                "127.0.0.1",
                "NULL",
                "NULL",
                "NULL",
                "NULL",
                "2024-01-04 10:00:00.000000",
                "2024-02-01 00:00:00",
            ]),
        ]
    );
    let emails = common::rows(
        &mut conn,
        "SELECT email FROM shop.users WHERE email LIKE 'qa+%@example.com'",
    );
    assert_eq!(emails.len(), 4);

    // Views, triggers and routines come after the rows, as with loadDump.
    let view = common::rows(&mut conn, "SELECT COUNT(*) FROM shop.user_emails");
    assert_eq!(view, [text(&["4"])]);
    let triggers = common::rows(
        &mut conn,
        "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = 'shop'",
    );
    assert_eq!(triggers, [text(&["orders_note"])]);
    conn.query_drop("CALL shop.order_count(@n)").unwrap();
    assert_eq!(common::rows(&mut conn, "SELECT @n"), [text(&["2000"])]);

    // A second import needs --flush.
    let err = import::run(&config, &key, &opts(&server, false), &Log::discard())
        .unwrap_err()
        .to_string();
    assert_eq!(err, "schema exists: shop (--flush drops it first)");
    conn.query_drop("INSERT INTO shop.nothing VALUES (1)")
        .unwrap();
    import::run(&config, &key, &opts(&server, true), &Log::discard()).unwrap();
    assert_eq!(
        common::rows(&mut conn, "SELECT COUNT(*) FROM shop.nothing"),
        [text(&["0"])]
    );

    // Everything the ruleset names has to be in the dump: nothing is
    // touched otherwise.
    let bad =
        Config::parse("tables:\n  users:\n    columns:\n      e_mail:\n        Set: x\n").unwrap();
    let err = import::run(&bad, &key, &opts(&server, true), &Log::discard())
        .unwrap_err()
        .to_string();
    assert_eq!(err, "shop.users: no column e_mail");
    assert_eq!(
        common::rows(&mut conn, "SELECT COUNT(*) FROM shop.orders"),
        [text(&["2000"])]
    );
}

#[test]
fn imports_only_the_rows_that_point_at_kept_rows() {
    let Some((server, mut conn)) = common::mysql() else {
        return;
    };
    conn.query_drop("DROP DATABASE IF EXISTS shop_follow")
        .unwrap();
    let config = Config::parse(
        "tables:\n  users:\n    keep: 2\n  orders:\n    follow:\n      user_id: users\n",
    )
    .unwrap();
    import::run(
        &config,
        &common::key(),
        &renamed(&server, false, &[("shop", "shop_follow")]),
        &Log::discard(),
    )
    .unwrap();

    assert_eq!(
        common::rows(
            &mut conn,
            "SELECT GROUP_CONCAT(id ORDER BY id) FROM shop_follow.users"
        ),
        [text(&["3,4"])]
    );
    // Orders go to users 1 to 4 in turn; the foreign key holds.
    assert_eq!(
        common::rows(
            &mut conn,
            "SELECT o.user_id, COUNT(*) FROM shop_follow.orders o \
             JOIN shop_follow.users u ON u.id = o.user_id GROUP BY o.user_id ORDER BY o.user_id",
        ),
        [text(&["3", "7500"]), text(&["4", "7500"])]
    );
    assert_eq!(
        common::rows(&mut conn, "SELECT COUNT(*) FROM shop_follow.orders"),
        [text(&["15000"])]
    );
    conn.query_drop("DROP DATABASE shop_follow").unwrap();
}

#[test]
fn imports_the_rows_kept_rows_point_at() {
    let Some((server, mut conn)) = common::mysql() else {
        return;
    };
    conn.query_drop("DROP DATABASE IF EXISTS shop_also")
        .unwrap();
    // The newest two orders are users 4's and 1's.
    let config = Config::parse(
        "tables:\n  orders:\n    keep: 2\n  users:\n    keep: 1\n    also:\n      orders: user_id\n",
    )
    .unwrap();
    import::run(
        &config,
        &common::key(),
        &renamed(&server, false, &[("shop", "shop_also")]),
        &Log::discard(),
    )
    .unwrap();

    assert_eq!(
        common::rows(
            &mut conn,
            "SELECT GROUP_CONCAT(id ORDER BY id) FROM shop_also.users"
        ),
        [text(&["1,4"])]
    );
    // The foreign key, added once the rows are in, holds.
    assert_eq!(
        common::rows(
            &mut conn,
            "SELECT o.id, u.id FROM shop_also.orders o \
             JOIN shop_also.users u ON u.id = o.user_id ORDER BY o.id",
        ),
        [text(&["29999", "4"]), text(&["30000", "1"])]
    );
    conn.query_drop("DROP DATABASE shop_also").unwrap();
}

#[test]
fn a_ruleset_that_breaks_a_unique_key_stops_the_import() {
    let Some((server, mut conn)) = common::mysql() else {
        return;
    };
    conn.query_drop("DROP DATABASE IF EXISTS shop_unique")
        .unwrap();
    let config = Config::parse(
        "tables:\n  users:\n    columns:\n      email:\n        Set: same@example.com\n",
    )
    .unwrap();
    let err = import::run(
        &config,
        &common::key(),
        &renamed(&server, false, &[("shop", "shop_unique")]),
        &Log::discard(),
    )
    .unwrap_err();
    let err = format!("{err:#}");
    assert!(
        err.starts_with("shop_unique.users: adding indexes: "),
        "{err}"
    );
    assert!(err.contains("Duplicate entry 'same@example.com'"), "{err}");
    conn.query_drop("DROP DATABASE shop_unique").unwrap();
}

#[test]
fn imports_under_another_name() {
    let Some((server, mut conn)) = common::mysql() else {
        return;
    };
    conn.query_drop("DROP DATABASE IF EXISTS shop_copy")
        .unwrap();
    let (config, key) = (common::config(), common::key());
    let copy = [("shop", "shop_copy")];
    import::run(
        &config,
        &key,
        &renamed(&server, false, &copy),
        &Log::discard(),
    )
    .unwrap();

    let counts = common::rows(
        &mut conn,
        "SELECT (SELECT COUNT(*) FROM shop_copy.users), (SELECT COUNT(*) FROM shop_copy.orders), \
         (SELECT COUNT(*) FROM shop_copy.user_emails), \
         (SELECT COUNT(*) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = 'shop_copy')",
    );
    assert_eq!(counts, [text(&["4", "2000", "4", "1"])]);
    // user_count() names its schema in its body: it has to read the copy.
    conn.query_drop(
        "INSERT INTO shop_copy.users (email, created_at) VALUES ('new@example.com', NOW())",
    )
    .unwrap();
    assert_eq!(
        common::rows(&mut conn, "SELECT shop_copy.user_count()"),
        [text(&["5"])]
    );
    conn.query_drop("CALL shop_copy.order_count(@n)").unwrap();
    assert_eq!(common::rows(&mut conn, "SELECT @n"), [text(&["2000"])]);

    // The new name is what exists, and what --flush drops.
    let err = import::run(
        &config,
        &key,
        &renamed(&server, false, &copy),
        &Log::discard(),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(err, "schema exists: shop_copy (--flush drops it first)");
    import::run(
        &config,
        &key,
        &renamed(&server, true, &copy),
        &Log::discard(),
    )
    .unwrap();
    assert_eq!(
        common::rows(&mut conn, "SELECT shop_copy.user_count()"),
        [text(&["4"])]
    );

    for (rename, want) in [
        (
            vec![("shoes", "x")],
            "--rename-schema shoes: no such schema in the dump",
        ),
        (vec![("shop", "")], "--rename-schema shop: needs a new name"),
        (
            vec![("shop", "a ")],
            "--rename-schema shop: a name cannot end with a space",
        ),
        (
            vec![("shop", "a"), ("shop", "b")],
            "--rename-schema shop: given twice",
        ),
    ] {
        let err = import::run(
            &config,
            &key,
            &renamed(&server, true, &rename),
            &Log::discard(),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, want);
    }
    let long = "x".repeat(65);
    let err = import::run(
        &config,
        &key,
        &renamed(&server, true, &[("shop", &long)]),
        &Log::discard(),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(
        err,
        format!("--rename-schema shop: {long} is longer than 64 characters")
    );
    conn.query_drop("DROP DATABASE shop_copy").unwrap();
}
