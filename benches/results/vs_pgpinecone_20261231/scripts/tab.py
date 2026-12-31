import json,sys
R=[json.loads(l) for l in open(sys.argv[1] if len(sys.argv)>1 else "/data/results.jsonl")]
for r in sorted(R,key=lambda r:(r["cond"],r["w"],r["clients"],r["label"])):
    print(f'{r["cond"].replace("filt_","").replace("_eq = 1",""):18} {r["w"]:8} c={r["clients"]:<3} {r["label"]:46} rec={r["recall"]:.3f} qps={r["qps"]:<8} p50={r["p50"]:<7} p99={r["p99"]:<7} {r["mode"] or ""}')
