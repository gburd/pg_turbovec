#!/usr/bin/env bash
# CREATE INDEX CONCURRENTLY and REINDEX INDEX CONCURRENTLY while another
# session inserts, updates and deletes.  Rows committed after the build's
# snapshot reach the index through aminsert, either from the writer (once the
# index is ready) or from the validation pass, which asks ambulkdelete for
# every TID already present: a TID it does not report is inserted again, and a
# row it reports wrongly is lost.
. "$(dirname "$0")/lib.sh"
base="-c search_path=public,turbovec"
dir=$(mktemp -d "$E2E_DIR/cic.XXXXXX")
# One statement per transaction until told to stop: insert a row of cluster
# <id % 128>, move an old row to another cluster, HOT-update one, delete one.
writer() { # writer <table> <first id>
    local i=$2
    while [ ! -e "$dir/stop" ]; do
        echo "INSERT INTO $1 VALUES ($i, 0, $(cvec "($i % 128)" "$i"));"
        echo "UPDATE $1 SET emb = $(cvec "(($i + 64) % 128)" "$i") WHERE id = $i % 5000 + 1;"
        echo "UPDATE $1 SET n = n + 1 WHERE id = $i % 5000 + 5001;"
        echo "DELETE FROM $1 WHERE id = $i % 2000 + 10801;"
        i=$((i + 1))
        sleep 0.01
    done | q -f -
}
# Transactions that stay open for 0.3 s after inserting.  CONCURRENTLY waits for
# them between its phases, so every phase overlaps commits even when the build
# itself takes milliseconds.
holder() { # holder <table> <first id>
    local i=$2
    while [ ! -e "$dir/stop" ]; do
        echo "BEGIN; INSERT INTO $1 VALUES ($i, 0, $(cvec "($i % 128)" "$i")); DO 'BEGIN PERFORM pg_sleep(0.3); END'; COMMIT;"
        i=$((i + 1))
        sleep 0.3
    done | q -f -
}
under_writes() { # under_writes <table> <first id> <statement>
    local before pids
    rm -f "$dir/stop"
    writer "$1" "$2" > "$dir/writer" 2>&1 &
    pids=($!)
    holder "$1" $(($2 + 10000)) > "$dir/holder" 2>&1 &
    pids+=($!)
    until [ "$(q -c "SELECT count(*) FROM $1 WHERE id >= $2")" -gt 0 ]; do sleep 0.02; done
    before=$(q -c "SELECT count(*) FROM $1 WHERE id >= $2")
    q -c "$3" || { touch "$dir/stop"; echo "$3 failed"; exit 1; }
    [ "$(q -c "SELECT count(*) - $before >= 10 FROM $1 WHERE id >= $2")" = t ] \
        || { touch "$dir/stop"; echo "setup: fewer than 10 rows committed during: $3"; exit 1; }
    touch "$dir/stop"
    wait "${pids[0]}" || { echo "$1: writer: $(cat "$dir/writer")"; exit 1; }
    wait "${pids[1]}" || { echo "$1: holder: $(cat "$dir/holder")"; exit 1; }
    expect "$3: index is valid" "$(q -c "SELECT indisvalid FROM pg_index WHERE indexrelid = '$1_idx'::regclass")" "t"
    q -c "VACUUM (INDEX_CLEANUP on) $1"
    expect "$3: turbovec_check" "$(clean "$1_idx")" "t"
    expect "$3: live index entries == heap rows" "$(live "$1_idx")" "$(q -c "SELECT count(*) FROM $1")"
    expect "$3: written rows that are not their own top-1 at default settings" \
        "$(PGOPTIONS=$base q -c "SET enable_seqscan = off" -c "SELECT coalesce(string_agg(b.id::text, ' '), '') FROM $1 b
            WHERE (b.id >= $2 OR b.id BETWEEN $2 % 5000 AND $2 % 5000 + 100)
              AND (SELECT x.id FROM $1 x ORDER BY x.emb <=> b.emb LIMIT 1) IS DISTINCT FROM b.id")" ""
}
for k in "ci_flat|bit_width = 4" "ci_1bit|bit_width = 1" "ci_ivf|bit_width = 4, lists = 128"; do
    IFS='|' read -r t with <<< "$k"
    q -c "CREATE TABLE $t (id int PRIMARY KEY, n int, emb turbovec.vector) WITH (fillfactor = 80)" \
      -c "INSERT INTO $t SELECT g, 0, $(cvec "(g % 128)" g) FROM generate_series(1, 12800) g"
    under_writes "$t" 20001 "CREATE INDEX CONCURRENTLY ${t}_idx ON $t USING turbovec (emb turbovec.vec_cosine_ops) WITH ($with)"
    under_writes "$t" 40001 "REINDEX INDEX CONCURRENTLY ${t}_idx"
done
