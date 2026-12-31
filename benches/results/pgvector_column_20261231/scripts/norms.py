"""Recall@10 on 200k real vectors whose lengths are spread log-normally by sigma: turbovec at default settings against HNSW."""
import os, sys; os.environ.setdefault("PG_PINECONE_BENCH_DATA", "/data/bdata"); sys.path.insert(0, "/data/pg_pinecone/bench/vector")
import numpy as np, psycopg
from pgvector.psycopg import register_vector
from harness import groundtruth as gt
z = np.load("/data/bdata/vector/datasets_cache/wikidpr_768d_1m.npz"); V, Q = z["vectors"][:200000], z["queries"][:100]
U = V / np.linalg.norm(V, axis=1, keepdims=True); rng = np.random.default_rng(1); g = rng.standard_normal(len(V)).astype(np.float32); Q = Q / np.linalg.norm(Q, axis=1, keepdims=True)
c = psycopg.connect("host=/tmp port=5518 dbname=postgres", autocommit=True); c.execute("SELECT turbovec.enable_pgvector()"); register_vector(c)
c.execute("SET maintenance_work_mem='8GB'; SET max_parallel_maintenance_workers=15; SET enable_seqscan=off")
for sigma in (0, 0.05, 0.1, 0.2, 0.5, 1.0):
    X = (U * np.exp(sigma * g)[:, None]).astype(np.float32); n = np.linalg.norm(X, axis=1)
    c.execute("DROP TABLE IF EXISTS nm; CREATE TABLE nm (id int, emb vector(768)); ALTER TABLE nm ALTER emb SET STORAGE PLAIN")
    with c.cursor().copy("COPY nm FROM STDIN WITH (FORMAT BINARY)") as cp:
        cp.set_types(["int4", "vector"])
        for i in range(len(X)): cp.write_row((i, X[i]))
    c.execute("VACUUM ANALYZE nm")
    for m, op in (("l2", "<->"), ("ip", "<#>")):
        ids, _ = gt.brute_force_topk(Q, X, 10, m); out = []
        for name, pre, idx in (("turbovec", "on", f"USING turbovec (emb vector_{m}_ops)"), ("turbovec normalize=off", "off", f"USING turbovec (emb vector_{m}_ops)"), ("hnsw", "on", f"USING hnsw (emb vector_{m}_ops)")):
            c.execute(f"SET turbovec.normalize_on_insert={pre}"); c.execute("DROP INDEX IF EXISTS nmi"); c.execute(f"CREATE INDEX nmi ON nm {idx}"); hit = 0
            for sk in ((None, 400) if "turbovec" in name else (None,)):
                c.execute(f"SET turbovec.search_k={sk}" if sk else "RESET turbovec.search_k"); hit = 0
                assert "nmi" in str(c.execute(f"EXPLAIN SELECT id FROM nm ORDER BY emb {op} %s LIMIT 10", (Q[0],)).fetchall())
                for i in range(len(Q)): hit += len({r[0] for r in c.execute(f"SELECT id FROM nm ORDER BY emb {op} %s LIMIT 10", (Q[i],))} & {int(x) for x in ids[i]})
                out.append(f"{name}{'' if sk is None else ' search_k=400'} {hit/len(Q)/10:.3f}")
        print(f"sigma={sigma} p1..p99 length {np.percentile(n,1):.2f}..{np.percentile(n,99):.2f} {m}: " + ", ".join(out), flush=True)
c.execute("DROP TABLE nm"); print("NORMS_DONE")
