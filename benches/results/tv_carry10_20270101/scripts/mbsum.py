import sys,re,collections
t=collections.defaultdict(list); d=collections.defaultdict(set); keys=[]
for l in sys.stdin:
    v,_,rest=l.partition(" ")
    for c in rest.split("|"):
        m=re.match(r"(dim \d+ bits \d n +\d+): +([\d.]+) us +digest (\w+)",c)
        if m:
            t[m[1],v].append(float(m[2])); d[m[1]].add(m[3])
            if m[1] not in keys: keys.append(m[1])
for k in keys:
    b,n=t[k,"base"],t[k,"tail"]; same="identical" if len(d[k])==1 else "DIFFERENT"
    print(f"{k}: base {min(b):8.1f}..{max(b):8.1f} us  tail {min(n):8.1f}..{max(n):8.1f} us  x{min(b)/min(n):.2f}  results {same}")
