#!/usr/bin/env bash
# WAL replay of every index writer, for every index kind: build, insert,
# delete, VACUUM, and an insert into the freed TIDs, then a crash.  run.sh
# allows no checkpoint in between, so replay starts from an empty file.  The
# recovered index must hold exactly the committed rows and accept new ones.
. "$(dirname "$0")/lib.sh"
# 16 lists equals the default turbovec.probes, so every cell is scanned and a
# miss means a lost entry, not an unprobed cell.
kinds=(
    "cr_4bit|emb turbovec.vec_cosine_ops|bit_width = 4"
    "cr_2bit|emb turbovec.vec_cosine_ops|bit_width = 2"
    "cr_ivf|emb turbovec.vec_cosine_ops|bit_width = 4, lists = 16"
    "cr_1bit|emb turbovec.vec_cosine_ops|bit_width = 1"
    "cr_ivf1bit|emb turbovec.vec_cosine_ops|bit_width = 1, lists = 16"
    "cr_filter|emb turbovec.vec_cosine_ops, id|bit_width = 4"
)
for k in "${kinds[@]}"; do
    IFS='|' read -r t cols with <<< "$k"
    q -c "CREATE TABLE $t (id int PRIMARY KEY, emb turbovec.vector)" \
      -c "INSERT INTO $t SELECT g, $(cvec g g) FROM generate_series(1, 1000) g" \
      -c "CREATE INDEX ${t}_idx ON $t USING turbovec ($cols) WITH ($with)" \
      -c "INSERT INTO $t SELECT g, $(cvec g g) FROM generate_series(1001, 1050) g" \
      -c "DELETE FROM $t WHERE id <= 200" -c "VACUUM (INDEX_CLEANUP on) $t" \
      -c "INSERT INTO $t SELECT g, $(cvec g g) FROM generate_series(2001, 2040) g"
done
crash; start
# A narrow candidate window, so a row whose code is garbled does not reach the
# exact rerank and counts as lost.
export PGOPTIONS="-c search_path=public,turbovec -c turbovec.search_k=32 -c turbovec.hi_dim_rerank=off"
for k in "${kinds[@]}"; do
    t=${k%%|*}
    expect "$t: heap rows after the crash" "$(q -c "SELECT count(*) FROM $t")" "890"
    expect "$t: turbovec_check" "$(clean "${t}_idx")" "t"
    expect "$t: live index entries" "$(live "${t}_idx")" "890"
    expect "$t: rows that are not their own top-1" \
        "$(q -c "SET enable_seqscan = off" -c "SELECT coalesce(string_agg(b.id::text, ' '), '') FROM $t b
            WHERE (SELECT x.id FROM $t x ORDER BY x.emb <=> b.emb LIMIT 1) IS DISTINCT FROM b.id")" ""
    q -c "INSERT INTO $t VALUES (3001, $(cvec 3001 3001))"
    expect "$t: a row inserted after the crash" "$(found "$t" 3001)" "3001"
done
