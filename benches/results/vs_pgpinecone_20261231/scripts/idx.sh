P="psql -X -h /tmp -p 5518 -d postgres"
t() { $P -c '\timing on' -c "$1" 2>&1 | tr '\n' ' ' | cut -c1-400; echo " :: $1"; }
for i in items items_tv; do t "ALTER TABLE $i ALTER COLUMN embedding SET STORAGE PLAIN"; done
$P -Atc "SELECT 'DROP INDEX '||indexrelid::regclass||';' FROM pg_index WHERE indrelid IN ('items'::regclass,'items_tv'::regclass) AND NOT indisprimary" | $P
t "VACUUM FULL items"; t "VACUUM FULL items_tv"; $P -c "VACUUM ANALYZE items" -c "VACUUM ANALYZE items_tv"
t "CREATE INDEX hnsw_idx ON items USING hnsw (embedding vector_cosine_ops) WITH (m=16, ef_construction=64)"
for f in correlated_0010 correlated_0100 uncorrelated_0010 uncorrelated_0100 uncorrelated_0001; do
  t "CREATE INDEX pin_$f ON items USING pinecone (embedding vector_cosine_ops, filt_${f}_eq) WITH (mode='local')"
  t "CREATE INDEX bt_$f ON items_tv (filt_${f}_eq)"
  t "CREATE INDEX tv_$f ON items_tv USING turbovec (embedding turbovec.vec_cosine_ops, filt_${f}_eq) WITH (lists=1000)"
done
$P -c "\dt+ items*" -c "\di+"
echo IDX_DONE
