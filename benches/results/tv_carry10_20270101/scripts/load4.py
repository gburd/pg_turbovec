"""wiki_dpr 1M x 768 as a pgvector column (items) and a turbovec.vector column (items_tv), 500 held-out queries, exact top-100 for cosine, L2 and inner product."""
import os, sys; os.environ.setdefault("PG_PINECONE_BENCH_DATA", "/data/bdata"); sys.path.insert(0, "/data/pg_pinecone/bench/vector")
import numpy as np, psycopg
from pgvector.psycopg import register_vector
from harness import groundtruth as gt
z = np.load("/data/bdata/vector/datasets_cache/wikidpr_768d_1m.npz"); V, Q = z["vectors"], z["queries"][:500]
n = np.linalg.norm(V, axis=1); print("norms", n.min(), np.percentile(n, [1, 50, 99]), n.max(), flush=True)
c = psycopg.connect("host=/tmp port=5518 dbname=postgres", autocommit=True)
c.execute("CREATE EXTENSION IF NOT EXISTS vector; CREATE EXTENSION IF NOT EXISTS pg_turbovec"); register_vector(c)
c.execute("DROP TABLE IF EXISTS items, items_tv, q, truth")
c.execute("CREATE TABLE items (id bigint, embedding vector(768)); ALTER TABLE items ALTER COLUMN embedding SET STORAGE PLAIN")
with c.cursor().copy("COPY items FROM STDIN WITH (FORMAT BINARY)") as cp:
    cp.set_types(["int8", "vector"])
    for i in range(len(V)): cp.write_row((i, V[i]))
c.execute("CREATE TABLE items_tv (id bigint, embedding turbovec.vector); ALTER TABLE items_tv ALTER COLUMN embedding SET STORAGE PLAIN")
c.execute("INSERT INTO items_tv SELECT id, embedding::real[]::turbovec.vector FROM items ORDER BY id")
c.execute("CREATE TABLE q (qid int PRIMARY KEY, v vector(768)); CREATE TABLE truth (metric text, qid int, ids bigint[], dists float8[])")
cur = c.cursor()
for i in range(len(Q)): cur.execute("INSERT INTO q VALUES (%s,%s)", (i, Q[i]))
for m in ("cosine", "l2", "ip"):
    ids, d = gt.brute_force_topk(Q, V, 100, m)
    for i in range(len(Q)): cur.execute("INSERT INTO truth VALUES (%s,%s,%s,%s)", (m, i, [int(x) for x in ids[i]], [float(x) for x in d[i]]))
for t in ("items", "items_tv", "q"): c.execute(f"VACUUM ANALYZE {t}")
print("LOAD_DONE", flush=True)
