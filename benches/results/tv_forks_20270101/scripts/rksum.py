import re,sys,collections
d=collections.defaultdict(list)
for l in sys.stdin:
    m=re.match(r"(\S+) (\S+) bits (\d) n \d+ k +(\d+): missed.*?: alone ([\d.]+)% batch ([\d.]+)%.*recall@k alone ([\d.]+) batch ([\d.]+).*the k: alone ([\d.]+) batch ([\d.]+).*batch (\d+)/\d+ +p50 (\d+) us p95 (\d+) us",l)
    if m: d[m[1],int(m[3]),int(m[4]),m[2]].append([float(x) for x in m.groups()[4:]])
print(f"{'data':9} {'bits':4} {'k':>4} | missed of whole scan, alone: base -> fix (batch) | recall@k base -> fix | true top10 in k base -> fix | differ | p50 us base -> fix, whole scan | p95 base -> fix")
for ds,b,k in dict.fromkeys(x[:3] for x in d):
    B,F,W=(d.get((ds,b,k,v)) for v in ("base","arm","whole-scan"))
    if not (B and F): continue
    mn=lambda r,i: min(x[i] for x in r)
    print(f"{ds:9} {b:4} {k:4} | {B[0][0]:7.3f}% -> {F[0][0]:7.3f}% ({B[0][1]:.3f}%) | {B[0][2]:.4f} -> {F[0][2]:.4f} | {B[0][4]:.4f} -> {F[0][4]:.4f} | {B[0][6]:.0f} -> {F[0][6]:.0f} | {mn(B,7):5.0f} -> {mn(F,7):5.0f} ({100*(mn(F,7)/mn(B,7)-1):+.1f}%), {W[0][7]:.0f} | {mn(B,8):5.0f} -> {mn(F,8):5.0f}")
