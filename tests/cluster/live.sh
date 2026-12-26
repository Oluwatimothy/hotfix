#!/bin/bash
# tests/cluster/live.sh [IMAGE]
#
# Puts Hotfix through what it is for, on a cluster that has its agent: fixes that are right and fixes that are wrong, on
# machines that run, sleep, start anew and are made from an old point. Whether a fix is in force is asked of the kernel's
# behaviour, not of Hotfix. Makes its own machines, and takes them away again.
#
# HOTFIX ROLLS OUT TO EVERY MACHINE THERE IS, so this is for a cluster that has nothing else on it. Needs vx, hotfix, and
# the environment that setup/kernel leaves.
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
image=${1:-docker.io/library/alpine:3.22} place=$(mktemp -d) failed=0 machines=() points=() disks=()

one() { grep -oE "$1_[0-9a-f]+" | head -1; }
quiet() { "$@" < /dev/null > "$place/said" 2>&1 || { cat "$place/said" >&2; return 1; }; }
cleanup() {
	set +e
	echo "taking everything away"
	hotfix roll "$place/none" --undo-all > /dev/null 2>&1
	for machine in "${machines[@]}"; do
		vx machine stop "$machine" --force --wait > /dev/null 2>&1; vx machine remove "$machine" --disks all > /dev/null 2>&1
	done
	for point in "${points[@]}"; do vx point remove "$point" > /dev/null 2>&1; done
	for disk in "${disks[@]}"; do vx disk remove "$disk" > /dev/null 2>&1; done
	vx network remove "$net" > /dev/null 2>&1
	rm -rf "$place"
}
trap cleanup EXIT

check() {
	local what=$1; shift
	if "$@"; then echo "ok      $what"; else echo "NOT OK  $what"; failed=1; fi
}
inside() { local machine=$1; shift; vx machine exec "$machine" -- "$@" < /dev/null 2>&1; }
# The fix called pipe has a read of 4242 bytes from a pipe answer EDOM, which nothing else does.
has_it() { inside "$1" sh -c 'echo | dd bs=4242 count=1 of=/dev/null; true' | grep -qi domain; }
has_it_not() { ! has_it "$1"; }
all() { local does=$1 machine; shift; for machine in "$@"; do "$does" "$machine" || return 1; done; }
since() { inside "$1" cut -d. -f1 /proc/uptime; }
rolls() { hotfix roll "$@" > "$place/rolled" 2>&1; }
says() { grep -q "$1" "$place/rolled"; }
does_not_roll() { ! rolls "$@"; }
is_kept() { hotfix status "$place/pipe" | grep "$1" | grep -qv 'a restart would lose'; }
until_so() { local end=$((SECONDS + $1)); shift; until "$@"; do [ $SECONDS -lt $end ] || return 1; sleep .1; done; }

# make NAME DISK [ARGUMENT...]: a machine on a copy of a disk
make() {
	local name=$1 disk machine
	disk=$(vx --json disk copy "$2" | one dsk); quiet vx disk wait "$disk"; shift 2
	machine=$(vx --json machine create "$disk" --name "$name" --net eth0="$net" --wait "$@" 2> "$place/said" | one mch)
	[ -n "$machine" ] || { cat "$place/said" >&2; exit 1; }
	machines+=("$machine"); made=$machine
}
make_from() { make "$1" "$(vx --json point get "$2" | one dsk)" --point "$2"; }

mkdir "$place"/{none,pipe,crashes,warns,later}
for name in pipe crashes warns; do quiet hotfix forge $name "$here/patches/$name.patch" -o "$place/$name"; done
quiet hotfix forge later "$here/patches/crashes-later.patch" -o "$place/later"
net=$(vx --json network create --name hotfix-live | one net)
base=$(vx --json disk from-image "$image" --name hotfix-live | one dsk); disks+=("$base"); quiet vx disk wait "$base"
for name in one two three sleeper; do make "live-$name" "$base" --cpus 1 --memory 256MiB -- sleep infinity; declare "$name=$made"; done
point=$(vx --json machine capture "$three" --name hotfix-live | one pnt); points+=("$point"); quiet vx point wait "$point"

check "no machine has the fix to begin with"             all has_it_not "$one" "$two" "$three" "$sleeper"
check "it is rolled out"                                 rolls "$place/pipe"
check "every machine has it"                             all has_it "$one" "$two" "$three" "$sleeper"
check "it is taken back"                                 rolls "$place/none" --undo-all
check "no machine has it"                                all has_it_not "$one" "$two" "$three" "$sleeper"

# As when the disk of the worker is nearly full: virtax has the writes of its machines wait then.
musl-gcc -Os -static -o "$place/freeze" "$here/guest/freeze.c"
quiet vx machine fs write "$three" /freeze --mode 755 --input "$place/freeze"
inside "$three" /freeze 12
check "it is rolled out to one that cannot write as well" rolls "$place/pipe"
check "which has it"                                     has_it "$three"
check "and says that a restart would lose it"            says "$three.*a restart would lose"
check "which is so until it can write again"             until_so 30 is_kept "$three"
quiet vx machine stop "$three" --wait; quiet vx machine start "$three" --wait; sleep 2
check "and then it has it after a restart as well"       has_it "$three"
check "it is taken back"                                 rolls "$place/none" --undo-all

