# Which index does the planner pick when HNSW and turbovec index the same rows?
P="psql -h /tmp -p 5518 postgres -XAt"
$P -c "SET maintenance_work_mem='16GB'" -c "SET max_parallel_maintenance_workers=15" -c "CREATE INDEX IF NOT EXISTS items_hnsw ON items USING hnsw (embedding vector_cosine_ops)" -c "SELECT pg_size_pretty(pg_relation_size('items_hnsw'))"
$P -c "EXPLAIN SELECT id FROM items ORDER BY embedding <=> (SELECT v FROM q WHERE qid=1) LIMIT 10" 
$P -c "EXPLAIN SELECT id FROM items ORDER BY embedding <=> (SELECT v FROM q WHERE qid=-1) LIMIT 10" -c "SELECT count(*) FROM (SELECT id FROM items ORDER BY embedding <=> (SELECT v FROM q WHERE qid=-1) LIMIT 10) s"
echo PLAN_DONE
