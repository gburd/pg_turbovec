# Memory of one INSERT of TOASTed 1536-d vectors, by library version (turbovec.vector column, so 2.19.0 can run it).
B=/usr/lib/postgresql/18/bin; L=$($B/pg_config --pkglibdir); P="psql -h /tmp -p 5518 postgres -XAtq"
use() { cp ~/so/$1.so $L/pg_turbovec.so.tmp && mv $L/pg_turbovec.so.tmp $L/pg_turbovec.so; }
$P -c "DROP TABLE IF EXISTS src, im" -c "CREATE TABLE src (id int, emb turbovec.vector)" -c "ALTER TABLE src ALTER emb SET STORAGE EXTERNAL" \
 -c "INSERT INTO src SELECT g, ('['||(SELECT string_agg(sin(g*0.37+s)::real::text,',') FROM generate_series(1,1536) s)||']')::turbovec.vector FROM generate_series(1,20000) g"
$P -c "CREATE OR REPLACE FUNCTION memt() RETURNS trigger LANGUAGE plpgsql AS \$\$ BEGIN RAISE NOTICE '% MB in ExecutorState', (SELECT max(total_bytes)/1048576 FROM pg_backend_memory_contexts WHERE name='ExecutorState'); RETURN NULL; END \$\$"
for v in 2.19.0 2.20.0; do use $v; echo "== $v"; $P -c "CREATE TABLE im (LIKE src)" -c "CREATE INDEX ON im USING turbovec (emb turbovec.vec_cosine_ops)" -c "CREATE TRIGGER m AFTER INSERT ON im EXECUTE FUNCTION memt()" -c "INSERT INTO im SELECT * FROM src" -c "DROP TABLE im"; done
$P -c "DROP TABLE src" -c "DROP FUNCTION memt"; use 2.20.0
