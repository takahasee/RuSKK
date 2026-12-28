#!/bin/sh
set -eu
umask 022

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CONFIG="${ROOT}/launchd/config.env"

if [ ! -f "$CONFIG" ]; then
  echo "error: ${CONFIG} が見つかりません" >&2
  exit 1
fi

# shellcheck disable=SC1090
. "$CONFIG"

expand_path() {
  case "$1" in
    "~/"*) printf '%s\n' "${HOME}${1#\~}" ;;
    "~") printf '%s\n' "$HOME" ;;
    *) printf '%s\n' "$1" ;;
  esac
}

RUSKKSERV_BIN="${RUSKKSERV_BIN:-${SKK_PROXY_BIN:-}}"
: "${RUSKKSERV_BIN:?RUSKKSERV_BIN (or SKK_PROXY_BIN) is required}"
RUSKKSERV_BIN="$(expand_path "$RUSKKSERV_BIN")"

if [ ! -x "$RUSKKSERV_BIN" ]; then
  echo "error: ${RUSKKSERV_BIN} が見つかりません。先に cargo build --release を実行してください。" >&2
  exit 1
fi

APP_DIR="${HOME}/Applications/RuSKKservImporter.app"
CONTENTS_DIR="${APP_DIR}/Contents"
MACOS_DIR="${CONTENTS_DIR}/MacOS"

if [ -L "$APP_DIR" ] || [ -L "$CONTENTS_DIR" ]; then
  echo "error: ${APP_DIR} または配下がシンボリックリンクのため中止します" >&2
  exit 1
fi

mkdir -p "$APP_DIR"
# バンドル内の古い残留ファイルが --deep 署名対象に混入しないよう Contents をクリーン再構築する
rm -rf "$CONTENTS_DIR"
mkdir -p "$MACOS_DIR"

# Info.plist
cat <<EOF >"${CONTENTS_DIR}/Info.plist"
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>com.ruskkserv.importer</string>
    <key>CFBundleName</key>
    <string>RuSKKservImporter</string>
    <key>CFBundleExecutable</key>
    <string>RuSKKservImporter</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSUIElement</key>
    <true/>
</dict>
</plist>
EOF

# Binary copy
cp -p "$RUSKKSERV_BIN" "${MACOS_DIR}/RuSKKservImporter"
chmod 755 "$APP_DIR" "$CONTENTS_DIR" "$MACOS_DIR" "${MACOS_DIR}/RuSKKservImporter"
chmod 644 "${CONTENTS_DIR}/Info.plist"
chmod -R go-w "$APP_DIR"

# 署名処理: RUSKKSERV_CODESIGN_IDENTITY が指定されていれば Keychain の証明書で厳密署名する。
# 未指定時は、再コンパイル後も macOS の TCC 権限を引き継ぐため、識別子固定の ad-hoc 署名にフォールバックする
# （※同一マシン上の他バイナリが同 Identifier で ad-hoc 署名すれば TCC 権限を継承できるトレードオフがある）。
if [ -n "${RUSKKSERV_CODESIGN_IDENTITY:-}" ]; then
  if ! /usr/bin/security find-identity -v -p codesigning 2>/dev/null | grep -F -- "$RUSKKSERV_CODESIGN_IDENTITY" >/dev/null 2>&1; then
    echo "error: 指定されたコード署名証明書が Keychain に見つかりません: ${RUSKKSERV_CODESIGN_IDENTITY}" >&2
    echo "  ./scripts/setup-codesign-cert.sh create で作成・信頼設定を行うか、--check で確認してください。" >&2
    exit 1
  fi
  /usr/bin/codesign --force --deep --sign "$RUSKKSERV_CODESIGN_IDENTITY" --identifier "com.ruskkserv.importer" "$APP_DIR"
else
  /usr/bin/codesign --force --deep --sign - --identifier "com.ruskkserv.importer" -r='designated => identifier "com.ruskkserv.importer"' "$APP_DIR"
fi

/usr/bin/codesign --verify --deep --strict "$APP_DIR"

echo "Successfully built RuSKKservImporter.app at ${APP_DIR}"

