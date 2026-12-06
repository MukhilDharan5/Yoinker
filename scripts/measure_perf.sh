#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
YOINKER="${ROOT_DIR}/target/release/yoinker"
YOINKERD="${ROOT_DIR}/target/release/yoinkerd"

if [ ! -x "$YOINKER" ] || [ ! -x "$YOINKERD" ]; then
  echo "Build release binaries first: cargo build --release --locked"
  exit 1
fi

TMP_HOME="$(mktemp -d /tmp/yoinker-bench.XXXXXX)"
cleanup() {
  if [ -n "${DAEMON_PID:-}" ] && kill -0 "$DAEMON_PID" 2>/dev/null; then
    kill "$DAEMON_PID" 2>/dev/null || true
    wait "$DAEMON_PID" 2>/dev/null || true
  fi
  rm -rf "$TMP_HOME"
}
trap cleanup EXIT

export HOME="$TMP_HOME"
export XDG_CONFIG_HOME="$TMP_HOME/config"
export XDG_STATE_HOME="$TMP_HOME/state"
export XDG_RUNTIME_DIR="$TMP_HOME/run"
mkdir -p "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "$XDG_RUNTIME_DIR"

echo "=== CLI Startup Latency ==="
for i in 1 2 3; do
  python3 -c "import subprocess, time; t0=time.perf_counter(); subprocess.run(['$YOINKER','version'],check=True,stdout=subprocess.DEVNULL); print(f'version run $i: {(time.perf_counter()-t0)*1000:.2f} ms')"
done

"$YOINKERD" &
DAEMON_PID=$!
for _ in $(seq 1 30); do
  if "$YOINKER" daemon status >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done

echo "=== Initial Resource Footprint ==="
ps -o pid,rss,vsz,%cpu,%mem,comm -p "$DAEMON_PID"
grep -E "VmRSS|VmSize|VmHWM|Threads" "/proc/${DAEMON_PID}/status"

echo "=== Idle Observation (10s window) ==="
CPU_BEFORE="$(awk '{print $14+$15}' "/proc/${DAEMON_PID}/stat")"
sleep 10
CPU_AFTER="$(awk '{print $14+$15}' "/proc/${DAEMON_PID}/stat")"
CLK_TCK="$(getconf CLK_TCK)"
python3 -c "
ticks = $CPU_AFTER - $CPU_BEFORE
pct = (ticks / float($CLK_TCK)) / 10.0 * 100.0
print(f'Idle CPU ticks over 10s: {ticks} ({pct:.3f}% CPU)')
"
grep -E "VmRSS|VmHWM|Threads|voluntary_ctxt_switches|nonvoluntary_ctxt_switches" "/proc/${DAEMON_PID}/status"

echo "=== IPC Ping + Status Latency ==="
python3 -c "
import subprocess, time
for cmd in [['daemon', 'status'], ['status', '--json']]:
    t0 = time.perf_counter()
    subprocess.run(['$YOINKER', *cmd], check=True, stdout=subprocess.DEVNULL)
    print(f'yoinker {\" \".join(cmd)}: {(time.perf_counter()-t0)*1000:.2f} ms')
"
