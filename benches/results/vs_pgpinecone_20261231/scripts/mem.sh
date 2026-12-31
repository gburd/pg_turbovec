. ~/defs.sh; cd ~; cat > mem.py <<'P'
import sys
src=open("/home/ubuntu/drive.py").read().replace("\nmain()\n","\n"); exec(src)
for label,system,g in [("pg_pinecone","pin",[]),("turbovec default","tv",[]),("turbovec in memory","tv",["turbovec.out_of_core=off"]),("hnsw","hnsw",[])]:
    c=conn(["enable_seqscan=off","enable_sort=off"]+g); key={"tv":"tv_uncorrelated_0100","pin":"pin_uncorrelated_0100","hnsw":"hnsw_idx"}[system]
    c.execute("UPDATE pg_index i SET indisvalid = (c.relname = %s) FROM pg_class c JOIN pg_am a ON a.oid = c.relam WHERE c.oid = i.indexrelid AND a.amname IN ('turbovec', 'pinecone', 'hnsw')",(key,))
    Q=[r[0] for r in c.execute("SELECT v FROM q WHERE w='out' ORDER BY qid LIMIT 100")]
    if system=="tv": Q=["["+",".join(repr(float(x)) for x in v.to_numpy())+"]" for v in Q]
    for x in Q: c.execute(sql(system,"true"),(x,)).fetchall()
    pid=c.execute("SELECT pg_backend_pid()").fetchone()[0]
    print(label,[l.split()[1] for l in open(f"/proc/{pid}/status") if l.startswith("RssAnon")][0],"kB RssAnon",flush=True); c.close()
P
$PY mem.py
