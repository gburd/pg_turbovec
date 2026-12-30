# CI

## Where it runs

| Forge | Workflow | Runs |
|---|---|---|
| GitHub mirror (`gburd/pg_turbovec`) | `.github/workflows/test.yml` | everything below, on pushes to `main`, pull requests, and by hand |
| GitHub mirror | `.github/workflows/pgxn-release.yml` | the PGXN upload, on a `v*` tag |
| Codeberg (`gregburd/pg_turbovec`) | `.forgejo/workflows/test.yml` | drift-check and shellcheck |
| Codeberg | `.forgejo/workflows/release.yml` | the Codeberg release and the announcement, on a `v*` tag |

Codeberg's hosted runners stop a job after at most 10 minutes
(`codeberg-tiny` 2, `codeberg-small` 5, `codeberg-medium` 10), and one
`cargo pgrx test` leg takes 7 to 15, so the matrix runs only on GitHub.
`runs-on` must name one of those labels: a job with any other label waits
forever.  The Codeberg release job needs a self-hosted runner, which has no
cap; `scripts/install-forgejo-runner.sh` registers one.

## Jobs in `.github/workflows/test.yml`

- `drift-check`: `scripts/drift-check.sh`, then shellcheck over every script.
- `fmt-check`: `cargo fmt --all -- --check`.
- `cargo-deny`: advisories, licenses and sources of every crate in
  `Cargo.lock`, configured by `deny.toml`.
- `test`: `cargo pgrx test` and `tests/e2e/run.sh` on x86-64 for PostgreSQL 13
  to 19, and on aarch64 (`ubuntu-24.04-arm`) for 16.  One more pg16 leg runs
  `cargo pgrx test` with the classic kernel.  The x86-64 pg16 leg also runs
  clippy.

The clippy step denies rustc's warnings and the `correctness` and `suspicious`
lint groups.  About 370 style and pedantic findings predate it, so those groups
are off.

## A release needs a green run

Both release workflows call `ci/require-green.sh`, which waits up to 90 minutes
for `test.yml` to pass on the tagged commit and fails if it did not.  Pushing
the commit to `main` starts that run.  For a tag on another branch, start it
yourself:

```bash
gh workflow run test.yml --ref <branch or tag>
```

A pull-request run does not count, because it tests a merge with `main`.

## Which kernels the legs test

turbovec chooses its scoring kernel at run time from the CPU's features.  The
4-bit scores of the vector-major kernel (AVX-512 VBMI and VNNI) and the classic
one differ enough to flip a near-tie, so a suite can pass on one and fail on the
other.  That happened with 2.0.0.  The `classic` leg sets
`TURBOVEC_NO_VECTOR_MAJOR=1`, which forces the classic kernel on any CPU.  The
`native` legs use what the runner has, which varies between runs: the step "CPU
features turbovec dispatches on" prints it.  AVX-512 coverage is therefore not
guaranteed on every run.

The aarch64 leg covers the NEON and dotprod kernels and the bit-plane layout.

No leg reaches the pre-AVX2 scalar fallback: every x86-64 runner has AVX2,
turbovec's switch for it is `pub(crate)`, and `-C target-feature=-avx2` changes
only what the compiler emits.  turbovec's own
`x86_scalar_fallback_tests::scalar_fallback_matches_simd_topk` covers it.
Before tagging a release that moves the turbovec revision, run the suite on a
pre-AVX2 host or under `qemu-x86_64 -cpu Nehalem`.  See
[`TESTING.md`](TESTING.md).

## Common failures

| Symptom | Cause | Fix |
|---|---|---|
| `cargo pgrx` reports a version mismatch | cargo-pgrx differs from the pgrx version in `Cargo.toml` | Install the version in [`CONTRIBUTING.md`](../CONTRIBUTING.md) |
| `cargo pgrx init` fails on a missing library | PostgreSQL's build needs another package | Add the `lib*-dev` package to the "install build deps" step |
| `cargo-deny` fails with no change to the repository | A new advisory | `cargo update -p <crate>`; if there is no fixed version, an `ignore` entry with a reason in `deny.toml` |
| A test fails on one runner and passes on the next | The runners' CPUs differ | Compare the CPU feature lines; repeat with `TURBOVEC_NO_VECTOR_MAJOR=1` |
| A Codeberg job stays in `waiting` | No runner has its label | Use a `codeberg-*` label or register a runner |
