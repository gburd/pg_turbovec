. ~/.cargo/env; while pgrep -f '[f]inal.sh' >/dev/null; do sleep 3; done
cd ~/tv219; cargo pgrx package --pg-config /usr/lib/postgresql/18/bin/pg_config --no-default-features --features pg18 > ~/pkg219.log 2>&1 || { echo PKG FAILED; exit 1; }
cp $(find target/release/pg_turbovec-pg18 -name pg_turbovec.so) ~/so/g219.so; cd ~
sed -n '/^PY=/,/^tv()/p' ~/final.sh > ~/defs.sh; . ~/defs.sh; use ~/so/g219.so
pin c; tv final-ooc-a; tv final-mem-a turbovec.out_of_core=off; tv final-mem-b turbovec.out_of_core=off; tv final-ooc-b; pin d; echo FINAL2_DONE
