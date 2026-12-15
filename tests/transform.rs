//! `transform` on the fixture dump: what the new dump holds, file by file.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use myformer::codec::{self, Compression};
use myformer::dump::Dump;
use myformer::transform::{self, Options};
use myformer::{Config, Log, tsv};
use serde_json::Value;

fn run(config: &Config, out: &Path) -> anyhow::Result<()> {
    transform::run(
        config,
        &common::key(),
        &Options {
            dump: common::fixture("dump"),
            out: out.to_path_buf(),
            threads: 3,
            zstd_level: 3,
        },
        &Log::discard(),
    )
}

fn rows(dir: &Path, name: &str) -> Vec<String> {
    let mut r = codec::reader(&dir.join(name), Compression::Zstd).unwrap();
    let mut out = Vec::new();
    tsv::for_each_line(&mut r, |l| {
        out.push(String::from_utf8(l.to_vec()).unwrap());
        Ok(())
    })
    .unwrap();
    out
}

fn files(dir: &Path) -> BTreeSet<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

#[test]
fn writes_a_dump_with_the_rules_applied() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("out");
    run(&common::config(), &out).unwrap();
    let src = common::fixture("dump");

    // It is a dump in its own right.
    let dump = Dump::open(&out).unwrap();
    assert_eq!(dump.tables.len(), 5);

    // Orders: the newest 2000, in order, in two renumbered chunks.
    let orders: Vec<String> = ["shop@orders@0.tsv.zst", "shop@orders@@1.tsv.zst"]
        .iter()
        .flat_map(|f| rows(&out, f))
        .collect();
    assert_eq!(orders.len(), 2000);
    let ids: Vec<u64> = orders
        .iter()
        .map(|r| r.split('\t').next().unwrap().parse().unwrap())
        .collect();
    assert_eq!(ids, (28001..=30000).collect::<Vec<_>>());
    assert!(
        orders
            .iter()
            .all(|r| r.split('\t').nth(2) == Some("order note"))
    );
    assert!(!files(&out).iter().any(|f| f.starts_with("shop@orders@2")));

    // Events: the newest 3, across partitions; the emptied one keeps a file.
    assert!(rows(&out, "shop@events@p0@@0.tsv.zst").is_empty());
    assert_eq!(
        rows(&out, "shop@events@p1@@0.tsv.zst"),
        ["150\te150@example.com"]
    );
    assert_eq!(rows(&out, "shop@events@p2@@0.tsv.zst").len(), 2);

    // Users: rewritten; NULL and empty values stay.
    let users = rows(&out, "shop@users@@0.tsv.zst");
    let f: Vec<Vec<&str>> = users.iter().map(|r| r.split('\t').collect()).collect();
    assert!(f[0][1].starts_with("qa+") && f[0][1].ends_with("@example.com"));
    assert_eq!(f[0][2], f[0][1], "login follows email");
    assert_eq!(f[1][2], "\\N", "a NULL login stays NULL");
    assert_eq!(f[2][3], "O'Neil");
    assert_eq!(f[0][3], "Jane Doe");
    assert!(f[0][4].starts_with("+27999"));
    assert_eq!(f[2][4], "", "an empty phone stays empty");
    assert_eq!(f[0][6], "line1\\nline2\\ttab\\\\back\\r\\0\\Z", "untouched");
    assert_eq!(f[2][6], "[redacted]");
    assert_eq!(f[0][7], "\\N");
    assert_eq!(f[0][8], "MTI3LjAuMC4x");
    assert_eq!(f[1][13], "2024-01-02 10:00:00.000000");

    // Tables nothing applies to are copied byte for byte.
    for name in [
        "shop@odd%20name@@0.tsv.zst",
        "shop@odd%20name@@0.tsv.zst.idx",
        "shop.sql",
        "shop@users.json",
    ] {
        assert_eq!(
            fs::read(out.join(name)).unwrap(),
            fs::read(src.join(name)).unwrap(),
            "{name}"
        );
    }

    // @.done.json: counts and sizes of what was written, one entry per file.
    let done: Value = serde_json::from_slice(&fs::read(out.join("@.done.json")).unwrap()).unwrap();
    let table_rows = &done["tableRows"]["shop"];
    assert_eq!(table_rows["orders"], 2000);
    assert_eq!(table_rows["events"], 3);
    assert_eq!(table_rows["users"], 4);
    assert_eq!(table_rows["odd name"], 2);
    let chunks = done["chunkFileBytes"].as_object().unwrap();
    let data_files: BTreeSet<String> = files(&out)
        .into_iter()
        .filter(|f| f.ends_with(".tsv.zst"))
        .collect();
    assert_eq!(chunks.keys().cloned().collect::<BTreeSet<_>>(), data_files);
    let mut total = 0;
    for (name, bytes) in chunks {
        let mut r = codec::reader(&out.join(name), Compression::Zstd).unwrap();
        let (_, size) = tsv::count_lines(&mut r).unwrap();
        assert_eq!(bytes.as_u64(), Some(size), "{name}");
        let idx = fs::read(out.join(format!("{name}.idx"))).unwrap();
        let last = u64::from_be_bytes(idx[idx.len() - 8..].try_into().unwrap());
        assert_eq!(last, size, "{name}.idx");
        total += size;
    }
    assert_eq!(done["dataBytes"].as_u64(), Some(total));
    let table_bytes: u64 = done["tableDataBytes"]["shop"]
        .as_object()
        .unwrap()
        .values()
        .map(|v| v.as_u64().unwrap())
        .sum();
    assert_eq!(table_bytes, total);
}

