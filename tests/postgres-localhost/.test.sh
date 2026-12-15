set -e

wait_for_processes
wait_for_port "$PGPORT"
pg_isready -d template1

probe_stderr="$(bash -c "$POSTGRES_READY_PROBE" 2>&1 >/dev/null)"
if [[ -n "$probe_stderr" ]]; then
  printf '%s\n' "$probe_stderr" >&2
  exit 1
fi
