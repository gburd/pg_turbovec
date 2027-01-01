set -e; . ~/.cargo/env; B=/usr/lib/postgresql/18/bin; L=$($B/pg_config --pkglibdir)
[ -d ~/pg_full ] || cp -r ~/pg_base ~/pg_full; cp ~/wt221/src/cache.rs ~/pg_full/src/cache.rs; sed -i "s|/tv_[a-z]*/turbovec|/tv_full/turbovec|" ~/pg_full/Cargo.toml; cd ~/pg_full; cargo pgrx install --release --pg-config $B/pg_config --no-default-features --features pg18 > ~/i_full.log 2>&1 || { tail -20 ~/i_full.log; exit 1; }; cp $L/pg_turbovec.so ~/so/full.so
/data/venv/bin/python ~/ab5.py base repack full