#[test]
fn follow_keeps_the_rows_that_point_at_kept_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("out");
    let config = Config::parse(
        "tables:\n  users:\n    keep: 2\n  orders:\n    follow:\n      user_id: users\n",
    )
    .unwrap();
    run(&config, &out).unwrap();

    let dump = Dump::open(&out).unwrap();
    let orders = dump.tables.iter().find(|t| t.name == "orders").unwrap();
    assert_eq!(
        orders.parts[0].files.len(),
        20,
        "every chunk keeps its file"
    );
    let kept: Vec<String> = orders.parts[0]
        .files
        .iter()
        .flat_map(|f| rows(&out, f))
        .collect();
    assert_eq!(kept.len(), 15000);
    assert!(
        kept.iter()
            .all(|r| matches!(r.split('\t').nth(1), Some("3" | "4")))
    );
    let users: Vec<String> = rows(&out, "shop@users@@0.tsv.zst")
        .iter()
        .map(|r| r.split('\t').next().unwrap().to_string())
        .collect();
    assert_eq!(users, ["3", "4"]);

    let done: Value = serde_json::from_slice(&fs::read(out.join("@.done.json")).unwrap()).unwrap();
    assert_eq!(done["tableRows"]["shop"]["orders"], 15000);
    assert_eq!(done["tableRows"]["shop"]["users"], 2);
}

#[test]
fn also_keeps_the_rows_kept_rows_point_at() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("out");
    // users keeps 4, and events' 1 and 2; orders follow all three.
    let config = Config::parse(
        "tables:\n  events:\n    keep: 5\n  users:\n    keep: 1\n    also:\n      events: id\n  orders:\n    follow:\n      user_id: users\n",
    )
    .unwrap();
    run(&config, &out).unwrap();

    let users: Vec<String> = rows(&out, "shop@users@@0.tsv.zst")
        .iter()
        .map(|r| r.split('\t').next().unwrap().to_string())
        .collect();
    assert_eq!(users, ["1", "2", "4"]);
    let dump = Dump::open(&out).unwrap();
    let orders = dump.tables.iter().find(|t| t.name == "orders").unwrap();
    let kept: Vec<String> = orders.parts[0]
        .files
        .iter()
        .flat_map(|f| rows(&out, f))
        .collect();
    assert_eq!(kept.len(), 22500);
    assert!(
        kept.iter()
            .all(|r| matches!(r.split('\t').nth(1), Some("1" | "2" | "4")))
    );

    let done: Value = serde_json::from_slice(&fs::read(out.join("@.done.json")).unwrap()).unwrap();
    assert_eq!(done["tableRows"]["shop"]["users"], 3);
    assert_eq!(done["tableRows"]["shop"]["orders"], 22500);
}

#[test]
fn the_same_key_gives_the_same_dump() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    run(&common::config(), &a).unwrap();
    run(&common::config(), &b).unwrap();
    for name in files(&a) {
        if name == "@.done.json" {
            continue;
        }
        assert_eq!(
            fs::read(a.join(&name)).unwrap(),
            fs::read(b.join(&name)).unwrap(),
            "{name}"
        );
    }
}

#[test]
fn refuses_to_overwrite_or_to_guess() {
    let tmp = tempfile::tempdir().unwrap();
    let err = run(&common::config(), tmp.path()).unwrap_err().to_string();
    assert!(err.starts_with("output exists"), "{err}");

    let out = tmp.path().join("out");
    let config = Config::parse(
        "tables:\n  users:\n    columns:\n      mail:\n        Set: x\n  shop.gone:\n    keep: 1\n",
    )
    .unwrap();
    let err = run(&config, &out).unwrap_err().to_string();
    assert_eq!(
        err,
        "shop.users: no column mail\nshop.gone: no such table in the dump"
    );
    assert!(!out.exists(), "nothing is written");
}

#[test]
fn checksums_are_turned_off() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    for name in files(&common::fixture("dump")) {
        fs::copy(common::fixture("dump").join(&name), src.join(&name)).unwrap();
    }
    let mut meta: Value = serde_json::from_slice(&fs::read(src.join("@.json")).unwrap()).unwrap();
    meta["checksum"] = Value::Bool(true);
    fs::write(src.join("@.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
    fs::write(src.join("@.checksums.json"), "{}").unwrap();

    let out = tmp.path().join("out");
    transform::run(
        &common::config(),
        &common::key(),
        &Options {
            dump: src,
            out: out.clone(),
            threads: 1,
            zstd_level: 1,
        },
        &Log::discard(),
    )
    .unwrap();
    let meta: Value = serde_json::from_slice(&fs::read(out.join("@.json")).unwrap()).unwrap();
    assert_eq!(meta["checksum"], Value::Bool(false));
    assert!(!out.join("@.checksums.json").exists());
}
