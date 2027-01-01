"""ab5.py LIB...: queries on a 1M x 768 pgvector column by library; interleaved rounds, one client, a new session per cell."""
import sys, time, subprocess, hashlib, collections, psycopg
from pgvector.psycopg import register_vector
L = subprocess.check_output(["/usr/lib/postgresql/18/bin/pg_config", "--pkglibdir"], text=True).strip() + "/pg_turbovec.so"; LIBS = sys.argv[1:]
def use(v): subprocess.check_call(f"cp ~/so/{v}.so {L}.tmp && mv {L}.tmp {L}", shell=True)
def conn():
    c = psycopg.connect("host=/tmp port=5518 dbname=postgres", autocommit=True); register_vector(c)
    c.execute("SET enable_seqscan=off; SET maintenance_work_mem='16GB'"); return c
use(LIBS[0]); c = conn(); c.execute("SELECT turbovec.enable_pgvector()"); c.execute("DROP INDEX IF EXISTS pr"); c.execute("ALTER TABLE items ADD COLUMN IF NOT EXISTS t int")
if c.execute("SELECT count(*) FROM items WHERE t IS NULL").fetchone()[0]: c.execute("UPDATE items SET t = (id * 2654435761) % 100"); c.execute("VACUUM FULL ANALYZE items"); c.execute("CREATE INDEX items_t ON items (t)")
idx = {"ivf4": "(embedding vector_cosine_ops, t) WITH (lists=1000)", "ivf2": "(embedding vector_cosine_ops) WITH (lists=1000, bit_width=2)", "flat4": "(embedding vector_cosine_ops) WITH (bit_width=4)"}
qs = c.execute("SELECT qid, v FROM q ORDER BY qid LIMIT 300").fetchall(); truth = dict(c.execute("SELECT qid, ids[1:10] FROM truth WHERE metric='cosine'").fetchall())
cells = {"ivf4": [("default (out of core)", "", ""), ("default, 8 probes", "", "turbovec.probes=8"), ("default, 64 probes", "", "turbovec.probes=64"), ("1% filter, default", "WHERE t = 7", ""), ("in memory", "", "turbovec.out_of_core=off")], "ivf2": [("default (out of core)", "", "")], "flat4": [("in memory", "", "")]}
for name, d in idx.items():
    c.execute("DROP INDEX IF EXISTS ab"); c.execute(f"CREATE INDEX ab ON items USING turbovec {d}"); lat = collections.defaultdict(list); cold = collections.defaultdict(list); dig = collections.defaultdict(set); rec = {}
    for rnd in range(3):
        for v in (LIBS if rnd % 2 == 0 else LIBS[::-1]):
            use(v)
            for cell, where, gucs in cells[name]:
                k = conn(); gucs and k.execute("SET " + gucs); sql = f"SELECT id FROM items {where} ORDER BY embedding <=> %s LIMIT 10"
                assert "using ab" in str(k.execute("EXPLAIN " + sql, (qs[0][1],)).fetchall())
                t = time.perf_counter(); k.execute(sql, (qs[0][1],), prepare=True).fetchall(); cold[cell, v].append((time.perf_counter() - t) * 1e3)
                for _, q in qs[:20]: k.execute(sql, (q,), prepare=True).fetchall()
                h = hashlib.sha1(); hit = 0; ts = []
                for qid, q in qs:
                    t = time.perf_counter(); r = [x[0] for x in k.execute(sql, (q,), prepare=True).fetchall()]; ts.append((time.perf_counter() - t) * 1e3); h.update(repr(r).encode()); hit += len(set(r) & set(truth[qid]))
                lat[cell, v].append(sorted(ts)); dig[cell, v].add(h.hexdigest()); rec[cell, v] = hit / len(qs) / 10; k.close()
    for cell, where, _ in cells[name]:
        for v in LIBS:
            p = lambda f: sorted(ts[int(len(ts) * f)] for ts in lat[cell, v]); same = "same rows" if dig[cell, v] == dig[cell, LIBS[0]] and len(dig[cell, v]) == 1 else "OTHER ROWS"
            print(f"{name:5} {cell:22} {v:7} p50 {p(.5)[0]:6.2f}..{p(.5)[-1]:6.2f} (median {p(.5)[1]:6.2f})  p95 {p(.95)[1]:6.2f}  first query {sorted(cold[cell, v])[1]:7.1f} ms  {same}" + ("" if where else f"  recall {rec[cell, v]:.4f}"), flush=True)
c.execute("DROP INDEX ab"); print("AB5_DONE")
