set -x; B=/usr/lib/postgresql/18/bin; . ~/.cargo/env; P="psql -h /tmp -p 5518 postgres -XAt"; L=$($B/pg_config --pkglibdir)
cd ~/tv220; $B/pg_ctl -D /data/pg18 -w stop -m fast
cargo pgrx install --release --pg-config $B/pg_config --no-default-features --features pg18 >~/i220.log 2>&1 || { tail -20 ~/i220.log; exit 1; }
cp $L/pg_turbovec.so ~/so/2.20.0.so; $B/pg_ctl -D /data/pg18 -l /data/pg.log -w start
$P -c "ALTER EXTENSION pg_turbovec UPDATE" -c "SELECT turbovec.enable_pgvector()" -c "SELECT extversion FROM pg_extension WHERE extname='pg_turbovec'"
R="/data/venv/bin/python $HOME/recall.py"
# HNSW stays: the planner's choice with both present is printed first.
$P -c "SET maintenance_work_mem='16GB'" -c "CREATE INDEX both_tv ON items USING turbovec (embedding vector_cosine_ops)"
for sk in 32; do $P -c "EXPLAIN SELECT id FROM items ORDER BY embedding <=> (SELECT v FROM q WHERE qid=1) LIMIT 10" -c "SET enable_seqscan=on" ; done
$P -c "DROP INDEX both_tv" -c "ALTER TABLE items RENAME TO items_x" -c "DROP INDEX items_hnsw" -c "ALTER TABLE items_x RENAME TO items"
for i in 1 2; do
$R items embedding "" direct-2.20 cosine=vector_cosine_ops l2=vector_l2_ops ip=vector_ip_ops
$R items "(embedding::real[]::turbovec.vector)" "::real[]::turbovec.vector" expr-2.20 cosine=vec_cosine_ops
$R items_tv embedding "::real[]::turbovec.vector" native-2.20 cosine=vec_cosine_ops
done
echo AB_DONE
