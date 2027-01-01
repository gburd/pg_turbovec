# End-to-end A/B inside PostgreSQL 18: 2.20.0 as released against 2.20.0 with the candidate turbovec.
set -e; . ~/.cargo/env; B=/usr/lib/postgresql/18/bin; D=/data/pg18; L=$($B/pg_config --pkglibdir)
sudo chmod -R a+w $L $($B/pg_config --sharedir)/extension; mkdir -p ~/so
rm -f ~/tvB/.keep; cp -r ~/tvA ~/tvB 2>/dev/null || true
sed -i 's|^turbovec = .*|turbovec = { path = "/home/ubuntu/tv_tail/turbovec", features = ["mask-skip-counter"] }|' ~/tvB/Cargo.toml
for v in B A; do cd ~/tv$v; cargo pgrx install --release --pg-config $B/pg_config --no-default-features --features pg18 > ~/i$v.log 2>&1 || { tail -20 ~/i$v.log; exit 1; }; cp $L/pg_turbovec.so ~/so/$v.so; done; sha256sum ~/so/*.so | cut -c1-90
[ -d $D ] || { $B/initdb -D $D -A trust >/dev/null; grep -v '^#' /data/pg_pinecone/bench/vector/pg/tuned.linux-aws.conf > $D/bench.conf; echo "include 'bench.conf'" >> $D/postgresql.conf; printf "port=5518\nunix_socket_directories='/tmp'\n" >> $D/bench.conf; $B/pg_ctl -D $D -l /data/pg.log -w start >/dev/null; }
/data/venv/bin/python ~/load4.py; echo SETUP_DONE
