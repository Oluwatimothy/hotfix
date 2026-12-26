#!/bin/bash
# torture.sh FIXES [SECONDS]
#
# Whether a kernel stands it. A machine of its own gets every fix of the directory FIXES: each by itself, then one after the
# other until all are in, then all of them out and in again in one instant each, over and over for SECONDS (60). Two more
# are among them that go where tasks are asleep. All the while much of the kernel is busy, every answer that it gives is
# checked, and each processor is interrupted thousands of times a second in a way that nothing in the kernel can hold off, so
# that it runs what is just being changed. In the end there is one fix for a function that a thread never leaves:
# that cannot be made, and has to be said to be so.
#
# The engine is tried alone here: the machine has no agent. It is taken away again. Needs vx, hotfix, gcc, Rust with the
# target x86_64-unknown-linux-musl, the environment that setup/kernel leaves, and the key that FIXES are signed with.
set -euo pipefail
[ $# -ge 1 ] || { sed -n '2s/^# /usage: /p' "$0" >&2; exit 2; }
here=$(cd "$(dirname "$0")/../.." && pwd) fixes=$1 seconds=${2:-60} place=$(mktemp -d) disk='' machine=''
target=x86_64-unknown-linux-musl

cleanup() {
	set +e
	[ -z "$machine" ] || { vx machine stop "$machine" --force --wait; vx machine remove "$machine"; } > /dev/null 2>&1
	[ -z "$disk" ] || vx disk remove "$disk" > /dev/null 2>&1
	rm -rf "$place"
}
trap cleanup EXIT
quiet() { "$@" < /dev/null > "$place/said" 2>&1 || { cat "$place/said" >&2; return 1; }; }
one() { grep -oE "$1_[0-9a-f]+" | head -1; }

mkdir -p "$place"/guest/{fixes,never}
cp "$fixes"/*.hotfix "$place/guest/fixes/"
for name in pipe vfork; do quiet hotfix forge $name "$here/tests/patches/$name.patch" -o "$place/guest/fixes"; done
quiet hotfix forge kthread "$here/tests/patches/kthread.patch" -o "$place/guest/never"
(cd "$here" && quiet cargo build --release --target $target --target-dir target/musl -p hotfix-agent --example turns)
cp "$here/target/musl/$target/release/examples/turns" "$place/guest/"
for name in work samples; do gcc -O2 -static -pthread -o "$place/guest/$name" "$here/tests/guest/$name.c"; done
cat > "$place/guest/run" <<'RUN'
#!/bin/sh
# run KEY SECONDS
cd "$(dirname "$0")"
echo 1000000 > /proc/sys/kernel/perf_event_max_sample_rate
echo 0 > /proc/sys/kernel/perf_cpu_time_max_percent
./work 3600 > work.out 2>&1 & work=$!
./samples 3600 > samples.out 2>&1 & samples=$!
./turns "$1" "$2" fixes/*.hotfix; turns=$?
kill $work $samples; wait $work; right=$?; wait $samples
cat work.out samples.out; grep NMI: /proc/interrupts
if said=$(./turns "$1" 0 never/*.hotfix); then never=1; else never=0; fi
echo "$said" | head -1
[ $turns = 0 ] && [ $right = 0 ] && [ $never = 0 ]
RUN
tar -C "$place/guest" -cf "$place/guest.tar" .

disk=$(vx --json disk from-image docker.io/library/alpine:3.22 --name hotfix-torture | one dsk)
quiet vx disk wait "$disk"
machine=$(vx --json machine create "$disk" --name hotfix-torture --cpus 2 --memory 1536MiB --wait -- sleep infinity 2> "$place/said" | one mch)
[ -n "$machine" ] || { cat "$place/said" >&2; exit 1; }
quiet vx machine fs write "$machine" /guest.tar --input "$place/guest.tar"
quiet vx machine exec "$machine" -- sh -c 'mkdir /guest && tar -C /guest -xf /guest.tar && rm /guest.tar'
if vx machine exec "$machine" -- sh /guest/run "$(hotfix key)" "$seconds" < /dev/null; then
	echo "all of it went as it should"
else
	echo "NOT OK"; exit 1
fi
