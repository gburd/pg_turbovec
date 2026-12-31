# Upstream #569: parallel out-of-core scans on the staged (planes) route, with writes in between.
P="psql -h /tmp -p 5518 postgres -XAt"; grep -o -m1 -w avx512_vbmi /proc/cpuinfo
$P -c "SET maintenance_work_mem='16GB'" -c "DROP INDEX IF EXISTS rx, dl" -c "CREATE INDEX dl ON items USING turbovec (embedding vector_cosine_ops) WITH (lists=100)"
for r in $(seq 1 10); do for ooc in on off; do timeout 120 $P -c "SET enable_seqscan=off" -c "SET turbovec.scan_parallelism=8" -c "SET turbovec.out_of_core=$ooc" -c "SET turbovec.probes=100" \
 -c "INSERT INTO items SELECT 2000000+$r*100+qid, v FROM q WHERE qid<50" -c "SELECT count(*) FROM q, LATERAL (SELECT id FROM items ORDER BY embedding <=> q.v LIMIT 10) s WHERE qid < 40" | tr '\n' ' '; echo "round $r ooc=$ooc rc=${PIPESTATUS[0]}"; done; done
$P -c "DELETE FROM items WHERE id>=2000000" -c "DROP INDEX dl" -c "VACUUM items"; echo DEAD_DONE
