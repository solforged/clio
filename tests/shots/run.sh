#!/usr/bin/env bash
# Renders Tern shot scenarios against a fresh copy of the fixture library.
#
#   tests/shots/run.sh                  every tests/shots/*.txt
#   tests/shots/run.sh player-phone     only the named scenarios
#   tests/shots/run.sh --audit          `tern audit` (touch reachability) over
#                                       tests/shots/audit/*.txt into target/audit/clio
#
# Each scenario drives a headless `tern serve` over its control endpoint, one
# command per line, so the clio process behind a surface runs in real time.
# Two lines are handled here instead of by Tern:
#   await "<text>"   waits up to 10 s until the visible element tree shows <text>
#   sleep <ms>       sleeps in real time
#
# Scenarios write `@CLIO@` where they run clio. A headless Tern's shells start with
# a clean environment, so `@CLIO@` becomes a wrapper script that points the dev
# build at the fixture's config, a scratch copy of its database, a private socket
# and the silent null backend. Shots land in target/shots/clio/<scenario>/.
#
# Audit scenarios use only Tern's own commands: `tern audit` plays them on virtual
# time, so they capture a surface's first frame and nothing after a key press.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
cd "$repo"

cargo build --quiet --bin clio
fixture="$repo/target/clio-fixture"
if [[ ! -f $fixture/library.db ]]; then
	cargo run --quiet --example fixture_library -- "$fixture"
fi
bin=$(realpath target/debug/clio)
out="$repo/target/shots/clio"

# Writes the `@CLIO@` wrapper for a run directory holding a scratch database copy.
make_wrapper() {
	local run_dir=$1
	cp "$fixture"/library.db* "$run_dir/"
	cat >"$run_dir/clio" <<EOF
#!/bin/sh
export CLIO_CONFIG='$fixture/config.toml' CLIO_DB='$run_dir/library.db' CLIO_SOCKET='$run_dir/clio.sock'
export CLIO_NULL_BACKEND=1 CLIO_NO_MPRIS=1
exec '$bin' "\$@"
EOF
	chmod +x "$run_dir/clio"
}

if [[ ${1:-} == --audit ]]; then
	run_dir=$(mktemp -d "${TMPDIR:-/tmp}/clio-audit.XXXXXX")
	make_wrapper "$run_dir"
	mkdir -p "$run_dir/scenarios"
	for scenario in tests/shots/audit/*.txt; do
		sed "s|@CLIO@|$run_dir/clio|g" "$scenario" >"$run_dir/scenarios/$(basename "$scenario")"
	done
	status=0
	tern audit "$run_dir/scenarios" --out "$repo/target/audit/clio" --theme dark >/dev/null || status=$?
	"$run_dir/clio" daemon --stop >/dev/null 2>&1 || true
	rm -rf "$run_dir"
	cat "$repo/target/audit/clio/touch.txt"
	exit "$status"
fi

scenarios=()
if (($# == 0)); then
	scenarios=(tests/shots/*.txt)
else
	for name in "$@"; do
		scenarios+=("tests/shots/${name%.txt}.txt")
	done
fi

run_scenario() {
	local scenario=$1 name=$2 run_dir=$3
	local ctl="$run_dir/ctl.sock"
	make_wrapper "$run_dir"

	tern serve --control "$ctl" --out "$run_dir/shots" >"$run_dir/serve.log" 2>&1 &
	local serve_pid=$!
	for _ in $(seq 100); do
		[[ -S $ctl ]] && break
		sleep 0.05
	done

	local line reply text deadline lineno=0
	while IFS= read -r line || [[ -n $line ]]; do
		lineno=$((lineno + 1))
		line=${line//@CLIO@/$run_dir/clio}
		[[ -z ${line//[[:space:]]/} || $line == \#* ]] && continue
		case $line in
		sleep\ *)
			sleep "$(awk -v ms="${line#sleep }" 'BEGIN { print ms / 1000 }')"
			;;
		await\ *)
			text=${line#await }
			text=${text#\"}
			text=${text%\"}
			deadline=$((SECONDS + 10))
			until grep -qF -- "$text" <<<"$(tern ctl --control "$ctl" tree)"; do
				if ((SECONDS >= deadline)); then
					echo "shots: $name:$lineno: timed out awaiting \"$text\"" >&2
					return 1
				fi
				sleep 0.1
			done
			;;
		*)
			reply=$(tern ctl --control "$ctl" "$line")
			if [[ $reply != *'"ok":true'* ]]; then
				echo "shots: $name:$lineno: $line -> $reply" >&2
				return 1
			fi
			[[ $line == shot\ * ]] && echo "  shot ${line#shot }"
			;;
		esac
	done <"$scenario"

	tern ctl --control "$ctl" quit >/dev/null 2>&1 || true
	wait "$serve_pid" 2>/dev/null || true
	rm -rf "${out:?}/$name"
	mkdir -p "$out/$name"
	mv "$run_dir"/shots/serve/* "$out/$name/"
}

for scenario in "${scenarios[@]}"; do
	name=$(basename "$scenario" .txt)
	run_dir=$(mktemp -d "${TMPDIR:-/tmp}/clio-shot.XXXXXX")
	echo "$name"
	status=0
	run_scenario "$scenario" "$name" "$run_dir" || status=$?
	"$run_dir/clio" daemon --stop >/dev/null 2>&1 || true
	if [[ -S $run_dir/ctl.sock ]]; then
		tern ctl --control "$run_dir/ctl.sock" quit >/dev/null 2>&1 || true
	fi
	rm -rf "$run_dir"
	((status == 0)) || exit "$status"
done
echo "shots: $out"