quiet vx machine hibernate "$sleeper" --wait
check "it is rolled out while one machine sleeps"        rolls "$place/pipe"
check "which is said to be ready"                        says "$sleeper.*once it wakes"
quiet vx machine wake "$sleeper" --wait
check "that has it as soon as it is awake"               has_it "$sleeper"
quiet vx machine stop "$two" --wait; quiet vx machine start "$two" --wait; sleep 2
check "one that started anew has it"                     has_it "$two"
quiet vx machine hibernate "$two" --wait; quiet vx machine stop "$two" --wait; quiet vx machine start "$two" --wait; sleep 2
check "and one that was stopped in its sleep"            has_it "$two"

make_from live-old "$point"; old=$made
check "one that is made from the old point does not"     has_it_not "$old"
check "the point is made anew"                           quiet hotfix bake "$place/pipe" "$point"
new=$(vx --json point get "$point" | grep '"hotfix.now"' | one pnt); points+=("$new")
make_from live-new "$new"
check "one that is made from the new point has it"       has_it "$made"
check "all are put right"                                rolls "$place/pipe"
check "the one from the old point too"                   has_it "$old"

declare -A before; for machine in "${machines[@]}"; do before[$machine]=$(since "$machine"); done
check "a fix that crashes is not rolled out"             does_not_roll "$place/crashes"
check "for the rehearsal did not go well"                says 'did NOT go well'
check "nor is one that has the kernel warn"              does_not_roll "$place/warns"
check "for the rehearsal did not go well"                says 'did NOT go well'
check "every machine still has the one from before"      all has_it "${machines[@]}"

hotfix roll "$place/later" --soak 5000 > "$place/rolled" 2>&1 & rolling=$!
until grep -q 'in force' "$place/rolled"; do kill -0 $rolling; sleep .05; done
first=$(grep 'in force' "$place/rolled" | one mch)
inside "$first" dd if=/dev/zero of=/dev/null bs=4243 count=1 > /dev/null || true
check "a rollout ends once a machine is hurt"            eval "! wait $rolling"
check "with just the first one hurt"                     says '1 hurt'
untouched() { [ "$1" = "$first" ] || has_it "$1"; }
check "and all others as they were"                      all untouched "${machines[@]}"
check "that one is mended"                               rolls "$place/pipe"
check "every machine has the right fix again"            all has_it "${machines[@]}"

# Harm may take its time: now the first one is hurt only while the four after it are watched, and one is still to come.
hotfix roll "$place/later" --soak 4000 > "$place/rolled" 2>&1 & rolling=$!
until [ "$(grep -c 'in force' "$place/rolled")" -ge 2 ]; do kill -0 $rolling; sleep .05; done
first=$(grep 'in force' "$place/rolled" | one mch); sleep 1
inside "$first" dd if=/dev/zero of=/dev/null bs=4243 count=1 > /dev/null || true
not_told() { local machine; for machine in "$@"; do grep -q "$machine.*in force" "$place/rolled" || echo "$machine"; done; }
as_they_were() { [ $# -gt 0 ] && all has_it "$@"; }
check "a rollout ends for one of a wave before as well"  eval "! wait $rolling"
check "and those still to come are as they were"         as_they_were $(not_told "${machines[@]}")
check "all are mended"                                   rolls "$place/pipe"
check "every machine has the right fix once more"        all has_it "${machines[@]}"
runs_on() { [ "$(since "$1")" -ge "${before[$1]}" ]; }
check "and none of them had to start anew"               all runs_on "${machines[@]}"

check "it is taken back"                                 rolls "$place/none" --undo-all
check "no machine has it"                                all has_it_not "${machines[@]}"

# And now a directory that is kept to, with the next change coming while the last one is still watched.
changed_one() { for first in "${everyone[@]}"; do has_it "$first" || return 0; done; return 1; }
mkdir "$place/kept"; cp "$place"/pipe/* "$place/kept"
hotfix serve "$place/kept" --listen 127.0.0.1:0 --soak 5000 > "$place/served" 2>&1 & serving=$!
mapfile -t everyone < <(vx machine list | awk '/ running / { print $1 }')
check "the keeper has it on every machine"               until_so 60 all has_it "${everyone[@]}"
cp "$place"/later/* "$place/kept"; rm "$place"/kept/pipe*
check "it goes on to the next, one machine first"        until_so 30 changed_one
sleep 2.5
check "and to no other for as long as that is watched"   all untouched "${everyone[@]}"
inside "$first" dd if=/dev/zero of=/dev/null bs=4243 count=1 > /dev/null || true
sleep 6
check "nor once that one is hurt"                        all untouched "${everyone[@]}"
cp "$place"/pipe/* "$place/kept"; rm "$place"/kept/later*
check "it has the right one back on all of them"         until_so 60 all has_it "${everyone[@]}"
check "and none of them had to start anew"               all runs_on "${machines[@]}"
kill $serving; wait $serving 2> /dev/null || true
check "it is taken back"                                 rolls "$place/none" --undo-all
check "no machine has it"                                all has_it_not "${machines[@]}"
[ $failed = 0 ] && echo "all of it went as it should"
exit $failed
