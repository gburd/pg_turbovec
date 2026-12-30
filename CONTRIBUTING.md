# Contributing to pg_turbovec

Thanks for your interest in `pg_turbovec`.  Every patch helps.

## Development setup

You need Rust 1.96 or later and `cargo-pgrx` 0.19.4 exactly: cargo-pgrx refuses
to build a crate that pins another pgrx version.  `scripts/drift-check.sh`
compares both numbers with `Cargo.toml`.  The apt package list is the
"install build deps" step of `.github/workflows/test.yml`; on NixOS, see
[`docs/BUILDING.md`](docs/BUILDING.md).

```bash
# One-time.  The download builds a private PostgreSQL 16 under ~/.pgrx.
cargo install --locked cargo-pgrx --version 0.19.4
cargo pgrx init --pg16 download
bash scripts/install-hooks.sh  # fmt, drift-check and compile checks on push

# Build, install into that PostgreSQL, and open psql on it:
cargo pgrx run pg16
```

```sql
CREATE EXTENSION pg_turbovec;
SELECT '[1, 2, 3]'::turbovec.vector OPERATOR(turbovec.<=>) '[3, 2, 1]'::turbovec.vector;
```

pg16 is the default feature; for another major, pass
`--no-default-features --features pg<N>`.

## Testing

```bash
cargo pgrx test pg16          # unit tests and #[pg_test]s in a temporary cluster
bash scripts/drift-check.sh   # documents, versions and scripts against the code

# End-to-end: commits, concurrent sessions, crashes, upgrades.
PGC=$(cargo pgrx info pg-config pg16)
cargo pgrx install --pg-config "$PGC" --no-default-features --features pg16
bash tests/e2e/run.sh "$PGC"
```

[`docs/TESTING.md`](docs/TESTING.md) says which kind of test can see which kind
of bug.  CI also runs `cargo fmt --all -- --check`, the clippy command in
`.github/workflows/test.yml`, shellcheck, and `cargo deny check`.

A change to the SQL surface needs a `sql/pg_turbovec--<from>--<to>.sql` upgrade
script that produces what a fresh install has; `tests/e2e/13_upgrade.sh`
compares the two.  A change to anything that writes the index needs the tests
described in [`AGENTS.md`](AGENTS.md) § "Versioning policy".

## Commit style

- Imperative subject ≤ 72 chars.
- Body explains *what* and *why*, not *how*.

## Coding conventions

- All `#[pg_extern]` functions are `immutable, parallel_safe` unless
  there is a documented reason to be otherwise.
- Distance accumulators are `f64`; outputs match pgvector's choice
  of `double precision` for distances and `f32` for elements of a
  `vector`.
- Errors that should bubble to the SQL caller use `pgrx::error!`.
- Dimension mismatches raise; never silently truncate.

## License

By contributing you agree your work is offered under the project's
Apache-2.0 license.
