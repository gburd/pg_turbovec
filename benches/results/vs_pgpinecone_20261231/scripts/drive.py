"""drive.py <label> <system> <clients,..> <workload:filter:cond> ... -- <GUC=value> ...   Appends one JSON line per point to /data/results.jsonl."""
import sys, json, time, multiprocessing as mp, numpy as np, psycopg
sys.path.insert(0, "/data/pg_pinecone/bench/vector")
from pgvector.psycopg import register_vector
from harness.groundtruth import recall_at_k
DSN = "host=/tmp port=5518 dbname=postgres"
SECS = 8
def conn(gucs):
    c = psycopg.connect(DSN, autocommit=True, prepare_threshold=None); register_vector(c)
    c.execute("LOAD 'vector'"); c.execute("LOAD 'pg_turbovec'"); c.execute("LOAD 'pg_pinecone'")
    for g in gucs:
        k, v = g.split("=", 1); c.execute(f"SET {k} = {v}")
    return c
def sql(system, cond):
    t = "items_tv" if system == "tv" else "items"
    op, ty = ("OPERATOR(turbovec.<=>)", "turbovec.vector") if system == "tv" else ("<=>", "vector")
    return f"SELECT id FROM {t} WHERE {cond} ORDER BY embedding {op} %s::{ty} LIMIT 10"
def worker(system, cond, gucs, Q, mine, bar, out):
    c = conn(gucs); s = sql(system, cond)
    for i in mine[:20]: c.execute(s, (Q[i],)).fetchall()
    bar.wait(); lat = []; res = {}; t0 = time.perf_counter(); n = 0
    while time.perf_counter() - t0 < SECS or n < len(mine):
        i = mine[n % len(mine)]; a = time.perf_counter(); r = c.execute(s, (Q[i],)).fetchall(); lat.append(time.perf_counter() - a)
        res.setdefault(i, [x[0] for x in r]); n += 1
        if time.perf_counter() - t0 > 60: break
    out.put((res, lat, n / (time.perf_counter() - t0)))
def main():
    a = sys.argv[1:]; k = a.index("--"); label, system, clients = a[:3]; wl = a[3:k]; gucs = a[k + 1:]
    c = conn(gucs)
    for w in wl:
        q, f, cond = w.split(":", 2)
        # Only the index under test is visible to the planner.
        key = {"tv": "tv_", "pin": "pin_", "hnsw": "hnsw_idx"}[system] + ("" if system == "hnsw" else (f if f != "none" else "filt_uncorrelated_0100_eq")[5:-3])
        c.execute("UPDATE pg_index i SET indisvalid = (c.relname = %s) FROM pg_class c JOIN pg_am a ON a.oid = c.relam WHERE c.oid = i.indexrelid AND a.amname IN ('turbovec', 'pinecone', 'hnsw')", (key,))
        assert c.execute("SELECT count(*) FROM pg_index WHERE indexrelid = %s::regclass AND indisvalid", (key,)).fetchone()[0] == 1
        Q = [r[0] for r in c.execute("SELECT v FROM q WHERE w=%s ORDER BY qid", (q,))]
        if system == "tv": Q = ["[" + ",".join(repr(float(x)) for x in v.to_numpy()) + "]" for v in Q]
        T = c.execute("SELECT ids, dists FROM truth WHERE w=%s AND f=%s ORDER BY qid", (q, f)).fetchall()
        plan = "\n".join(r[0] for r in c.execute("EXPLAIN (COSTS OFF) " + sql(system, cond), (Q[0],)))
        node = next((l.strip() for l in plan.split("\n") if "Scan" in l), "?")
        mode = None
        if system == "tv":
            c.execute(sql(system, cond), (Q[0],)).fetchall(); mode = c.execute("SELECT mode, matches, probes FROM turbovec.last_filter_mode()").fetchone()
        if system == "pin":
            c.execute(sql(system, cond), (Q[0],)).fetchall(); mode = c.execute("SELECT pinecone.last_scan_mode()").fetchone()
        for nc in map(int, clients.split(",")):
            bar, out = mp.Barrier(nc), mp.Queue()
            ps = [mp.Process(target=worker, args=(system, cond, gucs, Q, list(range(j, len(Q), nc)), bar, out)) for j in range(nc)]
            [p.start() for p in ps]; R = [out.get() for _ in ps]; [p.join() for p in ps]
            res = {}; [res.update(r[0]) for r in R]; lat = np.array(sum((r[1] for r in R), [])) * 1e3
            rec = np.mean([recall_at_k(v, np.array(T[i][0]), 10, np.array(T[i][1])) for i, v in res.items()])
            assert key in node, plan
            o = dict(label=label, sys=system, w=q, cond=cond, clients=nc, recall=round(float(rec), 4), n=len(res), qps=round(sum(r[2] for r in R), 1), p50=round(float(np.percentile(lat, 50)), 2), p95=round(float(np.percentile(lat, 95)), 2), p99=round(float(np.percentile(lat, 99)), 2), node=node, mode=mode, gucs=gucs)
            open("/data/results.jsonl", "a").write(json.dumps(o) + "\n"); print(json.dumps(o), flush=True)
main()
