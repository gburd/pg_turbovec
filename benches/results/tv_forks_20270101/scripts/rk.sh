. ~/.cargo/env; for v in base arm; do cp -r ~/rk ~/rk_$v 2>/dev/null; sed -i "s|../TV/turbovec|../tv_$v/turbovec|" ~/rk_$v/Cargo.toml; (cd ~/rk_$v && cargo build --release 2>&1 | grep -E '^error|Finished' ); done
/data/venv/bin/python ~/rkprep.py
for ds in "rand40k 128 40000" "wiki100k 768 100000" "wiki1m 768 1000000"; do set -- $ds; for b in 4 2; do
TURBOVEC_4BIT_PLANES=0 TURBOVEC_2BIT_PLANES=0 taskset -c 2 ~/rk_base/target/release/rk /data/rk/$1.x $2 $3 /data/rk/$1.q 500 /data/rk/$1.t $b 1 save | sed "s/^/$1 whole-scan /"
for r in 1 2; do for v in base arm arm base; do taskset -c 2 ~/rk_$v/target/release/rk /data/rk/$1.x $2 $3 /data/rk/$1.q 500 /data/rk/$1.t $b 1 cmp | sed "s/^/$1 $v /"; done; done; done; done; echo RK_DONE
