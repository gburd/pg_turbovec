#!/usr/bin/env bash
# Two writers delete, VACUUM and insert (so new rows reuse freed TIDs) while a
# reader scans.  Afterwards the index must answer like a REINDEXed one: the
# same top-10 when every cell is scanned, and at the DEFAULT settings no
# fewer inserted rows found and no lower recall.  The default-settings half
# is the one that sees an entry stored in the wrong IVF cell: turbovec_check
# reports such an index clean, and a scan of every cell still finds the row.
. "$(dirname "$0")/lib.sh"
clusters=128 lists=128
base="-c search_path=public,turbovec"
full="$base -c turbovec.search_k=512 -c turbovec.probes=$lists"

# Each round empties one 100-row cluster, which frees whole pages, and refills
# them with rows of another cluster.
writer() { # writer <table> <1|2>
    local r b lo args=()
    for r in 1 2 3; do
        args+=(-c "DELETE FROM $1 WHERE cl = $2 * 10 + $r" -c "VACUUM (INDEX_CLEANUP on) $1")
        for b in 0 1; do
            lo=$(($2 * 100000 + r * 1000 + b * 50))
            args+=(-c "INSERT INTO $1 SELECT i, $2 * 10 + $r + 40, $(cvec "($2 * 10 + $r + 40)" i)
                       FROM generate_series($lo + 1, $lo + 50) i")
        done
    done
    q "${args[@]}"
}
# Cluster 0 never changes, so its rows must stay their own top-1 throughout.
reader() { # reader <table> <stop file>
    while [ ! -e "$2" ]; do
        echo "SELECT CASE WHEN count(*) = 5 THEN 'ok' ELSE 'wrong' END FROM $1 b
               WHERE b.id <= 5 AND (SELECT x.id FROM $1 x ORDER BY x.emb <=> b.emb LIMIT 1) = b.id;"
        sleep 0.05
    done | PGOPTIONS=$full q -c "SET enable_seqscan = off" -f -
}
# Record the ordered top-10 of every inserted row and of a sample of old ones;
# exhaustive queries are ten times slower and take every <step>th of those.
record() { # record <table> <phase> <options> [step]
    PGOPTIONS=$3 q -c "SET enable_seqscan = off" -c "INSERT INTO $1_res SELECT '$2', b.id,
        (SELECT array_agg(s.id) FROM (SELECT x.id FROM $1 x ORDER BY x.emb <=> b.emb LIMIT 10) s)
        FROM $1 b WHERE (b.id % 100 = 1 OR b.id > 100000) AND b.id % ${4:-1} = 1 % ${4:-1}"
}
at_least() { # at_least <what> <got> <reference>: got >= reference - 2%
    if [ $(($2 * 100)) -lt $(($3 * 98)) ]; then
        echo "FAILED $1: churned index $2, rebuilt index $3"
        failed=1
    fi
}
check() { # check <table> <reloptions>
    local t=$1 dir blocks w pids
    q -c "CREATE TABLE $t (id int PRIMARY KEY, cl int, emb turbovec.vector)" \
      -c "CREATE TABLE ${t}_res (phase text, id int, top int[])" \
      -c "INSERT INTO $t SELECT g, (g - 1) / 100, $(cvec "((g - 1) / 100)" g) FROM generate_series(1, $clusters * 100) g" \
      -c "CREATE INDEX ${t}_idx ON $t USING turbovec (emb turbovec.vec_cosine_ops) WITH ($2)"
    # A VACUUM below frees nothing while the other sessions' statements still see
    # the deleted rows, so free two clusters while nobody else is connected.
    q -c "DELETE FROM $t WHERE cl IN (90, 91)" -c "VACUUM (INDEX_CLEANUP on) $t"
    blocks=$(q -c "SELECT pg_relation_size('$t') / current_setting('block_size')::int")
    dir=$(mktemp -d "$E2E_DIR/churn.XXXXXX")
    reader "$t" "$dir/stop" > "$dir/reader" 2>&1 &
    pids=($!)
    for w in 1 2; do writer "$t" $w > "$dir/writer$w" 2>&1 & pids+=($!); done
    for w in 1 2; do wait "${pids[$w]}" || { echo "$t: writer $w: $(cat "$dir/writer$w")"; exit 1; }; done
    touch "$dir/stop"
    wait "${pids[0]}" || { echo "$t: reader: $(tail -3 "$dir/reader")"; exit 1; }
    expect "$t: reader results" "$(sort -u "$dir/reader")" "ok"
    # A row deleted while the other session held a snapshot survives that
    # round's VACUUM; nothing holds one now.
    q -c "VACUUM (INDEX_CLEANUP on) $t"
    [ "$(q -c "SELECT count(*) FROM $t WHERE id > 100000 AND ctid < '($blocks,0)'")" -ge 100 ] \
        || { echo "$t: setup: too few inserted rows reused a freed TID"; exit 1; }
    expect "$t: turbovec_check" "$(clean "${t}_idx")" "t"
    expect "$t: live index entries == heap rows" "$(live "${t}_idx")" "$(q -c "SELECT count(*) FROM $t")"
    # A degraded IVF index scans everything, which would hide a misplaced row.
    expect "$t: degraded" "$(q -c "SELECT turbovec.index_is_degraded('${t}_idx'::regclass)")" "f"

    record "$t" churn_full "$full" 5
    record "$t" churn "$base"
    q -c "REINDEX INDEX ${t}_idx"
    record "$t" fresh_full "$full" 5
    record "$t" fresh "$base"
    expect "$t: queries whose exhaustive top-10 differs from the rebuilt index" \
        "$(q -c "SELECT count(*) FROM ${t}_res a JOIN ${t}_res b USING (id)
                  WHERE a.phase = 'churn_full' AND b.phase = 'fresh_full' AND a.top IS DISTINCT FROM b.top")" "0"
    own() { q -c "SELECT count(*) FROM ${t}_res WHERE phase = '$1' AND id > 100000 AND top[1] = id"; }
    recall() {
        q -c "SELECT count(*) FROM ${t}_res r JOIN ${t}_res e USING (id), unnest(r.top) x
               WHERE r.phase = '$1' AND e.phase = 'fresh_full' AND x = ANY (e.top)"
    }
    at_least "$t: inserted rows (of 600) that are their own top-1 at default settings" "$(own churn)" "$(own fresh)"
    at_least "$t: true top-10 neighbours returned at default settings" "$(recall churn)" "$(recall fresh)"
}
# IVF + 1-bit is left out: its insert path gives up the cells on the first
# insert (index_is_degraded), so there is no cell to misplace a row in.
failed=0
check ch_flat "bit_width = 4"
check ch_1bit "bit_width = 1"
check ch_ivf "bit_width = 4, lists = $lists"
exit $failed
