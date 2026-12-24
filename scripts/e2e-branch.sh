#!/usr/bin/env bash
# End to end check for branch switches: two daemons on this machine, each with a clone of one repo and
# its own HOME and HILO_HOME under one temp dir. Nothing outside it is touched; the trap removes it.
#
#   scripts/e2e-branch.sh target/release/hilo
set -euo pipefail

[ $# -eq 1 ] || { echo "usage: $0 PATH/TO/hilo" >&2; exit 2; }
HILO=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
T=$(mktemp -d "${TMPDIR:-/tmp}/hilo-e2e.XXXXXX")
T=$(cd "$T" && pwd -P)
PIDS=()
trap 'kill "${PIDS[@]}" 2>/dev/null || true; wait 2>/dev/null || true; rm -rf "$T"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t

on() { local m=$1; shift; HOME=$T/$m/home HILO_HOME=$T/$m/hilo HILO_KEYCHAIN=0 HILO_NOTIFY=0 HILO_NO_SERVICE=1 "$HILO" "$@"; }
start() {
    echo "mirrors = off" >>"$T/$1/hilo/config" # only the branch that is checked out
    HOME=$T/$1/home HILO_HOME=$T/$1/hilo HILO_KEYCHAIN=0 HILO_NOTIFY=0 HILO_NO_SERVICE=1 "$HILO" daemon 2>>"$T/$1/daemon.log" &
    PIDS+=($!)
}
fail() {
    echo "FAIL $*" >&2
    for m in a b; do echo "--- daemon log $m" >&2; tail -n 30 "$T/$m/daemon.log" >&2 || true; done
    exit 1
}
wait_for() {
    local what=$1; shift
    for _ in $(seq 200); do "$@" >/dev/null 2>&1 && { echo "ok   $what"; return; }; sleep 0.2; done
    fail "$what"
}
has() { [ -f "$1" ] && [ "$(cat "$1")" = "$2" ]; }
gone() { [ ! -e "$1" ]; }
at() { [ "$(git -C "$1" rev-parse HEAD)" = "$2" ]; }
up() { on "$1" status; }

for m in a b; do mkdir -p "$T/$m/home" "$T/$m/hilo" "$T/$m/code"; done
A=$T/a/code/r
B=$T/b/code/r
git init -q -b main "$A"
echo "on main" >"$A/both.txt"
git -C "$A" add . && git -C "$A" commit -qm 1
git -C "$A" switch -qc feat
echo "on feat" >"$A/both.txt"
echo feat >"$A/only.txt"
echo feat >"$A/doomed.txt"
git -C "$A" add . && git -C "$A" commit -qm 2
O=$T/o/own/r.git # the same origin makes them the same repo
git clone -q --bare "$A" "$O"
git -C "$A" remote add origin "$O"
git clone -q -b feat "$O" "$B"

PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
on a init --listen "127.0.0.1:$PORT" --no-service --name a --folder "$T/a/code" >/dev/null
start a
wait_for "anchor up" up a
on b join "$(on a invite | awk '{print $3}')" --no-service --name b --folder "$T/b/code" >/dev/null
start b
wait_for "member up" up b
echo ready >"$A/ready.txt"
wait_for "feat syncs" has "$B/ready.txt" ready

echo "== a quick visit to main changes nothing on the machine that stays on feat"
for pause in 0.1 0.3 0.6 1; do
    git -C "$A" switch -q main && sleep "$pause" && git -C "$A" switch -q feat
    echo "$pause" >"$A/ready.txt"
    wait_for "back after $pause s" has "$B/ready.txt" "$pause"
    sleep 1
    has "$B/only.txt" feat || fail "only.txt was deleted on b"
    has "$B/both.txt" "on feat" || fail "both.txt went back to main's version on b"
    [ -z "$(git -C "$B" status --short | grep -v ready.txt)" ] || fail "b is not clean: $(git -C "$B" status --short)"
done

echo "== what b does on feat while a is on main reaches a when it comes back"
git -C "$A" switch -q main
sleep 1
rm "$B/doomed.txt"
echo "edited by b" >"$B/both.txt"
echo new >"$B/new.txt"
sleep 2
has "$A/both.txt" "on main" || fail "feat's edit was written on main"
git -C "$A" switch -q feat
wait_for "the edit" has "$A/both.txt" "edited by b"
wait_for "the new file" has "$A/new.txt" new
wait_for "the delete" gone "$A/doomed.txt"
sleep 1
gone "$B/doomed.txt" || fail "a brought back what b deleted"

echo "== edits on a right after it comes back are not taken for a conflict"
for n in 1 2 3; do
    git -C "$A" switch -q main && sleep 0.6
    echo "$n" >"$B/new.txt" # so a has something to ask for
    sleep 0.6
    git -C "$A" switch -q feat
    for k in $(seq 16); do echo "$n.$k" >"$A/ready.txt"; sleep 0.03; done
    wait_for "round $n" has "$B/ready.txt" "$n.16"
    has "$A/ready.txt" "$n.16" || fail "a lost its edit"
done
[ -z "$(git -C "$A" branch --list 'hilo/conflict/*')" ] || fail "a conflict: $(git -C "$A" branch --list 'hilo/conflict/*')"

echo "== a merge made right after coming back stays"
for n in 1 2 3; do
    git -C "$A" switch -q -c "job$n" && echo "$n" >"$A/job.txt" && git -C "$A" add job.txt && git -C "$A" commit -qm "job$n"
    echo "job $n" >"$B/new.txt" # b goes on working on feat
    sleep 1.5
    git -C "$A" switch -q feat && git -C "$A" merge -q --no-ff -m "merge$n" "job$n"
    HEAD=$(git -C "$A" rev-parse HEAD)
    sleep 2
    [ "$(git -C "$A" rev-parse feat)" = "$HEAD" ] || fail "merge$n was undone on a"
    wait_for "merge$n reaches b" at "$B" "$HEAD"
done
echo PASS
