# prof.sh <label>: profile a default out-of-core IVF scan inside PostgreSQL.
P="psql -h /tmp -p 5518 postgres -XAtq"; command -v perf >/dev/null || sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y -q linux-tools-common linux-tools-$(uname -r) >/dev/null 2>&1
$P -c "SELECT turbovec.enable_pgvector()" -c "SET maintenance_work_mem='16GB'" -c "CREATE INDEX IF NOT EXISTS pr ON items USING turbovec (embedding vector_cosine_ops) WITH (lists=1000)" -c "SHOW turbovec.probes"
cat > /tmp/q.sql <<'S'
SET enable_seqscan=off;
DO $$ DECLARE r record; BEGIN FOR i IN 1..3 LOOP FOR r IN SELECT v FROM q LOOP PERFORM id FROM items ORDER BY embedding <=> r.v LIMIT 10; END LOOP; END LOOP; END $$;
S
$P -f /tmp/q.sql & sleep 3; pid=$(pgrep -f 'postgres: .*\[local\] DO' | head -1); sudo -n perf record -q -F 499 -g -p $pid -o /tmp/perf.data -- sleep 12 >/dev/null 2>&1; wait
sudo -n perf report -i /tmp/perf.data --no-children -g none --percent-limit 0.8 --stdio 2>/dev/null | grep -v '^#' | grep -v '^$' | cut -c1-150 | head -24; echo PROF_DONE
