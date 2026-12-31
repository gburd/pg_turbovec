#!/usr/bin/env bash
# Succeed only once .github/workflows/test.yml has passed on the checked-out
# commit.  A release tag is usually pushed together with its commit, so wait
# for the run (WAIT seconds at most).  Pull-request runs do not count: they
# test a merge with main, not this commit.
#
# API_TOKEN, a GitHub token, is optional; without it GitHub allows 60 requests
# an hour, so poll no faster than every two minutes.  GITHUB_TOKEN will not do:
# on a Forgejo runner it holds a Forgejo token.
set -euo pipefail
repo=${REPO:-gburd/pg_turbovec} wait=${WAIT:-5400} poll=${POLL:-120}
api=${API:-https://api.github.com}
sha=$(git rev-parse HEAD)

runs() {
    # The header goes through stdin, not argv, where other processes see it.
    printf '%s' "${API_TOKEN:+Authorization: Bearer $API_TOKEN}" |
        curl -fsS --retry 3 -H @- \
            "$api/repos/$repo/actions/workflows/test.yml/runs?head_sha=$sha&per_page=100" |
        jq -r '.workflow_runs[] | select(.event != "pull_request") | "\(.conclusion // .status) \(.html_url)"'
}

while :; do
    # A failed request is retried like a missing run: neither is a pass.
    found=$(runs) || found=
    if grep '^success ' <<< "$found"; then
        exit 0
    fi
    if [ -n "$found" ] && ! grep -qE '^(queued|in_progress|waiting|requested|pending) ' <<< "$found"; then
        printf 'test.yml did not pass on %s:\n%s\n' "$sha" "$found" >&2
        exit 1
    fi
    if [ "$SECONDS" -ge "$wait" ]; then
        printf 'no finished test.yml run on %s after %s s:\n%s\n' "$sha" "$wait" "${found:-none found}" >&2
        exit 1
    fi
    echo "waiting for test.yml on $sha: ${found:-no run yet}"
    sleep "$poll"
done
