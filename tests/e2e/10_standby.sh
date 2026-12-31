#!/usr/bin/env bash
# A hot standby gives the primary's answers: an index scan, turbovec.knn(),
# and turbovec.colbert_search() with a ColBERT index and without one, also
# while the primary commits.  None of them assigns a transaction ID, which a
# standby cannot do and a busy primary cannot afford.
. "$(dirname "$0")/lib.sh"
token() { echo "turbovec.l2_normalize($(vec "$1"))"; } # ColBERT tokens have unit length
mk sb
q -c "DROP TABLE IF EXISTS sb_docs, sb_plain" \
  -c "CREATE TABLE sb_docs (id bigint, views int DEFAULT 0, tokens turbovec.vector[]) WITH (fillfactor = 50)" \
  -c "INSERT INTO sb_docs SELECT g, 0, ARRAY[$(token g), $(token "(g + 5000)")] FROM generate_series(1, 200) g" \
  -c "CREATE TABLE sb_plain AS SELECT * FROM sb_docs" \
  -c "CREATE INDEX sb_docs_i ON sb_docs USING turbovec (tokens turbovec.vec_colbert_ops)"

# answers <port>: the top rows of each kind of search, from one session.
# Rows 6000 and up come and go below; they are far from every query here.
answers() {
    q -p "$1" -c "SET enable_seqscan = off" \
      -c "SELECT 'scan', string_agg(id::text, ' ') FROM (SELECT id FROM sb ORDER BY emb <=> $(vec 100) LIMIT 5) s" \
      -c "SELECT 'knn', string_agg(id || ':' || score, ' ') FROM turbovec.knn('sb'::regclass, 'id', 'emb', $(vec 100), 5)" \
      -c "SELECT 'colbert', string_agg(id || ':' || score, ' ') FROM turbovec.colbert_search('sb_docs'::regclass, 'id', 'tokens', ARRAY[$(token 77)], 5)" \
      -c "SELECT 'plain', string_agg(id || ':' || score, ' ') FROM turbovec.colbert_search('sb_plain'::regclass, 'id', 'tokens', ARRAY[$(token 77)], 5)"
}
far="('[' || repeat('-1,', 31) || '-1]')::turbovec.vector"
standby=$E2E_DIR/standby
sport=$((PGPORT + 1))
writer=
cleanup() {
    [ -z "$writer" ] || kill "$writer" 2> /dev/null || true
    "$BIN/pg_ctl" -D "$standby" -m fast -w stop > /dev/null 2>&1 || true
}
trap cleanup EXIT
# A tablespace another case left behind needs a second directory.
maps=()
while read -r dir; do
    maps+=(-T "$dir=$standby.${dir##*/}")
done < <(q -c "SELECT pg_tablespace_location(oid) FROM pg_tablespace WHERE oid >= 16384")
"$BIN/pg_basebackup" -D "$standby" -R -X stream "${maps[@]}"
# The standby must not cancel a query of ours to replay a VACUUM.
printf "port = %s\nmax_standby_streaming_delay = -1\n" "$sport" >> "$standby/postgresql.conf"
"$BIN/pg_ctl" -D "$standby" -l "$E2E_DIR/server-standby.log" -w start > /dev/null
expect "the standby is one" "$(q -p "$sport" -c "SELECT pg_is_in_recovery()")" "t"
caught_up() { # wait until the standby has replayed all of the primary's WAL
    local lsn; lsn=$(q -c "SELECT pg_current_wal_flush_lsn()")
    for _ in $(seq 300); do
        [ "$(q -p "$sport" -c "SELECT pg_last_wal_replay_lsn() >= '$lsn'")" = t ] && return
        sleep 0.1
    done
    echo "the standby did not catch up with $lsn"; exit 1
}

want=$(answers "$PGPORT")
expect "answers on the primary" "$(echo "$want" | grep -cE '^(scan\|100 |knn\|100:|colbert\|77:|plain\|77:)')" "4"
expect "no transaction ID assigned" "$(q -c "BEGIN" \
    -c "SELECT count(*) FROM turbovec.knn('sb'::regclass, 'id', 'emb', $(vec 100), 5)" \
    -c "SELECT count(*) FROM turbovec.colbert_search('sb_docs'::regclass, 'id', 'tokens', ARRAY[$(token 77)], 5)" \
    -c "SELECT count(*) FROM turbovec.colbert_search('sb_plain'::regclass, 'id', 'tokens', ARRAY[$(token 77)], 5)" \
    -c "SELECT pg_current_xact_id_if_assigned() IS NULL" -c "COMMIT" | tr '\n' ' ')" "5 5 5 t "
caught_up
expect "answers on the standby" "$(answers "$sport")" "$want"

# The primary commits index inserts, deletes, and HOT updates meanwhile.
while :; do
    q -c "INSERT INTO sb SELECT g, $far FROM generate_series(6000, 6004) g" \
      -c "INSERT INTO sb_plain VALUES (6000, 0, ARRAY[$far])" \
      -c "UPDATE sb_docs SET views = views + 1 WHERE id IN (76, 77, 78)" \
      -c "DELETE FROM sb WHERE id >= 6000" -c "DELETE FROM sb_plain WHERE id >= 6000"
done > "$E2E_DIR/writer.log" 2>&1 &
writer=$!
before=$(q -c "SELECT sum(views) FROM sb_docs")
for i in $(seq 20); do
    expect "answers on the standby during commits, round $i" "$(answers "$sport")" "$want"
done
kill "$writer"; wait "$writer" 2> /dev/null || true; writer=
expect "the primary did commit" "$(q -c "SELECT sum(views) > $before FROM sb_docs")" "t"

# And the standby follows changes to the answers themselves.
q -c "DELETE FROM sb WHERE id = 100" -c "UPDATE sb SET emb = $(vec 100) WHERE id = 1500" \
  -c "DELETE FROM sb_docs WHERE id = 77" \
  -c "UPDATE sb_plain SET tokens = ARRAY[$(token 77)] WHERE id = 5" -c "DELETE FROM sb_plain WHERE id = 77"
want=$(answers "$PGPORT")
expect "changed answers on the primary" "$(echo "$want" | grep -cE '^(scan\|1500 |knn\|1500:|plain\|5:)')" "3"
caught_up
expect "changed answers on the standby" "$(answers "$sport")" "$want"
