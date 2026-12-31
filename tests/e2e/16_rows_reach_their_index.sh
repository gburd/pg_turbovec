#!/usr/bin/env bash
# Every committed row must be in every index on its table, whatever else the
# transaction or the session does: other index kinds, a small cache, settings
# that differ from the ones the index was built with, two-phase commit, and
# heap TIDs that VACUUM freed and an insert reused.
. "$(dirname "$0")/lib.sh"

# entries <index> <table>: live index entries must equal the table's rows
entries() {
    expect "$1: live entries, health" \
        "$(q -c "SELECT round(n_vectors * (1 - tombstone_density)) || ' ' || is_corrupt FROM turbovec.turbovec_check('$1'::regclass)")" \
        "$(q -c "SELECT count(*) || ' false' FROM $2")"
}

# A 1-bit index writes at insert time, the others at commit.
mk rw
q -c "CREATE INDEX rw_bit ON rw USING turbovec (emb turbovec.vec_cosine_ops) WITH (bit_width = 1)"
mk rw2
q -c "INSERT INTO rw VALUES (9001, $(vec 9001))"
q -c "BEGIN" -c "INSERT INTO rw2 VALUES (9001, $(vec 9001))" -c "INSERT INTO rw VALUES (9002, $(vec 9002))" -c "COMMIT"
entries rw_idx rw
entries rw_bit rw
entries rw2_idx rw2

# The cache cap must not evict the entry an insert is filling.
q -c "CREATE INDEX rw2_ip ON rw2 USING turbovec (emb turbovec.vec_ip_ops) WITH (bit_width = 4)"
q -c "SET turbovec.cache_size_mb = 0" -c "INSERT INTO rw2 VALUES (9002, $(vec 9002))"
entries rw2_idx rw2
entries rw2_ip rw2

# The width an index was built with wins over the settings for the next build.
for how in "ALTER INDEX rw3_idx SET (bit_width = 2)" "SET turbovec.bit_width_default = 2"; do
    mk rw3
    case $how in SET*) q -c "DROP INDEX rw3_idx" -c "CREATE INDEX rw3_idx ON rw3 USING turbovec (emb turbovec.vec_cosine_ops)" ;; esac
    q -c "$how" -c "INSERT INTO rw3 VALUES (9001, $(vec 9001))"
    expect "$how: found" "$(found rw3 1 500 1000 2000 9001)" "1 500 1000 2000 9001"
    expect "$how: at a small window" "$(PGOPTIONS="$PGOPTIONS -c turbovec.search_k=64" found rw3 1 500 1000 2000 9001)" "1 500 1000 2000 9001"
    entries rw3_idx rw3
done

# PREPARE TRANSACTION: another session decides, after this one is gone.
mk rw4
q -c "BEGIN" -c "INSERT INTO rw4 VALUES (9001, $(vec 9001))" -c "PREPARE TRANSACTION 'rw_commit'"
q -c "BEGIN" -c "INSERT INTO rw4 VALUES (9002, $(vec 9002))" -c "PREPARE TRANSACTION 'rw_abort'" \
  -c "ROLLBACK PREPARED 'rw_abort'" -c "INSERT INTO rw4 VALUES (9003, $(vec 9003))"
q -c "COMMIT PREPARED 'rw_commit'" -c "VACUUM (INDEX_CLEANUP on) rw4"
expect "PREPARE TRANSACTION: found" "$(found rw4 9001 9003)" "9001 9003"
entries rw4_idx rw4

# IVF, default probes: 128 clusters, one of them deleted and vacuumed, and its
# TIDs reused by rows of another cluster.
cl() { echo "('[' || array_to_string(array(SELECT (sin(($1) * 7.1 * s + s) + 0.15 * sin(($2) * 1.7 * s + 3 * s))::float8 FROM generate_series(1, 32) s), ',') || ']')::turbovec.vector"; }
near() { # near <out_of_core> <min id>: rows above it that are their own top-1
    PGOPTIONS="$PGOPTIONS -c turbovec.out_of_core=$1" q -c "SET enable_seqscan = off" -c "SELECT count(*) FROM (SELECT * FROM rc WHERE id > $2) b
        WHERE (SELECT x.id FROM rc x ORDER BY x.emb <=> b.emb LIMIT 1) = b.id"
}
q -c "DROP TABLE IF EXISTS rc" -c "CREATE TABLE rc (id int PRIMARY KEY, c int, emb turbovec.vector)" \
  -c "INSERT INTO rc SELECT g, (g - 1) / 100, $(cl '((g - 1) / 100)' g) FROM generate_series(1, 12800) g" \
  -c "CREATE INDEX rc_idx ON rc USING turbovec (emb turbovec.vec_cosine_ops) WITH (bit_width = 4, lists = 128)"
base=100000
for round in 1 2 3; do
    q -c "DELETE FROM rc WHERE c = $round" -c "VACUUM (INDEX_CLEANUP on) rc"
    base=$((base + 1000))
    q -c "INSERT INTO rc SELECT $base + g, 90, $(cl 90 "($base + g)") FROM generate_series(1, 100) g"
    for ooc in on off; do
        expect "round $round, out_of_core=$ooc: new rows found" "$(near $ooc $base)" "100"
    done
    entries rc_idx rc
done
expect "setup: the inserts reused freed TIDs" "$(q -c "SELECT pg_relation_size('rc') = (SELECT max((ctid::text::point)[0]) + 1 FROM rc) * 8192 AND count(*) FILTER (WHERE (ctid::text::point)[0] < 60) > 200 FROM rc WHERE id > 100000")" "t"
expect "still an IVF index" "$(q -c "SELECT turbovec.index_is_degraded('rc_idx'::regclass)")" "f"
