#!/usr/bin/env bash
# CREATE EXTENSION at an old version followed by ALTER EXTENSION UPDATE must
# leave the same catalog as a fresh install, and an index built before the
# update must keep working.  tests/e2e/base holds the install script each old
# release generated (`cargo pgrx schema` at its tag); 1.28.3 is where the
# shipped upgrade scripts start, 2.0.0 is the first release of this major.
# Only the SQL is old: the library is the current one throughout.
. "$(dirname "$0")/lib.sh"
base=$(cd "$(dirname "$0")/base" && pwd)
ext=$("$BIN/pg_config" --sharedir)/extension
cp "$base"/pg_turbovec--*.sql "$ext/"
trap 'for f in "$base"/*.sql; do rm -f "$ext/$(basename "$f")"; done' EXIT

# Every object the extension owns, with its definition, one per line.
catalog() { # catalog <database>
    q -d "$1" <<'SQL'
SET search_path = pg_catalog;
CREATE TEMP TABLE m AS SELECT d.classid, d.objid, d.objsubid FROM pg_depend d
  JOIN pg_extension e ON d.refclassid = 'pg_extension'::regclass AND d.refobjid = e.oid
 WHERE d.deptype = 'e' AND e.extname = 'pg_turbovec';
SELECT pg_describe_object(classid, objid, objsubid) FROM m
UNION ALL
SELECT rtrim(regexp_replace(pg_get_functiondef(p.oid), '\s+', ' ', 'g')) FROM pg_proc p JOIN m ON m.objid = p.oid AND m.classid = 'pg_proc'::regclass
 WHERE p.prokind <> 'a'
UNION ALL
SELECT format('aggregate %s: %s %s %s %s %s %s', a.aggfnoid::regprocedure, a.aggtransfn, a.aggfinalfn, a.aggcombinefn,
              a.aggserialfn, a.aggdeserialfn, a.aggtranstype::regtype)
  FROM pg_aggregate a JOIN m ON m.objid = a.aggfnoid AND m.classid = 'pg_proc'::regclass
UNION ALL
SELECT format('operator %s: %s commutator %s negator %s', o.oid::regoperator, o.oprcode, o.oprcom::regoper, o.oprnegate::regoper)
  FROM pg_operator o JOIN m ON m.objid = o.oid AND m.classid = 'pg_operator'::regclass
UNION ALL
SELECT format('cast %s to %s: %s %s', c.castsource::regtype, c.casttarget::regtype, c.castfunc::regprocedure, c.castcontext)
  FROM pg_cast c JOIN m ON m.objid = c.oid AND m.classid = 'pg_cast'::regclass
UNION ALL
SELECT format('opclass %s: type %s default %s', c.opcname, c.opcintype::regtype, c.opcdefault)
  FROM pg_opclass c JOIN m ON m.objid = c.oid AND m.classid = 'pg_opclass'::regclass
UNION ALL
SELECT format('%s: operator %s %s order by %s', f.opfname, a.amopstrategy, a.amopopr::regoperator, a.amopsortfamily <> 0)
  FROM pg_amop a JOIN pg_opfamily f ON f.oid = a.amopfamily JOIN pg_am am ON am.oid = f.opfmethod AND am.amname = 'turbovec'
UNION ALL
SELECT format('%s: support %s %s (%s, %s)', f.opfname, a.amprocnum, a.amproc::regprocedure, a.amproclefttype::regtype, a.amprocrighttype::regtype)
  FROM pg_amproc a JOIN pg_opfamily f ON f.oid = a.amprocfamily JOIN pg_am am ON am.oid = f.opfmethod AND am.amname = 'turbovec'
UNION ALL
SELECT format('column %s.%s %s not null %s', a.attrelid::regclass, a.attname, a.atttypid::regtype, a.attnotnull)
  FROM pg_attribute a JOIN m ON m.objid = a.attrelid AND m.classid = 'pg_class'::regclass WHERE a.attnum > 0
UNION ALL
SELECT 'version ' || extversion FROM pg_extension WHERE extname = 'pg_turbovec';
SQL
}
mkdb() { # mkdb <name> <create extension clause>
    q -c "DROP DATABASE IF EXISTS $1" -c "CREATE DATABASE $1"
    q -d "$1" -c "CREATE EXTENSION pg_turbovec $2"
}
# Differences already released; an upgrade script that repairs one removes it
# here.  turbovec_dump_id0 (a diagnostic) entered the install script in 1.29.4
# with no upgrade script.  The 2.4.0--2.5.0 script declares nearest_partitions
# with another result type and PARALLEL SAFE, which its source is not.
known() { # known <version>
    local def="CREATE OR REPLACE FUNCTION turbovec"
    if [ "$1" = 1.28.3 ]; then
        echo "< $def.turbovec_dump_id0(index oid) RETURNS TABLE(slot bigint, id bigint, prev_id bigint, next_id bigint) LANGUAGE c STRICT AS '\$libdir/pg_turbovec', \$function\$turbovec_dump_id0_wrapper\$function\$"
        echo "< function turbovec.turbovec_dump_id0(oid)"
    fi
    local args="parent oid, query turbovec.vector, k_partitions integer, metric text DEFAULT '<=>'::text"
    local body="AS '\$libdir/pg_turbovec', \$function\$nearest_partitions_wrapper\$function\$"
    echo "< $def.nearest_partitions($args) RETURNS TABLE(partition oid) LANGUAGE c STABLE STRICT $body"
    echo "> $def.nearest_partitions($args) RETURNS SETOF oid LANGUAGE c STABLE PARALLEL SAFE STRICT $body"
}
failed=0
mkdb up_fresh ""
catalog up_fresh | LC_ALL=C sort > "$E2E_DIR/up_fresh.txt"

for f in "$base"/pg_turbovec--*.sql; do
    v=$(basename "$f" .sql)
    v=${v#pg_turbovec--}
    mkdb up_old "VERSION '$v'"
    q -d up_old -c "CREATE TABLE u (id int PRIMARY KEY, emb turbovec.vector)" \
      -c "INSERT INTO u SELECT g, $(cvec g g) FROM generate_series(1, 200) g" \
      -c "CREATE INDEX u_idx ON u USING turbovec (emb turbovec.vec_cosine_ops) WITH (bit_width = 4)" \
      -c "ALTER EXTENSION pg_turbovec UPDATE"
    q -d up_old -c "INSERT INTO u VALUES (201, $(cvec 201 201))"
    PGDATABASE=up_old expect "$v: rows findable after the update" "$(PGDATABASE=up_old found u 1 100 200 201)" "1 100 200 201"
    catalog up_old | LC_ALL=C sort > "$E2E_DIR/up_$v.txt"
    # < only in a fresh install, > only in the updated one.
    got=$(diff "$E2E_DIR/up_fresh.txt" "$E2E_DIR/up_$v.txt" | grep '^[<>]' | LC_ALL=C sort || true)
    want=$(known "$v" | LC_ALL=C sort)
    if [ "$got" != "$want" ]; then
        echo "$v: updated and fresh catalogs differ (< fresh, > updated) other than as known:"
        diff <(echo "$want") <(echo "$got") || true
        failed=1
    fi
done
q -c "DROP DATABASE up_old" -c "DROP DATABASE up_fresh"
exit $failed
