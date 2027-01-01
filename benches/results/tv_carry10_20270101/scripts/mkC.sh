. ~/.cargo/env; B=/usr/lib/postgresql/18/bin; cp -r ~/tvB ~/tvC; sed -i "s|tv_tail/turbovec|tv_base/turbovec|" ~/tvC/Cargo.toml; grep "^turbovec" ~/tvC/Cargo.toml
cd ~/tvC && cargo pgrx install --release --pg-config $B/pg_config --no-default-features --features pg18 > ~/iC.log 2>&1 && cp $($B/pg_config --pkglibdir)/pg_turbovec.so ~/so/C.so; ls -la ~/so
/data/venv/bin/python ~/ab4.py > ~/ab4.log 2>&1; /data/venv/bin/python ~/ab3.py > ~/ab3.log 2>&1
