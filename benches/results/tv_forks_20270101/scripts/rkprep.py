"""Real 768-d vectors (unit length) and exact cosine neighbours, as raw files; 1M, its first 100k, and random rows as the fork's claim used."""
import numpy as np, os
z = np.load("/data/bdata/vector/datasets_cache/wikidpr_768d_1m.npz"); V, Q = z["vectors"].astype(np.float32), z["queries"][:500].astype(np.float32)
def unit(x): return (x / np.linalg.norm(x, axis=1, keepdims=True)).astype(np.float32)
V, Q = unit(V), unit(Q); os.makedirs("/data/rk", exist_ok=True)
def put(name, v, q):
    v.tofile(f"/data/rk/{name}.x"); q.tofile(f"/data/rk/{name}.q"); s = q @ v.T; p = np.argpartition(-s, 1000, axis=1)[:, :1000]; o = np.take_along_axis(p, np.argsort(-np.take_along_axis(s, p, 1), axis=1, kind="stable"), 1); o.astype(np.uint32).tofile(f"/data/rk/{name}.t")
put("wiki1m", V, Q); put("wiki100k", V[:100000], Q)
r = np.random.default_rng(0); put("rand40k", unit(r.standard_normal((40000, 128), dtype=np.float32)), unit(r.standard_normal((500, 128), dtype=np.float32)))
print("PREP_DONE")
