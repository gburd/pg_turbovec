#!/usr/bin/env bash
# The psql scripts the README offers as demos must run without an error.
. "$(dirname "$0")/lib.sh"
for f in "$(dirname "$0")"/../*.sql; do
    q -f "$f" > /dev/null || { echo "$f failed"; exit 1; }
done
q -c "DROP TABLE IF EXISTS turbovec.knn_demo, public.knn_demo"
