//! What the integration tests share: the fixture dump and ruleset, and where
//! the test MySQL is.
//!
//! A MySQL that is not running skips the test that needs it, naming the
//! command that starts it. With `MYFORMER_TEST_STRICT=1` (the coverage run,
//! and so CI) the skip is a failure instead.

#![allow(dead_code)]

use std::path::PathBuf;

use myformer::server::{Server, Tls};
use myformer::{Config, Key};
use mysql::Conn;
use mysql::prelude::Queryable;

pub fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

pub fn config() -> Config {
    Config::load(&fixture("myformer.yml")).expect("fixture ruleset")
}

pub fn key() -> Key {
    Key::from_secret(b"tests")
}

pub fn strict() -> bool {
    std::env::var("MYFORMER_TEST_STRICT").is_ok_and(|v| v == "1")
}

/// Skips (returns `None`) or, in strict mode, fails.
pub fn unavailable<T>(what: &str, start: &str) -> Option<T> {
    if strict() {
        panic!("{what} is not available; start it with `{start}`");
    }
    // Straight to stderr: the test harness captures eprintln! and drops it
    // for a test that passes, which a skipped one does.
    let _ = std::io::Write::write_all(
        &mut std::io::stderr(),
        format!("skipped: {what} is not available; start it with `{start}`\n").as_bytes(),
    );
    None
}

/// The test MySQL, as root, where it answers.
pub fn mysql() -> Option<(Server, Conn)> {
    let addr =
        std::env::var("MYFORMER_TEST_MYSQL_ADDR").unwrap_or_else(|_| "127.0.0.1:13306".to_string());
    let (host, port) = addr.rsplit_once(':').expect("host:port");
    let server = Server {
        host: host.to_string(),
        port: port.parse().expect("port"),
        socket: None,
        user: "root".to_string(),
        password: Some(
            std::env::var("MYFORMER_TEST_MYSQL_PASSWORD").unwrap_or_else(|_| "root".to_string()),
        ),
        tls: Tls::default(),
    };
    match server.connect() {
        Ok(conn) => Some((server, conn)),
        Err(_) => unavailable(&format!("MySQL at {addr}"), "make test-up"),
    }
}

/// One of the test MySQL's certificates and keys (tests/fixtures/tls).
pub fn tls(name: &str) -> PathBuf {
    fixture("tls").join(name)
}

/// Every row of a query, as text, in a stable order.
pub fn rows(conn: &mut Conn, sql: &str) -> Vec<Vec<Option<String>>> {
    conn.query_map(sql, |row: mysql::Row| {
        (0..row.len())
            .map(|i| row.get::<Option<String>, _>(i).expect("text"))
            .collect()
    })
    .expect(sql)
}
