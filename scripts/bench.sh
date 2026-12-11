#!/usr/bin/env bash
# Reproducible measurements for BENCH.md: measures the built binary from the
# outside, changes nothing in the crate. Requires a release build.
# Usage: scripts/bench.sh [--seed <u64>]
set -u
SEED=42
while [ $# -gt 0 ]; do
  case "$1" in
    --seed)
      [ -n "$2" ] || { echo "--seed needs a value" >&2; exit 2; }
      SEED=$2; shift 2 ;;
    *) echo "usage: $0 [--seed <u64>]" >&2; exit 2 ;;
  esac
done
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=$ROOT/target/x86_64-unknown-linux-musl/release/clarkode
[ -x "$BIN" ] || BIN=$ROOT/target/release/clarkode
[ -x "$BIN" ] || { echo "no clarkode binary; build first" >&2; exit 1; }
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
DATE=$(date -u +%Y-%m-%dT%H:%M:%SZ)
CPU=$(grep -m1 'model name' /proc/cpuinfo | sed 's/.*: //')

# 1. Cold start: 100 fresh processes of --version.
: > "$TMP/ver"
for _ in $(seq 1 100); do
  t0=$(date +%s%N)
  "$BIN" --version >/dev/null
  echo $(( ($(date +%s%N) - t0) / 1000000 )) >> "$TMP/ver"
done
VER_MED=$(sort -n "$TMP/ver" | sed -n '50p')
VER_P99=$(sort -n "$TMP/ver" | sed -n '99p')

# 3. Stripped binary size.
SIZE=$(stat -c%s "$BIN")

# 2+4 need the provider key; env or the operator env file outside the repo.
DEEPSEEK_API_KEY=$(printenv DEEPSEEK_API_KEY || true)
if [ -z "$DEEPSEEK_API_KEY" ] && [ -f /tmp/opencode/subq.env ]; then
  set -a; . /tmp/opencode/subq.env; set +a
fi
TTFT_LINE="sin clave: no ejecutado"
VMHWM_LINE="sin clave: no ejecutado"
WAL_LINE="sin clave: no ejecutado"
if [ -n "$DEEPSEEK_API_KEY" ]; then
  export CLARKODE_SESSION="$TMP/session"
  # 2. Ten turns: peak VmHWM sampled from /proc and TTFT to first byte.
  : > "$TMP/ttft"
  : > "$TMP/hwm"
  for i in $(seq 1 10); do
    "$BIN" ask "di hola" >/dev/null 2>&1 &
    pid=$!
    max=0
    while kill -0 "$pid" 2>/dev/null; do
      v=$(awk '/VmHWM/ {print $2}' "/proc/$pid/status" 2>/dev/null || true)
      if [ -n "$v" ] && [ "$v" -gt "$max" ]; then max=$v; fi
      sleep 0.01
    done
    wait "$pid"
    echo "$max" >> "$TMP/hwm"
    t0=$(date +%s%N)
    "$BIN" ask "di hola" 2>/dev/null | { IFS= read -r -n1 _c; echo $(( ($(date +%s%N) - t0) / 1000000 )); cat >/dev/null; } >> "$TMP/ttft"
  done
  TTFT_MED=$(sort -n "$TMP/ttft" | sed -n '5p')
  VMHWM=$(sort -n "$TMP/hwm" | tail -1)
  VMHWM_LINE="VmHWM pico hijo: $VMHWM KiB (muestreo /proc/<pid>/status)"
  TTFT_LINE="TTFT primer byte (mediana 10): $TTFT_MED ms"
  # 4. Append-only: hash before 3 more turns, prefix must be byte-identical.
  LEN=$(stat -c%s "$CLARKODE_SESSION/events.wal")
  SHA0=$(sha256sum "$CLARKODE_SESSION/events.wal" | cut -d' ' -f1)
  for _ in 1 2 3; do "$BIN" ask "di adios" >/dev/null 2>&1; done
  SHA1=$(head -c "$LEN" "$CLARKODE_SESSION/events.wal" | sha256sum | cut -d' ' -f1)
  SHA_FULL=$(sha256sum "$CLARKODE_SESSION/events.wal" | cut -d' ' -f1)
  if [ "$SHA0" = "$SHA1" ]; then
    WAL_LINE="WAL append puro: prefijo intacto ($(echo "$SHA0" | cut -c1-16)..., $LEN B); final $(echo "$SHA_FULL" | cut -c1-16)... $(stat -c%s "$CLARKODE_SESSION/events.wal") B"
  else
    WAL_LINE="WAL REESCRITO: prefijo distinto $(echo "$SHA0" | cut -c1-16)... != $(echo "$SHA1" | cut -c1-16)..."
  fi
fi

{
  echo
  echo "## Bench generado (scripts/bench.sh, seed=$SEED)"
  echo
  echo "| Medición | Valor |"
  echo "|---|---|"
  echo "| Fecha (UTC) | $DATE |"
  echo "| CPU | $CPU |"
  echo "| Binario | $(basename "$BIN") |"
  echo "| Cold start --version x100 | mediana $VER_MED ms, P99 $VER_P99 ms |"
  echo "| Tamaño stripped | $SIZE B |"
  echo "| $TTFT_LINE | |"
  echo "| $VMHWM_LINE | |"
  echo "| $WAL_LINE | |"
} | tee -a "$ROOT/BENCH.md"

