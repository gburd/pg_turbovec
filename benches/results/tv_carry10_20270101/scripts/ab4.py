"""ab2.py LIB...: p50/p95 and result digests of turbovec queries on 1M x 768, by library. Interleaved rounds, one client, one new session per cell."""
import sys, time, subprocess, hashlib, collections, psycopg
from pgvector.psycopg import register_vector
L = subprocess.check_output(["/usr/lib/postgresql/18/bin/pg_config", "--pkglibdir"], text=True).strip() + "/pg_turbovec.so"
def use(v): subprocess.check_call(f"cp ~/so/{v}.so {L}.tmp && mv {L}.tmp {L}", shell=True)
def conn():
    c = psycopg.connect("host=/tmp port=5518 dbname=postgres", autocommit=True); register_vector(c)
    c.execute("SET enable_seqscan=off; SET maintenance_work_mem='16GB'"); return c
use("C"); c = conn(); c.execute("SELECT turbovec.enable_pgvector()")
c.execute("ALTER TABLE items ADD COLUMN IF NOT EXISTS t int"); 
if c.execute("SELECT count(*) FROM items WHERE t IS NULL").fetchone()[0]: c.execute("UPDATE items SET t = (id * 2654435761) % 100"); c.execute("VACUUM FULL ANALYZE items"); c.execute("CREATE INDEX items_t ON items (t)")
idx = {"ivf4": "(embedding vector_cosine_ops, t) WITH (lists=1000)", "ivf2": "(embedding vector_cosine_ops) WITH (lists=1000, bit_width=2)"}
qs = c.execute("SELECT qid, v FROM q ORDER BY qid LIMIT 300").fetchall(); truth = dict(c.execute("SELECT qid, ids[1:10] FROM truth WHERE metric='cosine'").fetchall())
cells = {"ivf4": [("default (out of core)", "", ""), ("default, 8 probes", "", "turbovec.probes=8"), ("1% filter, default", "WHERE t = 7", "")], "ivf2": [("default (out of core)", "", "")]}
for n in (2000, 10000, 30000):
    c.execute(f"DROP TABLE IF EXISTS small; CREATE TABLE small AS SELECT * FROM items WHERE id < {n}"); c.execute("ALTER TABLE small ALTER embedding SET STORAGE PLAIN"); c.execute("VACUUM FULL ANALYZE small")
    idx = {f"{n}": "(embedding vector_cosine_ops) WITH (bit_width=4)"}; cells = {f"{n}": [("flat", "WHERE true", ""), ("flat, rerank x1", "WHERE true", "turbovec.rerank_multiplier=1")]}
    for name, d in idx.items():
        c.execute("DROP INDEX IF EXISTS ab"); c.execute(f"CREATE INDEX ab ON small USING turbovec {d}"); lat = collections.defaultdict(list); dig = collections.defaultdict(set); rec = {}
        for rnd in range(4):
            for v in (("C", "B") if rnd % 2 == 0 else ("B", "C")):
                use(v)
                for cell, where, gucs in cells[name]:
                    k = conn(); gucs and k.execute("SET " + gucs); sql = f"SELECT id FROM small {where} ORDER BY embedding <=> %s LIMIT 10"
                    assert "using ab" in str(k.execute("EXPLAIN " + sql, (qs[0][1],)).fetchall())
                    for _, q in qs[:20]: k.execute(sql, (q,), prepare=True).fetchall()
                    h = hashlib.sha1(); hit = 0; ts = []
                    for qid, q in qs:
                        t = time.perf_counter(); r = [x[0] for x in k.execute(sql, (q,), prepare=True).fetchall()]; ts.append((time.perf_counter() - t) * 1e3); h.update(repr(r).encode()); hit += len(set(r) & set(truth[qid]))
                    lat[cell, v].append(ts); dig[cell].add(h.hexdigest()); rec[cell] = hit / len(qs) / 10; k.close()
        for cell, where, _ in cells[name]:
            p = lambda v, f: [sorted(ts)[int(len(ts) * f)] for ts in lat[cell, v]]
            a, b = p("C", .5), p("B", .5); print(f"{name:5} {cell:22} p50 control {min(a):6.2f}..{max(a):6.2f}  candidate {min(b):6.2f}..{max(b):6.2f} ms  x{sorted(a)[1]/sorted(b)[1]:.2f}  p95 {sorted(p('C',.95))[1]:6.2f} -> {sorted(p('B',.95))[1]:6.2f}  results {'identical' if len(dig[cell]) == 1 else 'DIFFERENT'}" + ("" if where else f"  recall {rec[cell]:.4f}"), flush=True)
c.execute("DROP TABLE small"); print("AB4_DONE")
