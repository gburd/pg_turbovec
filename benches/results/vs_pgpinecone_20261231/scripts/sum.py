import json,collections
R=[json.loads(l) for l in open("raw/results_final.jsonl")]
G=collections.OrderedDict([("pg_pinecone 0.16.0",["pin-a","pin-b","pin-c","pin-d"]),("2.19.0 in memory",["final-mem-a","final-mem-b"]),("2.19.0 default",["final-ooc-a","final-ooc-b"]),("2.18.0 in memory",["v218-mem"]),("2.18.0 default",["v218-ooc"]),("hnsw ef 40",["hnsw-ef40"]),("hnsw ef 160",["hnsw-ef160"])])
C=[("filt_uncorrelated_0001_eq = 1","out"),("filt_uncorrelated_0010_eq = 1","out"),("filt_correlated_0010_eq = 1","out"),("filt_correlated_0010_eq = 1","in_0010"),("filt_uncorrelated_0100_eq = 1","out"),("filt_correlated_0100_eq = 1","out"),("filt_correlated_0100_eq = 1","in_0100"),("true","out")]
for nc in (1,16):
    print("clients",nc)
    for c,w in C:
        for g,L in G.items():
            X=[r for r in R if r["label"] in L and r["cond"]==c and r["w"]==w and r["clients"]==nc]
            if X: print(f'{c[5:22]:18}{w:8}{g:20} n={len(X)} rec={X[0]["recall"]:.3f} p50={min(r["p50"] for r in X):.1f}-{max(r["p50"] for r in X):.1f} p99={min(r["p99"] for r in X):.1f}-{max(r["p99"] for r in X):.1f} qps={min(r["qps"] for r in X):.0f}-{max(r["qps"] for r in X):.0f}')
