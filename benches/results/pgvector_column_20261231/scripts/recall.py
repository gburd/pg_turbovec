"""recall.py TABLE COLUMN CASTEXPR LABEL OPS... : builds a flat index per opclass and measures recall@10 against exact truth on unnormalised 768-d vectors."""
import sys, time, psycopg
from pgvector.psycopg import register_vector
table, expr, cast, label = sys.argv[1:5]; specs = [s.split("=") for s in sys.argv[5:]]
c = psycopg.connect("host=/tmp port=5518 dbname=postgres", autocommit=True); register_vector(c)
c.execute("SET search_path=public,turbovec; SET maintenance_work_mem='16GB'; SET enable_seqscan=off")
op = {"cosine": "<=>", "l2": "<->", "ip": "<#>"}
qs = c.execute("SELECT qid, v FROM q ORDER BY qid LIMIT 200").fetchall()
for metric, ops, *rest in specs:
    c.execute("DROP INDEX IF EXISTS rx"); t = time.time()
    c.execute(f"CREATE INDEX rx ON {table} USING turbovec ({expr} {ops}) WITH (bit_width=4)"); b = time.time() - t
    truth = dict(c.execute("SELECT qid, ids[1:10] FROM truth WHERE metric=%s", (metric,)).fetchall())
    for sk in (32, 100, 400):
        c.execute(f"SET turbovec.search_k={sk}"); hit = 0; lat = []
        sql = f"SELECT id FROM {table} ORDER BY {expr.strip('()') if expr[0] != '(' else expr[1:-1]} OPERATOR({'turbovec' if cast else 'public'}.{op[metric]}) %s{cast} LIMIT 10"
        for qid, v in qs:
            t = time.time(); r = [x[0] for x in c.execute(sql, (v,), prepare=True).fetchall()]; lat.append(time.time() - t)
            hit += len(set(r) & set(truth[qid]))
        lat.sort(); print(f"{label} {metric} build={b:.0f}s search_k={sk} recall@10={hit/len(qs)/10:.4f} p50={lat[len(lat)//2]*1e3:.2f}ms", flush=True)
    print(c.execute("EXPLAIN " + sql, (qs[0][1],)).fetchall()[0:3] and [r[0][:110] for r in c.execute("EXPLAIN " + sql, (qs[0][1],)).fetchall()][:2], flush=True)
