set -euxo pipefail
B=/usr/lib/postgresql/18/bin; D=/data/pg18
sudo systemctl stop postgresql || true
sudo cp /data/pin/usr/lib/postgresql/18/lib/pg_pinecone.so $($B/pg_config --pkglibdir)/
sudo cp /data/pin/usr/share/postgresql/18/extension/pg_pinecone* $($B/pg_config --sharedir)/extension/
. ~/.cargo/env; cd ~/tv218; sudo chmod -R a+w $($B/pg_config --pkglibdir) $($B/pg_config --sharedir)/extension
cargo pgrx install --release --pg-config $B/pg_config --no-default-features --features pg18 >/dev/null 2>&1
mkdir -p ~/so; cp $($B/pg_config --pkglibdir)/pg_turbovec.so ~/so/2.18.0.so
$B/pg_ctl -D $D -l /data/pg.log -w restart
PG_PINECONE_BENCH_DATA=/data/bdata /data/venv/bin/python ~/load.py
P="psql -X -h /tmp -p 5518 -d postgres -v ON_ERROR_STOP=1"
$P -c "\dt+ items*" -c "\dx"
echo INIT_DONE
