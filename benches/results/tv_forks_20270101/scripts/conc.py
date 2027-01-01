"""conc.py LIB...: queries a second with 1, 8 and 16 clients, default settings, IVF 4-bit lists=1000, by library, interleaved."""
import sys, time, subprocess, multiprocessing as mp, psycopg
from pgvector.psycopg import register_vector
L = subprocess.check_output(["/usr/lib/postgresql/18/bin/pg_config", "--pkglibdir"], text=True).strip() + "/pg_turbovec.so"
def use(v): subprocess.check_call(f"cp ~/so/{v}.so {L}.tmp && mv {L}.tmp {L}", shell=True)
def conn():
    c = psycopg.connect("host=/tmp port=5518 dbname=postgres", autocommit=True); register_vector(c); c.execute("SET enable_seqscan=off; SET maintenance_work_mem='16GB'"); return c
def work(i, bar, out):
    c = conn(); qs = [r[0] for r in c.execute("SELECT v FROM q ORDER BY qid").fetchall()]; s = "SELECT id FROM items ORDER BY embedding <=> %s LIMIT 10"
    for q in qs[:20]: c.execute(s, (q,), prepare=True).fetchall()
    bar.wait(); n = 0; t = time.time()
    while time.time() - t < 10: c.execute(s, (qs[(i * 37 + n) % len(qs)],), prepare=True).fetchall(); n += 1
    out.put(n / (time.time() - t))
c = conn(); c.execute("DROP INDEX IF EXISTS pr, ab"); use(sys.argv[1]); c = conn(); c.execute("CREATE INDEX pr ON items USING turbovec (embedding vector_cosine_ops) WITH (lists=1000)")
for n in (1, 8, 16):
    r = {v: [] for v in sys.argv[1:]}
    for rnd in range(2):
        for v in (sys.argv[1:] if rnd == 0 else sys.argv[:0:-1]):
            use(v); bar, out = mp.Barrier(n), mp.Queue(); ps = [mp.Process(target=work, args=(i, bar, out)) for i in range(n)]; [p.start() for p in ps]; r[v].append(sum(out.get() for _ in ps)); [p.join() for p in ps]
    print(n, "clients:", {v: [round(x) for x in x_] for v, x_ in r.items()}, flush=True)
c.execute("DROP INDEX pr"); print("CONC_DONE")
