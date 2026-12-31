# sweep.sh <phase>: the measured points. Usage: phase base (competitors) | tv <label> <so>
cd ~; PY=/data/venv/bin/python; C=1,16
W="out:filt_uncorrelated_0001_eq:filt_uncorrelated_0001_eq = 1 out:filt_correlated_0010_eq:filt_correlated_0010_eq = 1 in_0010:filt_correlated_0010_eq:filt_correlated_0010_eq = 1 out:filt_uncorrelated_0010_eq:filt_uncorrelated_0010_eq = 1 out:filt_correlated_0100_eq:filt_correlated_0100_eq = 1 in_0100:filt_correlated_0100_eq:filt_correlated_0100_eq = 1 out:filt_uncorrelated_0100_eq:filt_uncorrelated_0100_eq = 1 out:none:true"
wl=(); for w in uncorrelated_0001/out correlated_0010/out correlated_0010/in_0010 uncorrelated_0010/out correlated_0100/out correlated_0100/in_0100 uncorrelated_0100/out; do f=filt_${w%/*}_eq; q=${w#*/}; wl+=("$q:$f:$f = 1"); done
case $1 in
base)
  bw=(); for w in "${wl[@]}"; do bw+=("$w"); done
  $PY drive.py pin-default pin $C "${wl[@]}" "out:none:true" -- enable_seqscan=off enable_sort=off
  $PY drive.py hnsw-iter-ef40 hnsw $C "${bw[@]}" "out:none:true" -- enable_seqscan=off enable_sort=off hnsw.iterative_scan=relaxed_order hnsw.ef_search=40 hnsw.max_scan_tuples=100000
  $PY drive.py hnsw-iter-ef160 hnsw $C "${bw[@]}" "out:none:true" -- enable_seqscan=off enable_sort=off hnsw.iterative_scan=relaxed_order hnsw.ef_search=160 hnsw.max_scan_tuples=100000 ;;
tv)
  L=$(/usr/lib/postgresql/18/bin/pg_config --pkglibdir)/pg_turbovec.so; sudo cp $3 $L.new; sudo mv $L.new $L  # never overwrite a mapped file
  $PY drive.py $2-default tv $C "${wl[@]}" "out:none:true" -- enable_seqscan=off enable_sort=off
  shift 3; for g in "$@"; do $PY drive.py tv-$g tv $C "${wl[@]}" -- enable_seqscan=off enable_sort=off ${g//,/ }; done ;;
esac
echo SWEEP_DONE
