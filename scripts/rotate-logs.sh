#!/bin/sh
set -eu
umask 077

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CONFIG="${ROOT}/launchd/config.env"

expand_path() {
  case "$1" in
    "~/"*) printf '%s\n' "${HOME}${1#\~}" ;;
    "~") printf '%s\n' "$HOME" ;;
    *) printf '%s\n' "$1" ;;
  esac
}

# 環境変数での明示指定がある場合は config.env より優先する
_ENV_LOG_DIR="${LOG_DIR:-}"
_ENV_MAX_BYTES="${RUSKKSERV_LOG_MAX_BYTES:-}"
_ENV_BACKUPS="${RUSKKSERV_LOG_BACKUPS:-}"

if [ -f "$CONFIG" ]; then
  # shellcheck disable=SC1090
  . "$CONFIG"
fi

if [ -n "$_ENV_LOG_DIR" ]; then
  LOG_DIR="$_ENV_LOG_DIR"
fi
if [ -n "$_ENV_MAX_BYTES" ]; then
  RUSKKSERV_LOG_MAX_BYTES="$_ENV_MAX_BYTES"
fi
if [ -n "$_ENV_BACKUPS" ]; then
  RUSKKSERV_LOG_BACKUPS="$_ENV_BACKUPS"
fi

LOG_DIR="$(expand_path "${LOG_DIR:-${HOME}/Library/Logs/ruskkserv}")"
RUSKKSERV_LOG_MAX_BYTES="${RUSKKSERV_LOG_MAX_BYTES:-1048576}"
RUSKKSERV_LOG_BACKUPS="${RUSKKSERV_LOG_BACKUPS:-3}"

case "$RUSKKSERV_LOG_MAX_BYTES" in
  ""|0|*[!0-9]*)
    echo "error: RUSKKSERV_LOG_MAX_BYTES は正の整数を指定してください: ${RUSKKSERV_LOG_MAX_BYTES}" >&2
    exit 1
    ;;
esac

case "$RUSKKSERV_LOG_BACKUPS" in
  ""|0|*[!0-9]*)
    echo "error: RUSKKSERV_LOG_BACKUPS は正の整数を指定してください: ${RUSKKSERV_LOG_BACKUPS}" >&2
    exit 1
    ;;
esac

if [ -L "$LOG_DIR" ]; then
  echo "error: LOG_DIR がシンボリックリンクのためローテーションを中止します: ${LOG_DIR}" >&2
  exit 1
fi

if [ ! -d "$LOG_DIR" ]; then
  exit 0
fi

chmod 700 "$LOG_DIR"

for name in ruskkserv.log ruskkserv.err.log yaskkserv2.log yaskkserv2.err.log import.log import.error.log; do
  f="${LOG_DIR}/${name}"

  if [ -L "$f" ]; then
    echo "warning: シンボリックリンクのためスキップします: ${f}" >&2
    continue
  fi
  if [ ! -f "$f" ]; then
    continue
  fi

  chmod 600 "$f"
  size="$(/usr/bin/stat -f '%z' "$f")"
  if [ "$size" -lt "$RUSKKSERV_LOG_MAX_BYTES" ]; then
    continue
  fi

  # バックアップ先にシンボリックリンクが存在しないか事前検証（CWE-59 対策）
  symlink_detected=0
  i=1
  while [ "$i" -le "$RUSKKSERV_LOG_BACKUPS" ]; do
    if [ -L "${f}.${i}" ]; then
      symlink_detected=1
      break
    fi
    i=$((i + 1))
  done
  if [ "$symlink_detected" = "1" ]; then
    echo "warning: バックアップ先がシンボリックリンクのためスキップします: ${f}" >&2
    continue
  fi

  # 世代シフト（古い順から上書き）
  i=$((RUSKKSERV_LOG_BACKUPS - 1))
  while [ "$i" -ge 1 ]; do
    src="${f}.${i}"
    dst="${f}.$((i + 1))"
    if [ -e "$src" ]; then
      mv -f "$src" "$dst"
    fi
    i=$((i - 1))
  done

  # LaunchAgent の O_APPEND ファイル記述子（inode）を保持するため copytruncate 方式で退避・切り詰め
  cp -p "$f" "${f}.1"
  chmod 600 "${f}.1"
  : >"$f"
done
