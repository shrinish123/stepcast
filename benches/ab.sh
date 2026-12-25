#!/bin/sh
# A/B run of the engine benchmarks: the commit BASE against the working tree.
#
#   benches/ab.sh BASE [ROUNDS] [bench flags...]
#   benches/ab.sh origin/main 5 --scales 1,10 --phases ingest,report
#
# Builds both (BASE in a temporary worktree), then runs them in turn, one
# round of each at a time, so a change in the machine's load falls on both
# alike, and prints the medians of B (the working tree) against A (BASE).
# Set WORK to keep the build and the generated sessions somewhere else than
# the system's temporary folder.
set -eu

base=${1:?usage: benches/ab.sh BASE [ROUNDS] [bench flags...]}
shift
rounds=5
case ${1:-} in
'' | -*) ;;
*[!0-9]*) echo "benches/ab.sh: ROUNDS must be a number, not $1" >&2; exit 2 ;;
*) rounds=$1; shift ;;
esac
work=${WORK:-${TMPDIR:-/tmp}/stepcast-ab}
root=$(git rev-parse --show-toplevel)
mkdir -p "$work/bin"

build() { # build DIR NAME
    (cd "$1" && CARGO_TARGET_DIR="$work/target-$2" cargo bench --bench engine --no-run >/dev/null 2>&1)
    exe=$(ls -t "$work/target-$2"/release/deps/engine-* | grep -v '\.d$' | head -1)
    cp "$exe" "$work/bin/engine-$2"
    cp "$work/target-$2/release/stepcast" "$work/bin/stepcast-$2"
}

rm -rf "$work/base-src"
git -C "$root" worktree add --detach "$work/base-src" "$base" >/dev/null
trap 'git -C "$root" worktree remove --force "$work/base-src"' EXIT
build "$work/base-src" a
build "$root" b

rm -f "$work/a.jsonl" "$work/b.jsonl"
i=0
while [ "$i" -lt "$rounds" ]; do
    for side in a b; do
        STEPCAST_BENCH_HOST="$work/bin/stepcast-$side" "$work/bin/engine-$side" \
            --repeat 1 --work "$work/run" --json "$work/$side.jsonl" "$@" >/dev/null
    done
    i=$((i + 1))
done
"$work/bin/engine-b" compare "$work/a.jsonl" "$work/b.jsonl"
