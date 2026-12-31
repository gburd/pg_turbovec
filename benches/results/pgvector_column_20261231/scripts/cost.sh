P="psql -h /tmp -p 5518 postgres -XAt"
q() { $P "$@" 2>&1 | grep -vE '^(SET|CREATE|DROP|INSERT|SELECT [0-9]|VACUUM|NOTICE|HINT)' ; }
q -c "DROP TABLE IF EXISTS wide" -c "CREATE TABLE wide (id int, emb turbovec.vector)" \
  -c "INSERT INTO wide SELECT g, x.v FROM generate_series(1,300000) g, (SELECT ('['||string_agg((i%7+1)::text,',')||']')::turbovec.vector v FROM generate_series(1,8192) i) x" \
  -c "VACUUM ANALYZE wide" -c "SELECT pg_size_pretty(pg_relation_size('wide'))" -c "SET maintenance_work_mem='16GB'" -c "CREATE INDEX wide_tv ON wide USING turbovec (emb turbovec.vec_cosine_ops)"
for w in 0 2 8; do echo "== 8192-d, workers=$w"; q -c "SET max_parallel_workers_per_gather=$w" -c "SET min_parallel_table_scan_size=0" -c "EXPLAIN SELECT id FROM wide ORDER BY emb OPERATOR(turbovec.<=>) (SELECT emb FROM wide LIMIT 1) LIMIT 10" | grep -E 'Limit|Scan using|Seq Scan on'; done
q -c "DROP TABLE wide"
if [ "${1:-}" = hnsw ]; then
q -c "SET maintenance_work_mem='16GB'" -c "SET max_parallel_maintenance_workers=15" -c "CREATE INDEX items_hnsw ON items USING hnsw (embedding vector_cosine_ops)" -c "CREATE INDEX items_ivf ON items USING turbovec (embedding vector_cosine_ops) WITH (lists=1000)"
for w in "" "WHERE id < 500000"; do for l in 10 100; do echo "== hnsw and ivf, [$w] LIMIT $l"; q -c "EXPLAIN SELECT id FROM items $w ORDER BY embedding <=> (SELECT v FROM q WHERE qid=1) LIMIT $l" | grep -E '^Limit|Scan using items'; done; done
q -c "DROP INDEX items_hnsw"; echo "== ivf alone"; q -c "EXPLAIN SELECT id FROM items ORDER BY embedding <=> (SELECT v FROM q WHERE qid=1) LIMIT 10" | grep -E '^Limit|Scan using items'; q -c "DROP INDEX items_ivf"
fi
echo COST_DONE
