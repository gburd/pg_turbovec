import json, subprocess, sys, time
D="/scratch/pg_turbovec/v221/"; forks=[l.rstrip("\n").split("\t") for l in open(D+"forks.tsv")]; out=open(D+"branches.tsv","w"); bad=[]
def q(batch):
    body="".join(f'f{i}: repository(owner:"{n.split("/")[0]}", name:"{n.split("/")[1]}"){{nameWithOwner refs(refPrefix:"refs/heads/",first:100){{totalCount nodes{{name target{{oid ... on Commit{{committedDate author{{name}} messageHeadline}}}}}}}}}} ' for i,n in enumerate(batch))
    r=subprocess.run(["gh","api","graphql","-f","query={"+body+"}"],capture_output=True,text=True)
    try: return json.loads(r.stdout[:r.stdout.rindex("}")+1]).get("data") or {}
    except Exception: return None
names=[f[0] for f in forks]; B=25
for i in range(0,len(names),B):
    b=names[i:i+B]
    for t in range(4):
        d=q(b)
        if d is not None: break
        time.sleep(3)
    if d is None: bad+=b; continue
    for j,n in enumerate(b):
        r=d.get(f"f{j}")
        if not r: bad.append(n); continue
        for x in r["refs"]["nodes"]:
            t=x["target"]; out.write("\t".join([n,x["name"],t["oid"],t.get("committedDate") or "",((t.get("author") or {}).get("name") or ""),(t.get("messageHeadline") or "").replace("\t"," ")])+"\n")
        if r["refs"]["totalCount"]>100: print("more than 100 branches:",n,r["refs"]["totalCount"])
print("forks",len(names),"unreadable",len(bad),bad[:20])
