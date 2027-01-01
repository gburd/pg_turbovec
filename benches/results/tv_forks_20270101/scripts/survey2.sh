# Commits in any fork whose change upstream does not have, by patch-id. Works in a scratch clone.
set -u; G=/scratch/turbovec-emeans/survey/all.git; [ -d $G ] || git clone -q --bare ~/src/turbovec $G; cd $G
git fetch -q https://github.com/RyanCodrai/turbovec.git '+refs/heads/*:refs/up/heads/*' '+refs/pull/*/head:refs/up/pull/*'
cut -f1 /scratch/pg_turbovec/v221/new.tsv | sort -u | grep -v '^gburd/' > forks.txt
fetch1() { r=$1; specs=$(awk -F'\t' -v r="$r" '$1==r{print "+refs/heads/"$2":refs/f/"$1"/"$2}' /scratch/pg_turbovec/v221/new.tsv); git fetch -q --no-tags https://github.com/$r.git $specs 2>/dev/null || echo "fetch failed $r"; }
[ -s fetched ] || while read -r r; do fetch1 "$r"; done < forks.txt; echo y > fetched
git log -p --format=medium --no-show-signature --no-merges --glob='refs/up/*' --glob='refs/heads/*' 2>/dev/null | git patch-id --stable | cut -d' ' -f1 | sort -u > up.pid
git log -p --format=medium --no-show-signature --no-merges --glob='refs/f/*' --not --glob='refs/up/*' --glob='refs/heads/*' 2>/dev/null | git patch-id --stable | sort > f.pid
join -v1 f.pid up.pid | awk '!s[$1]++{print $2}' > uniq.txt; wc -l up.pid f.pid uniq.txt
while read -r c; do f=$(git show --no-show-signature --format= --name-only $c | grep -E '^turbovec/(src|build|Cargo)|^(src|py-turboquant)/|\.rs$' | grep -v 'turbovec-python\|examples/\|tests/\|benches/' | head -5 | tr '\n' ' '); [ -n "$f" ] && echo "$(git log -1 --no-show-signature --format='%h%x09%cs%x09%an%x09%s' $c | cut -c1-170)	$(git for-each-ref --contains $c --format='%(refname:lstrip=2)' refs/f | head -1)	$f"; done < uniq.txt | sort -t'	' -k2 -r > core.tsv; wc -l core.tsv; echo SURVEY_DONE
