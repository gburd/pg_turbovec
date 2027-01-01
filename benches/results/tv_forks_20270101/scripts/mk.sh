set -e; . ~/.cargo/env; B=/usr/lib/postgresql/18/bin; L=$($B/pg_config --pkglibdir)
for v in repack both; do [ -d ~/pg_$v ] || cp -r ~/pg_base ~/pg_$v; sed -i "s|/tv_[a-z]*/turbovec|/tv_$v/turbovec|" ~/pg_$v/Cargo.toml; grep '^turbovec' ~/pg_$v/Cargo.toml; cd ~/pg_$v; cargo pgrx install --release --pg-config $B/pg_config --no-default-features --features pg18 > ~/i_$v.log 2>&1 || { tail -20 ~/i_$v.log; exit 1; }; cp $L/pg_turbovec.so ~/so/$v.so; done; sha256sum ~/so/*.so | cut -c1-80
/data/venv/bin/python ~/ab5.py base repack both
