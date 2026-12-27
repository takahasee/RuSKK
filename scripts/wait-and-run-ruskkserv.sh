#!/bin/sh
set -eu

AZOOKEY_HOST="${AZOOKEY_HOST:-127.0.0.1}"
AZOOKEY_PORT="${AZOOKEY_PORT:-1180}"
YASKKSERV2_HOST="${YASKKSERV2_HOST:-127.0.0.1}"
YASKKSERV2_PORT="${YASKKSERV2_PORT:-1179}"
WAIT_SECONDS="${WAIT_SECONDS:-120}"
AZOOKEY_WAIT_SECONDS="${AZOOKEY_WAIT_SECONDS:-3}"
TARGET_BIN="${RUSKKSERV_BIN:-${SKK_PROXY_BIN:-}}"

case "$WAIT_SECONDS" in
  ""|*[!0-9]*)
    echo "error: WAIT_SECONDS must be a non-negative integer: ${WAIT_SECONDS}" >&2
    exit 1
    ;;
esac

case "$AZOOKEY_WAIT_SECONDS" in
  ""|*[!0-9]*)
    echo "error: AZOOKEY_WAIT_SECONDS must be a non-negative integer: ${AZOOKEY_WAIT_SECONDS}" >&2
    exit 1
    ;;
esac

if [ -z "$TARGET_BIN" ] || [ ! -x "$TARGET_BIN" ]; then
  echo "error: executable RUSKKSERV_BIN not found: ${TARGET_BIN}" >&2
  exit 1
fi

wait_port() {
  host="$1"
  port="$2"
  name="$3"
  max_seconds="$4"
  required="$5"
  max_ticks=$((max_seconds * 5))
  ticks=0

  while [ "$ticks" -lt "$max_ticks" ]; do
    if /usr/bin/nc -w 1 -z "$host" "$port" 2>/dev/null; then
      return 0
    fi
    /bin/sleep 0.2
    ticks=$((ticks + 1))
  done

  if [ "$required" = "1" ]; then
    echo "timeout waiting for ${name} at ${host}:${port}" >&2
    return 1
  fi

  echo "warning: ${name} (${host}:${port}) is not up yet after ${max_seconds}s — starting ruskkserv without blocking" >&2
  return 0
}

# yaskkserv2 (LaunchAgent, primary) は 0.2 秒周期で起動完了を待機
wait_port "$YASKKSERV2_HOST" "$YASKKSERV2_PORT" "yaskkserv2" "$WAIT_SECONDS" "1"
# azooKey SKKServ (GUI, fallback) は短時間のみ確認し、未起動でもプロキシ起動をブロックしない
wait_port "$AZOOKEY_HOST" "$AZOOKEY_PORT" "azooKey SKKServ" "$AZOOKEY_WAIT_SECONDS" "0"

exec "$TARGET_BIN" "$@"
