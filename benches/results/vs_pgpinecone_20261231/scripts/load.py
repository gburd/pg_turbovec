"""Load wiki_dpr 1M x 768 with filter columns, queries and exact filtered truth, using pg_pinecone's own dataset, filter and ground-truth code."""
import sys, os; os.environ.setdefault('PG_PINECONE_BENCH_DATA', '/data/bdata')
sys.path.insert(0, "/data/pg_pinecone/bench/vector")
import numpy as np, psycopg
from pgvector.psycopg import register_vector
from harness import datasets as ds, groundtruth as gt, loader
SEED, NC = 42, 1000
d = ds.real_dataset("wikidpr_768d_1m.npz", 1000000, 768, NC, 500, 160, SEED)
specs = [dict(selectivity=s, mode=m) for m in ("correlated", "uncorrelated") for s in (0.01, 0.10)] + [dict(selectivity=0.001, mode="uncorrelated")]
conn = psycopg.connect("host=/tmp port=5518 dbname=postgres", autocommit=True)
conn.execute("CREATE EXTENSION IF NOT EXISTS vector"); register_vector(conn)
print(loader.create_and_load(conn, "items", d.vectors, d.cluster_ids, specs, SEED, NC), flush=True)
conn.execute("DROP TABLE IF EXISTS q; CREATE TABLE q (w text, qid int, v vector(768), PRIMARY KEY (w, qid))")
conn.execute("DROP TABLE IF EXISTS truth; CREATE TABLE truth (w text, f text, qid int, ids bigint[], dists float8[])")
def put(w, f, Q, ids, dist):
    with conn.cursor() as c:
        for i in range(len(Q)):
            c.execute("INSERT INTO truth VALUES (%s,%s,%s,%s,%s)", (w, f, i, [int(x) for x in ids[i]], [float(x) for x in dist[i]]))
def putq(w, Q):
    with conn.cursor() as c:
        for i in range(len(Q)): c.execute("INSERT INTO q VALUES (%s,%s,%s)", (w, i, Q[i]))
putq("out", d.queries)
put("out", "none", d.queries, *gt.brute_force_topk(d.queries, d.vectors, 100, "cosine"))
for s in specs:
    m = ds.assign_filter_values(d.cluster_ids, NC, s["selectivity"], s["mode"], SEED); rows = np.nonzero(m)[0]
    f = loader.filter_eq_column_name(s["selectivity"], s["mode"]); print(f, len(rows), flush=True)
    put("out", f, d.queries, *gt.brute_force_topk(d.queries, d.vectors[rows], 100, "cosine", row_ids=rows))
    if s["mode"] == "correlated":
        ch = np.nonzero(ds.correlated_chosen_clusters(d.cluster_ids, NC, s["selectivity"], SEED))[0]
        Q, _, info = ds.sample_region_queries_real(d, ch, 500, 160, 7); print(info, flush=True)
        w = f"in_{int(s['selectivity']*1000):04d}"; putq(w, Q)
        put(w, f, Q, *gt.brute_force_topk(Q, d.vectors[rows], 100, "cosine", row_ids=rows))
conn.execute("CREATE EXTENSION IF NOT EXISTS pg_turbovec")
conn.execute("DROP TABLE IF EXISTS items_tv")
cols = [r[0] for r in conn.execute("SELECT attname FROM pg_attribute WHERE attrelid='items'::regclass AND attnum>0 AND attname LIKE '%\\_eq' ORDER BY attnum")]
conn.execute(f"CREATE TABLE items_tv AS SELECT id, embedding::real[]::turbovec.vector AS embedding, cluster_id, {', '.join(cols)} FROM items ORDER BY id")
conn.execute("ALTER TABLE items_tv ADD PRIMARY KEY (id)")
conn.execute("VACUUM ANALYZE items_tv")
conn.execute("VACUUM ANALYZE items"); conn.execute("ANALYZE q")
print("LOAD_DONE", flush=True)
