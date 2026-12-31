while pgrep -f '[f]inal2.sh' >/dev/null; do sleep 3; done; cd ~; . ~/defs.sh; use ~/so/g219.so
mv /data/results.jsonl /data/results_final.jsonl
for sf in 0.0126 0.0196 0.0296 0.0496 0.0996; do for rm in 0 3; do $PY drive.py pin-sf$sf-rm$rm pin 1 out:none:true -- $S pinecone.scan_fraction=$sf pinecone.rescore_multiplier=$rm; done; done
for p in 4 8 16 32; do for sk in 8 16 32; do $PY drive.py tv-mem-p$p-k$sk tv 1 out:none:true -- $S turbovec.out_of_core=off turbovec.probes=$p turbovec.search_k=$sk; done; done
for ef in 40 80 160; do $PY drive.py hnsw-ef$ef hnsw 1 out:none:true -- $S hnsw.ef_search=$ef; done
cp /data/results.jsonl /data/results_frontier.jsonl; cat /data/results_final.jsonl >> /data/results.jsonl
for ef in 40 160; do $PY drive.py hnsw-iter-ef$ef hnsw 1,16 "${wl[@]}" -- $S hnsw.iterative_scan=relaxed_order hnsw.ef_search=$ef hnsw.max_scan_tuples=100000; done
echo FRONT_DONE
