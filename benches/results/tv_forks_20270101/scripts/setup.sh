# setup.sh: PostgreSQL 18 with 1M x 768 and a 2.20.1 library built from path dependency tv_base (so=base).
set -e; . ~/.cargo/env; B=/usr/lib/postgresql/18/bin; D=/data/pg18; L=$($B/pg_config --pkglibdir)
sudo chmod -R a+w $L $($B/pg_config --sharedir)/extension; mkdir -p ~/so
[ -d ~/pg_base ] || cp -r ~/tvA ~/pg_base; sed -i 's|^turbovec = .*|turbovec = { path = "/home/ubuntu/tv_base/turbovec", features = ["mask-skip-counter"] }|' ~/pg_base/Cargo.toml
grep -q 'debug = 1' ~/pg_base/Cargo.toml || printf '\n[profile.release.package."*"]\ndebug = 1\n' >> ~/pg_base/Cargo.toml
cd ~/pg_base; cargo pgrx install --release --pg-config $B/pg_config --no-default-features --features pg18 > ~/i_base.log 2>&1 || { tail -20 ~/i_base.log; exit 1; }; cp $L/pg_turbovec.so ~/so/base.so
[ -d $D ] || { $B/initdb -D $D -A trust >/dev/null; grep -v '^#' /data/pg_pinecone/bench/vector/pg/tuned.linux-aws.conf > $D/bench.conf; echo "include 'bench.conf'" >> $D/postgresql.conf; printf "port=5518\nunix_socket_directories='/tmp'\n" >> $D/bench.conf; $B/pg_ctl -D $D -l /data/pg.log -w start >/dev/null; }
/data/venv/bin/python ~/load4.py; echo SETUP_DONE
