#!/usr/bin/env bash
# scripts/drift-check.sh — automated docs-drift audit
#
# Mirror of the .pi/skills/drift-check/SKILL.md checklist as a
# script that exits non-zero on drift. Invoked from CI and from
# the `pre-push` git hook (see scripts/install-hooks.sh) so we
# never tag a release with documentation that lies about the
# code.
#
# Exit codes:
#   0 = clean
#   1 = drift detected (printed to stdout)
#   2 = setup error (couldn't read a required file)

set -uo pipefail
cd "$(dirname "$0")/.." || exit 2

drift=0
say() { printf '%s\n' "$*"; }
fail() { say "DRIFT: $*"; drift=1; }

# ----------------------------------------------------------------------
# 1. Version numbers consistent across Cargo.toml, control file,
#    CHANGELOG, and the latest tag.
# ----------------------------------------------------------------------

cargo_ver=$(grep -oE '^version = "[^"]+"' Cargo.toml | head -1 | cut -d'"' -f2)
ctrl_ver=$(grep -oE "default_version = '[^']+'" pg_turbovec.control | cut -d"'" -f2)
chlog_ver=$(grep -oE '^## \[[0-9]+\.[0-9]+\.[0-9]+[^]]*\]' CHANGELOG.md | head -1 | tr -d '[]## ')
tag_ver=$(git tag --list 'v*' --sort=-creatordate | head -1 | sed 's/^v//')

[ "$cargo_ver" = "$ctrl_ver" ] || fail "Cargo.toml ($cargo_ver) ≠ pg_turbovec.control ($ctrl_ver)"
[ "$cargo_ver" = "$chlog_ver" ] || fail "Cargo.toml ($cargo_ver) ≠ CHANGELOG.md top entry ($chlog_ver)"
# flake.nix carries its own package version (the Nix derivation name); v2.14.0
# shipped with it still at 2.13.0 because nothing checked it.
if [ -f flake.nix ]; then
    flake_ver=$(grep -A2 'pname = "pg_turbovec"' flake.nix | grep -oE 'version = "[^"]+"' | head -1 | cut -d'"' -f2)
    [ "$cargo_ver" = "$flake_ver" ] || fail "Cargo.toml ($cargo_ver) ≠ flake.nix pg_turbovec version ($flake_ver)"
fi

# Tag drift is informational, not failure: a freshly-bumped Cargo.toml
# may legitimately precede the tag for that version.
if [ "$cargo_ver" != "$tag_ver" ]; then
    say "INFO: Cargo.toml=$cargo_ver, latest tag=$tag_ver (release pending?)"
fi

# ----------------------------------------------------------------------
# 1b. Cargo.lock must pin the SAME turbovec fork rev as Cargo.toml.
#     v2.16.0 tagged a stale lock (Cargo.toml at carry #8 662084c, but
#     Cargo.lock still at 1202a9e), so `cargo build --locked` and Nix
#     cargoLock builds could not build the release (field report
#     2026-11-14). A rev mismatch here is caught WITHOUT invoking cargo:
#     the lock rev must appear verbatim in Cargo.toml.
# ----------------------------------------------------------------------
toml_tv_rev=$(grep -oE 'gburd/turbovec\.git", rev = "[0-9a-f]+"' Cargo.toml \
              | grep -oE '[0-9a-f]{7,40}' | head -1)
lock_tv_rev=$(grep -oE 'gburd/turbovec\.git\?rev=[0-9a-f]+' Cargo.lock \
              | grep -oE '[0-9a-f]{7,40}' | head -1)
if [ -n "$toml_tv_rev" ] && [ -n "$lock_tv_rev" ] && [ "$toml_tv_rev" != "$lock_tv_rev" ]; then
    fail "Cargo.toml pins turbovec rev $toml_tv_rev but Cargo.lock pins $lock_tv_rev. Run 'cargo update -p turbovec' at the release commit and commit Cargo.lock, or 'cargo build --locked' will fail (stale-lock class, v2.16.0 field report)."
fi

# ----------------------------------------------------------------------
# 2. PG version matrix consistent across Cargo features, docs,
#    and CI workflows.
# ----------------------------------------------------------------------

