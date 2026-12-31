set -euxo pipefail
B=/usr/lib/postgresql/18/bin; D=/data/pg18; . ~/.cargo/env
sudo chmod -R a+w $($B/pg_config --pkglibdir) $($B/pg_config --sharedir)/extension
[ -d $D ] || $B/initdb -D $D -A trust >/dev/null
grep -v '^#' /data/pg_pinecone/bench/vector/pg/tuned.linux-aws.conf > $D/bench.conf
echo "include 'bench.conf'" >> $D/postgresql.conf; printf "port=5518\nunix_socket_directories='/tmp'\n" >> $D/bench.conf
cd ~/tv219; cargo pgrx install --release --pg-config $B/pg_config --no-default-features --features pg18 >~/i219.log 2>&1
mkdir -p ~/so; cp $($B/pg_config --pkglibdir)/pg_turbovec.so ~/so/2.19.0.so
$B/pg_ctl -D $D -l /data/pg.log -w start
/data/venv/bin/python ~/load4.py; echo INIT_DONE
