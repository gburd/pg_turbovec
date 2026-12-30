# shellcheck shell=bash
# Shared helpers for tests/e2e cases (sourced).  Every case creates its own
# table, so cases are independent and may run in any order.
set -euo pipefail
# search_k covers the whole corpus (every case has ~2000 rows), so the exact
# rerank sees every candidate and `found` tests whether a row is in the index,
# not how the 4-bit ranking orders near-duplicates.  The `vec` generator puts
# ~28 rows within 0.001 cosine of each other, and at the default search_k = 32
# a row misses itself about 22% of the time on the classic (AVX2) kernel
# layout, which failed CI legs that landed on AMD runners.
export PGOPTIONS="-c search_path=public,turbovec -c turbovec.search_k=4096"
q() { psql -X -q -A -t -v ON_ERROR_STOP=1 "$@"; }
vec() { # vec <seed>: a deterministic 32-d vector literal
    echo "('[' || array_to_string(array(SELECT sin($1 * 0.37 + s)::float8 FROM generate_series(1, 32) s), ',') || ']')::turbovec.vector"
}
mk() { # mk <table> [UNLOGGED] [reloptions]: 2000 rows + an index (default: flat 4-bit)
    q -c "DROP TABLE IF EXISTS $1" -c "CREATE ${2:-} TABLE $1 (id int PRIMARY KEY, emb turbovec.vector)" \
      -c "INSERT INTO $1 SELECT g, $(vec g) FROM generate_series(1, 2000) g" \
      -c "CREATE INDEX $1_idx ON $1 USING turbovec (emb turbovec.vec_cosine_ops) WITH (${3:-bit_width = 4})"
}
# found <table> <ids...>: the ids that the index returns as their own top-1
found() {
    local t=$1; shift; local list; list=$(IFS=,; echo "$*")
    q -c "SET enable_seqscan = off" -c "SELECT coalesce(string_agg(b.id::text, ' ' ORDER BY b.id), '') FROM $t b
           WHERE b.id IN ($list) AND (SELECT x.id FROM $t x ORDER BY x.emb <=> b.emb LIMIT 1) = b.id"
}
expect() { # expect <what> <got> <want>
    if [ "$2" != "$3" ]; then echo "$1: got [$2], want [$3]"; exit 1; fi
}
# cvec <cluster> <id>: a 32-d vector near a pseudo-random centre.  Centres are
# far apart, so rows of different clusters never compete: at any search_k and
# bit width, a row that is not its own top-1 is lost, misplaced or garbled.
cvec() {
    echo "('[' || array_to_string(array(SELECT (hashint4($1 * 1000 + s) + 0.3 * hashint4($2 * 100 + s)) / 2147483648.0 FROM generate_series(1, 32) s), ',') || ']')::turbovec.vector"
}
live() { # live <index>: entries not tombstoned (an IVF index keeps vacuumed slots)
    q -c "SELECT round(n_vectors * (1 - tombstone_density)) FROM turbovec.turbovec_check('$1'::regclass)"
}
clean() { # clean <index>: t when turbovec_check finds nothing wrong
    q -c "SELECT count_matches AND NOT is_corrupt AND duplicate_id IS NULL FROM turbovec.turbovec_check('$1'::regclass)"
}