cargo_pgs=$(grep -E '^pg[0-9]+ = ' Cargo.toml | grep -oE 'pg[0-9]+' | sort | tr '\n' ' ')
docs_pgs=$(grep -oE '^\| [0-9]+\.' docs/PG_VERSION_SUPPORT.md | grep -oE '[0-9]+' | sort | sed 's/^/pg/' | tr '\n' ' ')

cargo_pg_set=$(echo "$cargo_pgs" | tr ' ' '\n' | sort -u | grep -v '^$' | tr '\n' ' ' | sed 's/ $//')
docs_pg_set=$(echo "$docs_pgs" | tr ' ' '\n' | sort -u | grep -v '^$' | tr '\n' ' ' | sed 's/ $//')
[ "$cargo_pg_set" = "$docs_pg_set" ] || fail "Cargo.toml PG features ($cargo_pg_set) ≠ docs/PG_VERSION_SUPPORT.md ($docs_pg_set)"

# CI matrices must match Cargo.toml IF a matrix is present. The
# Codeberg workflow (.forgejo/workflows/test.yml) intentionally
# carries only drift-check because Codeberg's hosted runners have
# a 10-minute job cap that cargo pgrx test can't fit; the full
# matrix lives only on .github/. Skip the matrix check for any
# workflow that doesn't declare one.
for ci in .forgejo/workflows/test.yml .github/workflows/test.yml; do
    [ -f "$ci" ] || continue
    grep -q 'pg: \[' "$ci" || continue
    ci_pgs=$(grep -oE 'pg: \[[^]]+\]' "$ci" | head -1 | grep -oE '[0-9]+' | sort | sed 's/^/pg/' | tr '\n' ' ' | sed 's/ $//')
    [ "$ci_pgs" = "$cargo_pg_set" ] || fail "$ci matrix ($ci_pgs) ≠ Cargo.toml ($cargo_pg_set)"
done

# ----------------------------------------------------------------------
# 3. Documented test counts must agree with each other.
# ----------------------------------------------------------------------

# "<passed> / <ignored>" per major in docs/PG_VERSION_SUPPORT.md.  One test
# exists only on PostgreSQL 18 and later (disabled plan nodes), so there are
# two groups; AGENTS.md states the lower count.
counts() { grep -E "$1" docs/PG_VERSION_SUPPORT.md | grep -oE '[0-9]+ passed / [0-9]+ ignored' | sort -u; }
lo=$(counts '^\| 1[3-7]\.')
hi=$(counts '^\| (1[89]|[2-9][0-9])\.')
agents=$(grep -oE 'current count: [0-9]+ passed' AGENTS.md | grep -oE '[0-9]+ passed')
if [ "$(printf '%s\n' "$lo" | wc -l)" != 1 ] || [ "$(printf '%s\n' "$hi" | wc -l)" != 1 ]; then
    fail "docs/PG_VERSION_SUPPORT.md test counts differ within a group: PG 13-17 [$(echo "$lo" | paste -sd ';')], PG 18+ [$(echo "$hi" | paste -sd ';')]"
elif ! grep -qE "^The test count \(\*\*$lo\*\*" docs/PG_VERSION_SUPPORT.md; then
    fail "docs/PG_VERSION_SUPPORT.md: the prose above the table does not say \"$lo\""
elif [ "$agents" != "${lo% / *}" ]; then
    fail "AGENTS.md says \"$agents\", docs/PG_VERSION_SUPPORT.md \"$lo\""
fi

# ----------------------------------------------------------------------
# 4. Bench results that docs refer to must exist on disk.
# ----------------------------------------------------------------------

# A path with a wildcard or placeholder names a family of files: skip it.
while IFS=: read -r doc ref; do
    ref=${ref%.}
    case "$ref" in *[*{}\<\>]* | *_) continue ;; esac
    [ -e "$ref" ] || fail "$doc refers to $ref, which does not exist"
done < <(grep -roE 'benches/results/[][a-zA-Z0-9_./*{},<>-]+' docs README.md CHANGELOG.md | sort -u)

# ----------------------------------------------------------------------
# 5. Relative markdown links must resolve from the file that has them.
# ----------------------------------------------------------------------

