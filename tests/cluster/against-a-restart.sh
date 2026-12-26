#!/bin/bash
# against-a-restart.sh FIXES DATABASE CLIENT [ROUNDS]
#
# What those who use a database notice while the kernel under it is changed, and what they notice of a restart. FIXES is
# a directory for `hotfix roll`; DATABASE is a machine that runs Postgres, CLIENT another one that has pgbench and psql.
# For twenty seconds the client asks over 8 connections that stay open, over one new connection after another, and keeps
# a session with a table in its memory. Three seconds in, the thing is done, and it has to be over before the asking is.
set -euo pipefail
fixes=$1 database=$2 client=$3 rounds=${4:-3}
none=$(mktemp -d); trap 'rm -rf "$none"' EXIT

inside() { local machine=$1; shift; vx machine exec "$machine" -- "$@" < /dev/null; }
now() { date +%s%3N; }
address=$(vx --json machine get "$database" < /dev/null | grep -oE '10\.[0-9]+\.[0-9]+\.[0-9]+' | head -1)

vx machine fs write "$client" /ask --mode 755 > /dev/null <<'ASK'
#!/bin/sh
export PGHOST=$1 PGUSER=postgres
# Not `timeout`: that of busybox leaves an orphan behind each time, and nobody may be there to collect them.
impatient='connect_timeout=1 tcp_user_timeout=1000 keepalives_idle=1 keepalives_interval=1 keepalives_count=1'
ms() { awk '{ printf "%d", $1 * 1000 }' /proc/uptime; }
rm -rf /tmp/ask; mkdir /tmp/ask; cd /tmp/ask
psql -At -v ON_ERROR_STOP=1 -c "create temp table t as select generate_series(1, 1000)" -c "select pg_sleep(19)" \
	-c "select 'kept ' || count(*) from t" > held 2>&1 &
pgbench -n -S -c 8 -j 2 -T 20 --log > open 2>&1 &
end=$(($(ms) + 20000)); last=$(ms); longest=0; well=0; failed=0
while [ "$(ms)" -lt $end ]; do
	if psql "$impatient" -Atc 'select 1' > /dev/null 2>&1; then
		at=$(ms); [ $((at - last)) -gt $longest ] && longest=$((at - last)); last=$at; well=$((well + 1))
	else
		failed=$((failed + 1)); sleep 0.02
	fi
done
wait
cat pgbench_log.* | awk -v new="$well new connections, $failed failed, $longest ms the longest without" \
	-v broken="$(grep -c '^pgbench: error: client .* aborted\|client [0-9]* aborted' open)" -v held="$(grep -q '^kept 1000$' held && echo kept || echo lost)" \
	'{ n++; if ($3 > most) most = $3 }
	END { printf "%d answers on open ones, the slowest took %.1f ms, %d of 8 broke; %s; the session was %s\n", n, most / 1000, broken, new, held }'
ASK

while_asked() {
	local what=$1; shift
	inside "$client" sh /ask "$address" > /tmp/asked.$$ & local asked=$!
	sleep 3
	local from; from=$(now); "$@" > /tmp/done.$$ 2>&1 || { cat /tmp/done.$$; echo "that failed"; }
	local took=$(($(now) - from))
	kill -0 $asked 2>/dev/null || echo "that took longer than the asking: the next line says nothing"
	wait $asked; echo "$what ($took ms): $(cat /tmp/asked.$$)"; rm -f /tmp/asked.$$ /tmp/done.$$
}
nothing() { :; }
again() { vx machine stop "$database" --wait < /dev/null; vx machine start "$database" --wait < /dev/null; }

hotfix roll "$none" --undo-all > /dev/null
inside "$client" pgbench -h "$address" -U postgres -i -q postgres 2> /dev/null
for round in $(seq "$rounds"); do
	while_asked "$round nothing    " nothing
	while_asked "$round fixes in   " hotfix roll "$fixes"
	while_asked "$round fixes out  " hotfix roll "$none" --undo-all
	while_asked "$round a restart  " again
	sleep 2
done
