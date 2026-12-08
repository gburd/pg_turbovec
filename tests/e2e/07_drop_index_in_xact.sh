#!/usr/bin/env bash
# Inserts followed, in the same transaction, by DDL that drops the index,
# copies its storage, or rebuilds it.  The deferred commit-time write must
# reach whichever index owns the rows' storage at COMMIT, and no row the
# table commits may be missing from the index:
#
# * DROP INDEX: the COMMIT used to fail with "could not open relation with
#   OID <n>" (every release with deferred inserts, every major).
# * ALTER TABLE ... ALTER COLUMN TYPE that keeps the index's storage drops
#   the index and re-creates it on the same relfilenode; same failure.
# * ALTER INDEX ... SET TABLESPACE copies the storage without rebuilding.
# * A REINDEX or TRUNCATE inside a savepoint that rolls back restores the
#   old storage, which lacks the rows inserted before the savepoint.
# * DROP EXTENSION drops the index and the access method.
. "$(dirname "$0")/lib.sh"
mk dr
q -c "BEGIN" -c "INSERT INTO dr VALUES (9001, $(vec 9001))" -c "DROP INDEX dr_idx" -c "COMMIT"
expect "row committed after DROP INDEX" "$(q -c "SELECT count(*) FROM dr WHERE id = 9001")" "1"

entries_match() { # entries_match <table>: index entries == heap rows
    expect "$1: index entries == heap rows" \
        "$(q -c "SELECT n_vectors FROM turbovec.turbovec_check('$1_idx'::regclass)")" \
        "$(q -c "SELECT count(*) FROM $1")"
}

mk dt
q -c "CREATE DOMAIN dt_vec AS turbovec.vector"
rfn() { q -c "SELECT relfilenode FROM pg_class WHERE relname = '$1'"; }
before=$(rfn dt_idx)
q -c "BEGIN" -c "INSERT INTO dt VALUES (9001, $(vec 9001))" \
  -c "ALTER TABLE dt ALTER COLUMN emb TYPE dt_vec" -c "COMMIT"
expect "ALTER COLUMN TYPE kept the index storage" "$(rfn dt_idx)" "$before"
expect "row findable after ALTER COLUMN TYPE kept the index storage" "$(found dt 9001)" "9001"
entries_match dt

ts=$E2E_DIR/ts_07
mkdir -p "$ts"
q -c "CREATE TABLESPACE ts_07 LOCATION '$ts'"
mk st
q -c "BEGIN" -c "INSERT INTO st VALUES (9001, $(vec 9001))" \
  -c "ALTER INDEX st_idx SET TABLESPACE ts_07" -c "COMMIT"
expect "row findable after SET TABLESPACE" "$(found st 9001)" "9001"
entries_match st
q -c "BEGIN" -c "INSERT INTO st VALUES (9002, $(vec 9002))" \
  -c "ALTER INDEX st_idx SET TABLESPACE pg_default" -c "INSERT INTO st VALUES (9003, $(vec 9003))" -c "COMMIT"
expect "rows findable after SET TABLESPACE between inserts" "$(found st 9002 9003)" "9002 9003"
entries_match st

for op in "REINDEX INDEX sp_idx" "TRUNCATE sp"; do
    mk sp
    q -c "BEGIN" -c "INSERT INTO sp VALUES (9001, $(vec 9001))" -c "SAVEPOINT s" -c "$op" \
      -c "ROLLBACK TO SAVEPOINT s" -c "INSERT INTO sp VALUES (9002, $(vec 9002))" -c "COMMIT"
    expect "rows findable after $op rolled back to a savepoint" "$(found sp 9001 9002)" "9001 9002"
    entries_match sp
done

mk ri
q -c "BEGIN" -c "INSERT INTO ri VALUES (9001, $(vec 9001))" -c "REINDEX INDEX ri_idx" \
  -c "INSERT INTO ri VALUES (9002, $(vec 9002))" -c "COMMIT"
expect "rows findable after REINDEX in the same transaction" "$(found ri 9001 9002)" "9001 9002"
entries_match ri

# DROP EXTENSION runs in a database of its own, so the other cases keep
# their extension.
q -c "DROP DATABASE IF EXISTS e2e_07_de" -c "CREATE DATABASE e2e_07_de"
qd() { q -d e2e_07_de "$@"; }
qd -c "CREATE EXTENSION pg_turbovec" -c "CREATE TABLE de (id int PRIMARY KEY, emb turbovec.vector)" \
   -c "INSERT INTO de SELECT g, $(vec g) FROM generate_series(1, 200) g" \
   -c "CREATE INDEX de_idx ON de USING turbovec (emb turbovec.vec_cosine_ops) WITH (bit_width = 4)"
qd -c "BEGIN" -c "INSERT INTO de VALUES (9001, $(vec 9001))" \
   -c "DROP EXTENSION pg_turbovec CASCADE" -c "COMMIT"
expect "row committed after DROP EXTENSION" "$(qd -c "SELECT count(*) FROM de WHERE id = 9001")" "1"
q -c "DROP DATABASE e2e_07_de"