while IFS=: read -r doc link; do
    link=${link#](}; link=${link%)}; link=${link%%#*}
    case "$link" in '' | http://* | https://* | mailto:*) continue ;; esac
    [ -e "$(dirname "$doc")/$link" ] || fail "$doc: broken link target: $link"
done < <(grep -roE '\]\([^) ]+\)' docs README.md CHANGELOG.md CONTRIBUTING.md RELEASING.md AGENTS.md | sort -u)

# ----------------------------------------------------------------------
# 6. Toolchain versions must match Cargo.toml wherever they are stated.
#     cargo-pgrx refuses to build a crate that pins another pgrx version,
#     so a stale number breaks the first command a contributor runs.
# ----------------------------------------------------------------------

pgrx_ver=$(sed -n 's/^pgrx = "=\([0-9.]*\)".*/\1/p' Cargo.toml)
rust_ver=$(sed -n 's/^rust-version = "\([0-9]*\.[0-9]*\).*/\1/p' Cargo.toml)
grep -q "^pgrx-tests = \"=$pgrx_ver\"" Cargo.toml || fail "Cargo.toml: pgrx-tests is not pinned to =$pgrx_ver like pgrx"
stated() { # stated <file> <regex ending in the version>: every version it gives
    tr '\n' ' ' < "$1" | grep -oiE "$2" | grep -oE '[0-9]+(\.[0-9]+)+$' | sort -u
}
for f in CONTRIBUTING.md README.md docs/BUILDING.md docs/CI.md docs/PRODUCTION.md docs/ARCHITECTURE.md \
         flake.nix .github/workflows/*.yml .forgejo/workflows/*.yml; do
    for v in $(stated "$f" '\bpgrx\b[^0-9]{0,40}[0-9]+\.[0-9]+\.[0-9]+'); do
        [ "$v" = "$pgrx_ver" ] || fail "$f states pgrx $v; Cargo.toml pins $pgrx_ver"
    done
    for v in $(stated "$f" '\b(rust|toolchain)\b[^0-9]{0,30}1\.[0-9]+'); do
        [ "$v" = "$rust_ver" ] || fail "$f states Rust $v; Cargo.toml requires $rust_ver"
    done
done
[ -n "$(stated CONTRIBUTING.md '\bpgrx\b[^0-9]{0,40}[0-9]+\.[0-9]+\.[0-9]+')" ] || fail "CONTRIBUTING.md states no cargo-pgrx version"
[ -n "$(stated CONTRIBUTING.md '\brust\b[^0-9]{0,30}1\.[0-9]+')" ] || fail "CONTRIBUTING.md states no Rust version"

# ----------------------------------------------------------------------
# 7. Wire-format VERSION constant: must not change in patch releases.
# ----------------------------------------------------------------------
#
# Patch releases (X.Y.Z → X.Y.Z+1) are forbidden from changing the
# on-disk index format. The single source of truth is the `VERSION`
# constant in `src/index/page.rs`. This check compares the working
# tree's VERSION against the most recent tag's VERSION and fails if:
#
#   - The working-tree Cargo.toml is at the same X.Y as the latest
#     tag (i.e. you're shipping a patch on the current minor line),
#   - AND the VERSION constant differs between the working tree and
#     the tag.
#
# Out-of-tree work (between tags) is allowed to bump freely; the
# gate is on the version-bump-vs-VERSION-bump alignment.

last_tag=$(git tag --list 'v*' --sort=-creatordate | head -1)
if [ -n "$last_tag" ]; then
    last_tag_xy=$(printf '%s' "$last_tag" | sed 's/^v//; s/\([0-9]\+\)\.\([0-9]\+\)\..*/\1.\2/')
    cargo_xy=$(printf '%s' "$cargo_ver" | sed 's/\([0-9]\+\)\.\([0-9]\+\)\..*/\1.\2/')
    if [ "$last_tag_xy" = "$cargo_xy" ]; then
        # Same minor line. VERSION must not have moved.
        wt_version=$(grep -E '^pub const VERSION: u8 = ' src/index/page.rs \
                     | sed -E 's/.*= +([0-9]+).*/\1/' | head -1)
        tag_version=$(git show "$last_tag:src/index/page.rs" 2>/dev/null \
                      | grep -E '^pub const VERSION: u8 = ' \
                      | sed -E 's/.*= +([0-9]+).*/\1/' | head -1)
        if [ -n "$wt_version" ] && [ -n "$tag_version" ] \
           && [ "$wt_version" != "$tag_version" ]; then
            fail "src/index/page.rs::VERSION ($wt_version) differs from last tag $last_tag ($tag_version), but Cargo.toml is on the same X.Y line ($cargo_xy). Patch releases must not change the on-disk format. See docs/UPGRADING.md."
        fi
    fi
fi

# ----------------------------------------------------------------------
# 8. Scoreboard cells in docs/PARITY_GAPS.md must not say TBD or claim
#    a regression without a phase qualifier explaining when it shipped.
# ----------------------------------------------------------------------
#
# History: v1.0.x → v1.1.0 (Phase K) shipped the 3000× INSERT speedup,
# but the PARITY_GAPS row stayed "~200 ms / we lose 400×" through
# three minor versions because no one re-read the table. Phase J
# measured Recall@10 = 1.000 on dbpedia-1M but the row stayed "TBD"
# the same way. This check fires when:
#
#   - Any cell in the scoreboard contains "TBD".
#   - A cell says "we lose <N>x" without a same-row "post-Phase-X"
#     or "shipped in v" qualifier (i.e. a regression that hasn't
#     been re-evaluated since shipping the fix).

if [ -f docs/PARITY_GAPS.md ]; then
    # Find the scoreboard table. Awk's range pattern is finicky when
    # the end regex could match the start line; gate the start with
    # a flag so we only enter the range AFTER the header line.
    scoreboard=$(awk '
        /^## Performance gaps/ { in_section = 1; next }
        /^## / && in_section   { exit }
        in_section             { print }
    ' docs/PARITY_GAPS.md | grep -E '^\| ' | head -20)
    while IFS= read -r row; do
        # TBD in any cell.
        if printf '%s' "$row" | grep -qE '\bTBD\b'; then
            fail "docs/PARITY_GAPS.md scoreboard contains TBD: $(printf '%s' "$row" | head -c 120)"
        fi
        # "we lose Nx" claim without a Phase / shipped-in-v qualifier.
        if printf '%s' "$row" | grep -qE 'we lose [~]?[0-9]+(x|×)'; then
            if ! printf '%s' "$row" | grep -qE 'Phase [A-Z]|shipped in v|post-Phase|v1\.[0-9]'; then
                fail "docs/PARITY_GAPS.md scoreboard claims a regression without a phase qualifier; either fix the regression and re-measure, or annotate the row with the in-flight fix: $(printf '%s' "$row" | head -c 120)"
            fi
        fi
    done <<<"$scoreboard"
fi

# ----------------------------------------------------------------------
# 9. Migration files vs documented release history.
# ----------------------------------------------------------------------
#
# Every release that ships a tagged version must have a matching
# migrations/NNN_pg_turbovec_vX.Y.Z.sql file (even if empty), so
# `ALTER EXTENSION pg_turbovec UPDATE TO 'X.Y.Z';` resolves cleanly.
# This check cross-references the migration filenames against the
# 'From' column of the migration matrix in docs/UPGRADING.md.
#
# History: caught at release time twice already — v1.6.0 and v1.7.0
# both had to be re-tagged after the migration file was forgotten.
# Phase Y (v1.7.2) added an in-Rust mirror of this check
# (`migration_files_cover_documented_versions`) so the gate fires
# in `cargo pgrx test` too.

if [ -f docs/UPGRADING.md ] && [ -d migrations ]; then
    # The most recent Cargo.toml version must have a matching
    # migration file. Catches "bumped Cargo.toml + control + tag
    # but forgot the migration file" — the historical bug.
    if ! ls "migrations/"*"_pg_turbovec_v${cargo_ver}.sql" >/dev/null 2>&1; then
        fail "Cargo.toml is at v${cargo_ver} but migrations/ has no matching file. Add migrations/NNN_pg_turbovec_v${cargo_ver}.sql (may be empty / comments-only)."
    fi

    # Migration filenames must be monotonically increasing on the
    # NNN prefix (catches a release engineer who reuses or
    # backdates a sigil).
    prev=0
    for f in migrations/[0-9]*.sql; do
        n=$(basename "$f" | sed -E 's/^0*([0-9]+)_.*/\1/')
        if [ "$n" -le "$prev" ]; then
            fail "migrations/ ordering not monotonic at $f (sigil $n <= prev $prev)."
        fi
        prev=$n
    done

    # The Rust-side `migration_files_cover_documented_versions`
    # #[pg_test] in src/lib.rs holds the authoritative list of
    # release sigils. We mirror just the "latest sigil is
    # documented" gate here so the docs-only side of the contract
    # is enforceable without a running PG cluster. Per-sigil
    # mention coverage in docs/UPGRADING.md isn't checked because
    # the matrix uses `X.Y.x → X.Y.x+1 (patch)` blanket rows for
    # patch-line hops; a pure substring grep would false-fire on
    # those.
    if ! grep -qE "v?${cargo_ver}\\b" docs/UPGRADING.md; then
        fail "docs/UPGRADING.md doesn't mention v${cargo_ver}; add a row to the migration matrix or extend the \"X.Y.x → X.Y.x+1 (patch)\" row to cover it."
    fi
fi

# ----------------------------------------------------------------------
# 10. GUC count: prose that states "N GUCs" must match the registered
#     count. Added 2026-07-10 after an audit found README/ARCHITECTURE
#     claiming "five GUCs" when 18 are registered (and stale GUC
#     tables). The source of truth is the count of
#     `c_str(b"turbovec.` registration calls in src/guc.rs.
# ----------------------------------------------------------------------

if [ -f src/guc.rs ]; then
    guc_count=$(grep -cE 'c_str\(b"turbovec\.' src/guc.rs)
    # Any doc prose of the form "<word-number> GUCs" or "<N> GUCs" must
    # state the right count. We check the common spelled-out mistakes
    # ("five GUCs") and any "<digits> GUCs" that disagrees.
    for f in README.md docs/ARCHITECTURE.md docs/PRODUCTION.md docs/USAGE.md; do
        [ -f "$f" ] || continue
        # spelled-out numbers that are almost certainly stale
        if grep -qiE '\b(three|four|five|six|seven|eight|nine|ten) GUCs\b' "$f"; then
            fail "$f states a spelled-out GUC count; ${guc_count} GUCs are registered in src/guc.rs — write the number (\"${guc_count} GUCs\") or update it."
        fi
        # a numeric "<N> GUCs" that disagrees with the real count
        while read -r n; do
            [ -z "$n" ] && continue
            if [ "$n" != "$guc_count" ]; then
                fail "$f says \"$n GUCs\" but ${guc_count} are registered in src/guc.rs."
            fi
        done < <(grep -oiE '\b[0-9]+ GUCs\b' "$f" | grep -oE '^[0-9]+')
    done
    # The one full table is in docs/PRODUCTION.md; it must list each GUC once.
    # shellcheck disable=SC2016  # the backticks are markdown
    undocumented=$(diff <(grep -oE 'c_str\(b"turbovec\.[a-z_]+' src/guc.rs | grep -oE 'turbovec\..*' | sort) \
                        <(grep -oE '^\| `turbovec\.[a-z_]+`' docs/PRODUCTION.md | grep -oE 'turbovec\.[a-z_]+' | sort))
    [ -z "$undocumented" ] || fail "src/guc.rs (<) and the GUC table in docs/PRODUCTION.md (>) differ: $(echo "$undocumented" | grep '^[<>]' | paste -sd ' ')"
    say "INFO: ${guc_count} GUCs registered in src/guc.rs"
fi

# ----------------------------------------------------------------------
# 11. Managed-PostgreSQL portability invariants (readiness audit P2.1/P2.2).
#     These properties are what make pg_turbovec adoptable on managed /
#     hosted PostgreSQL; gate them so a future commit can't silently
#     reintroduce a blocker.
# ----------------------------------------------------------------------

# 11a. Durability must stay 100% GenericXLog: no raw-WAL / raw-storage
#      primitives at any call site. Some managed variants route custom
#      resource-manager / raw full-page-image records differently, so any
#      of these appearing is an immediate portability regression.
#      One exception, marked `drift-ok: init-fork-fpi` on the call line:
#      the unlogged index's INIT fork page.  Generic WAL writes no record
#      for an unlogged relation, so without it a crash before a checkpoint
#      zeroes the index.  The record is a core XLOG_FPI, the same one
#      nbtree and SP-GiST emit for every unlogged index (smgr_bulk_finish
#      -> log_newpages), so any server that supports unlogged btree
#      indexes replays it.
raw_wal=$(grep -rnE '\b(log_newpage|log_newpage_buffer|XLogInsert|smgrwrite|smgrextend|PageSetLSN|FlushRelationBuffers)\b' src/ 2>/dev/null \
            | grep -vE '^\s*//|^[^:]+:[0-9]+:\s*//' | grep -v 'drift-ok: init-fork-fpi' || true)
if [ -n "$raw_wal" ]; then
    fail "raw-WAL / raw-storage primitive at a call site (durability must stay 100% GenericXLog): $(printf '%s' "$raw_wal" | head -1)"
fi

# 11b. Every GUC must stay per-session (GucContext::Userset). A
#      non-Userset context (PGC_SUSET / PGC_SIGHUP / PGC_POSTMASTER) is
#      not settable per session under a restricted-superuser role model
#      and forces parameter-group round-trips; and a crash-injection /
#      panic GUC must never ship in a release build.
non_userset=$(grep -nE 'GucContext::[A-Za-z]+' src/guc.rs 2>/dev/null \
                | grep -vE 'GucContext::Userset' || true)
if [ -n "$non_userset" ]; then
    fail "GUC registered with a non-Userset context (must be per-session for managed-PG compatibility; allowlist in review if truly needed): $(printf '%s' "$non_userset" | head -1)"
fi

# ----------------------------------------------------------------------
# 12. Upgrade-script coverage (2026-08-11 mandate). Every version that
#     the migration matrix documents must have a runnable
#     `sql/pg_turbovec--<prev>--<this>.sql` upgrade script committed, so
#     `ALTER EXTENSION pg_turbovec UPDATE` creates/alters new SQL
#     objects IN PLACE. The v1.28.4 release shipped turbovec_check() in
#     the full-install schema but NOT on the in-place upgrade path
#     (there was no --from--to.sql), so in-place upgraders never got it
#     (agora report 2026-08-11). Gate the presence of the upgrade edge
#     for the CURRENT version.
# ----------------------------------------------------------------------
cur_ver=$(grep -m1 '^version' Cargo.toml | grep -oE '[0-9]+\.[0-9]+\.[0-9]+')
if [ -n "$cur_ver" ] && [ -d sql ]; then
    # find any upgrade script ending at the current version
    edges=(sql/pg_turbovec--*--"${cur_ver}".sql)
    edge=${edges[0]}
    if [ ! -e "$edge" ]; then
        fail "no upgrade script sql/pg_turbovec--<prev>--${cur_ver}.sql (ALTER EXTENSION UPDATE would not apply this version's SQL deltas in place; generate one, even if empty). See the 2026-08-11 upgrade-path mandate in AGENTS.md."
    elif ! git ls-files --error-unmatch "$edge" >/dev/null 2>&1; then
        # The exact v1.28.4 bug: the upgrade script existed on disk but
        # was .gitignore'd, so it never shipped. It MUST be git-tracked.
        fail "upgrade script $edge exists but is NOT git-tracked (likely .gitignore'd) -- it will not ship, so ALTER EXTENSION UPDATE won't create new SQL objects in place. git add it and check the /sql/ ignore rules."
    fi
fi

# ----------------------------------------------------------------------
# 13. Benchmark methodology must exist and be linked from docs/BENCHMARKS.md.
#     The target market is pooled TB-PB-scale concurrency; a published
#     benchmark must lead with that workload (benches/METHODOLOGY.md), not a
#     single-client warm p50. Enforce the file + the link so it can't rot
#     back into ad-hoc single-client runs (the 2026-10-14 miss).
# ----------------------------------------------------------------------
if [ ! -f benches/METHODOLOGY.md ]; then
    fail "benches/METHODOLOGY.md is missing -- the canonical benchmark methodology (pooled TB-PB concurrency as the headline) must exist."
elif ! grep -q 'METHODOLOGY.md' docs/BENCHMARKS.md; then
    fail "docs/BENCHMARKS.md does not link benches/METHODOLOGY.md -- the methodology must be discoverable from the benchmark page."
fi

# ----------------------------------------------------------------------
# Result
# ----------------------------------------------------------------------

if [ "$drift" -ne 0 ]; then
    say ""
    say "Drift detected. Fix the listed items, then re-run:"
    say "    bash scripts/drift-check.sh"
    exit 1
fi

say ""
say "drift-check: clean ✅"
exit 0
