. ~/.cargo/env; cd ~/tv219; cargo pgrx package --pg-config /usr/lib/postgresql/18/bin/pg_config --no-default-features --features pg18 > ~/pkg219.log 2>&1 || { echo PKG FAILED; exit 1; }
cp $(find target/release/pg_turbovec-pg18 -name pg_turbovec.so) ~/so/f219.so; sha256sum ~/so/*.so | cut -c1-90; cd ~; mv /data/results.jsonl /data/results_prelim.jsonl
PY=/data/venv/bin/python; L=$(/usr/lib/postgresql/18/bin/pg_config --pkglibdir)/pg_turbovec.so
use() { sudo cp $1 $L.new; sudo mv $L.new $L; }
wl=(); for w in uncorrelated_0001/out correlated_0010/out correlated_0010/in_0010 uncorrelated_0010/out correlated_0100/out correlated_0100/in_0100 uncorrelated_0100/out; do f=filt_${w%/*}_eq; wl+=("${w#*/}:$f:$f = 1"); done
S="enable_seqscan=off enable_sort=off"
pin() { $PY drive.py pin-$1 pin 1,16 "${wl[@]}" out:none:true -- $S; }
tv() { l=$1; shift; $PY drive.py $l tv 1,16 "${wl[@]}" out:none:true -- $S "$@"; }
use ~/so/f219.so
pin a; tv v219-ooc-a; tv v219-mem-a turbovec.out_of_core=off; tv v219-mem-b turbovec.out_of_core=off; tv v219-ooc-b; pin b
use ~/so/p218.so; $PY drive.py v218-ooc tv 1,16 "${wl[@]:0:2}" "${wl[4]}" out:none:true -- $S; $PY drive.py v218-mem tv 1,16 "${wl[@]:0:2}" "${wl[4]}" out:none:true -- $S turbovec.out_of_core=off
use ~/so/f219.so
for ef in 40 160; do $PY drive.py hnsw-ef$ef hnsw 1,16 "${wl[@]}" out:none:true -- $S hnsw.iterative_scan=relaxed_order hnsw.ef_search=$ef hnsw.max_scan_tuples=100000; done
echo FINAL_DONE
