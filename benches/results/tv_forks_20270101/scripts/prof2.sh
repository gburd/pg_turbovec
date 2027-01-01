P="psql -h /tmp -p 5518 postgres -XAtq"; L=$(/usr/lib/postgresql/18/bin/pg_config --pkglibdir)/pg_turbovec.so; cp ~/so/both.so $L.tmp && mv $L.tmp $L
$P -c "SET maintenance_work_mem='16GB'" -c "CREATE INDEX IF NOT EXISTS pr ON items USING turbovec (embedding vector_cosine_ops) WITH (lists=1000)"
sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y -q libc6-dbg >/dev/null 2>&1
for pr in 16 64; do echo "== probes $pr"
echo "SET enable_seqscan=off; SET turbovec.probes=$pr; DO \$\$ DECLARE r record; BEGIN FOR i IN 1..6 LOOP FOR r IN SELECT v FROM q LOOP PERFORM id FROM items ORDER BY embedding <=> r.v LIMIT 10; END LOOP; END LOOP; END \$\$;" > /tmp/q.sql
timeout 40 $P -f /tmp/q.sql >/dev/null 2>&1 & sleep 3; pid=$(pgrep -f 'postgres: .*\[local\] DO' | head -1); sudo -n perf record -q -F 499 -g -p $pid -o /tmp/perf.data -- sleep 10 >/dev/null 2>&1
sudo -n perf report -i /tmp/perf.data --no-children -g none --percent-limit 1.5 --stdio 2>/dev/null | grep -v '^#' | grep -v '^$' | cut -c1-130 | head -18; $P -c "SELECT pg_cancel_backend($pid)" >/dev/null; wait; done; echo PROF_DONE
