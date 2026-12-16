# SQLx SQLite driver

This directory contains the source, normalized Cargo manifest and licenses from
[sqlx-sqlite 0.9.1](https://crates.io/crates/sqlx-sqlite/0.9.1), upstream commit
`30f4eae0793ecaafbf6808623c84ff57e8001222`.

The manifest raises the exclusive upper bound on
`libsqlite3-sys` from 0.41.0 to 0.42.0. Cargo requires this driver and sqlez to
link the same SQLite library. Remove this directory and the workspace patch
when a compatible SQLx release accepts 0.41. Trailing spaces in three doc comments were trimmed.
