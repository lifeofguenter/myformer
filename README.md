# myformer

[![ci](https://github.com/lifeofguenter/myformer/actions/workflows/ci.yml/badge.svg)](https://github.com/lifeofguenter/myformer/actions/workflows/ci.yml)
[![Coverage Status](https://coveralls.io/repos/github/lifeofguenter/myformer/badge.svg?branch=main)](https://coveralls.io/github/lifeofguenter/myformer?branch=main)
[![Release](https://img.shields.io/github/v/release/lifeofguenter/myformer)](https://github.com/lifeofguenter/myformer/releases/latest)
[![Rust](https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2Flifeofguenter%2Fmyformer%2Fmain%2Frust-toolchain.toml&query=%24.toolchain.channel&label=rust&logo=rust)](rust-toolchain.toml)
[![License: MIT](https://img.shields.io/github/license/lifeofguenter/myformer)](LICENSE)

Anonymises and cuts MySQL Shell dumps (`util.dumpInstance`, `util.dumpSchemas`,
`util.dumpTables`), so a production backup can go to development and test.

- `transform` writes a new dump that `util.loadDump` loads.
- `import` loads the dump straight into a server, with the same rules applied.

Both work on several of the dump's data files at once (`--threads`, one per
CPU by default) and read each row by row: memory stays flat whatever the size
of the dump.

## Install

```sh
docker pull ghcr.io/lifeofguenter/myformer:1    # amd64 and arm64
```

or a binary from a release, checked against the `.sha256` beside it, or
`cargo build --release`:

| Binary                                         |                           |
| ---------------------------------------------- | ------------------------- |
| `myformer-linux-amd64`, `myformer-linux-arm64` | glibc, built on Debian 13 |
| `myformer-darwin-arm64`                        | macOS on Apple silicon    |
| `myformer-windows-amd64.exe`                   | Windows                   |

macOS refuses an unsigned binary a browser downloaded until
`xattr -d com.apple.quarantine myformer-darwin-arm64`.

## Usage

```sh
myformer transform -c myformer.yml /backups/shop /backups/shop-anon
myformer import -c myformer.yml --host db.dev --user root --flush /backups/shop
myformer import -c myformer.yml --host db.dev --ssl-ca ca.pem \
  --rename-schema shop=shop_staging --flush /backups/shop
```

```sh
docker run --rm -v /backups:/dumps -e MYFORMER_SECRET \
  ghcr.io/lifeofguenter/myformer:1 transform -c shop/myformer.yml shop shop-anon
```

| Environment       |                                                                     |
| ----------------- | ------------------------------------------------------------------- |
| `MYFORMER_SECRET` | Same secret, same replacements on every run. Unset, new ones each run |
| `MYSQL_PWD`       | Server password (`import`)                                          |

`transform` refuses an output directory that exists. It writes nothing when the
ruleset names a table or column the dump does not have.

`import` needs `local_infile=ON` on the server. It refuses a schema that exists;
`--flush` drops the schemas it loads into first. Sessions are set up as
`util.loadDump` sets them up: the dump's time zone and character set, no
foreign key or unique checks.

A table's secondary indexes are built once its rows are in, and foreign keys
are added once every table is, as `util.loadDump` does with
`deferTableIndexes: 'all'`. A table's row count is logged when its indexes are
done. A rule that turns two rows' values of a unique key into one stops the
import at that table with `Duplicate entry`.

`--rename-schema OLD=NEW` loads a schema as NEW; `--flush` then drops NEW, never
OLD. Views, triggers, routines and events that name the schema in front of a
dot (`shop.users`) are rewritten to the new name; names inside strings, as in
dynamic SQL, are not. A table alias or a table named like the schema in front
of a column (`shop.id`) reads the same and is rewritten too.

TLS follows the mysql client's `--ssl-mode`: `PREFERRED` by default,
`VERIFY_IDENTITY` with `--ssl-ca`. `VERIFY_IDENTITY` takes a certificate for the
host signed by `--ssl-ca` or a public CA. There is no `VERIFY_CA`: with public
CAs trusted, a check that skips the host name would accept any server. A Unix
socket carries no TLS.

## Ruleset

```yaml
tables:
  users:                      # or shop.users where two schemas have one
    columns:
      email:
        Email: qa+%s@example.com
      login:
        Ref: email            # the new value of email
      name:
        - Condition:
            Contains: admin
          Set: Admin
        - Set: Jane Doe
      phone:
        Tel: "+27"
      pin:
        RandomInt: 4
      avatar:
        Set: ~                # NULL
  orders:
    keep: 100000
    columns:
      note:
        Set: order note
  order_items:
    follow:
      order_id: orders        # only the items of the orders kept
  products:
    keep: 1000
    also:
      order_items: product_id # and the products of the items kept
```

| Rule                 | New value                                                   |
| -------------------- | ----------------------------------------------------------- |
| `Email: <pattern>`   | `%s` replaced by 16 hex characters                          |
| `Tel: <prefix>`      | The prefix, `999` and 10 digits                             |
| `RandomInt: <n>`     | A number of `n` digits (1 to 18)                            |
| `Set: <value>`       | The value; `~` is NULL                                      |
| `Ref: <column>`      | The new value of another column of the row                  |

A column takes one rule or a list. In a list, the first rule whose `Condition`
matches applies; a rule without one always matches. `Contains` ignores case.

NULL and empty values are kept. `Email`, `Tel` and `RandomInt` replace the same
original value with the same new one everywhere in the dump, so joins on those
columns still match.

`keep: <n>` keeps the `n` rows with the highest primary key: mysqlsh dumps rows
in primary key order. Rows of other tables that point at a dropped row stay,
and their references dangle, unless those tables follow it.

`follow` keeps the rows whose column is NULL or holds the primary key of a row
the other table keeps. That table needs a primary key of one column; without a
`keep` of its own, only the rows that point at none of its rows go. The table
that follows cannot have a `keep` of its own. The kept keys are held in memory,
and every row of the following table is read.

`also` keeps, beside the newest rows, those that a row another table keeps
points at with the column named, one column or a list. The table needs `keep`
and a primary key of one column. The values are held in memory, and the rows
`keep` leaves out are read.

A table's rows are settled before `follow` or `also` reads them, so they
chain: above, the orders kept, then their items, then the items' products.
Tables that wait for each other in a circle are refused.

## Releases

A tag `v1.2.3` is released once CI passes on it: the binaries and their
`.sha256` go to a GitHub release, and the image, for amd64 and arm64, is tagged
`1.2.3`, `1` and `latest`.
`myformer version` names the release; a build outside one says `dev`.

## Development

```sh
make test       # starts the test MySQL (docker-compose.test.yml) first
make e2e        # util.loadDump of a transformed dump matches `import`
make coverage   # needs cargo-llvm-cov and cargo-nextest
make test-down
make fixture    # rebuilds tests/fixtures/dump from tests/fixtures/schema.sql
make certs      # rebuilds the test MySQL's certificates in tests/fixtures/tls
```
