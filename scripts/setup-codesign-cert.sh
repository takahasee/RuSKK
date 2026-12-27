#!/bin/sh
set -eu
umask 077

APP_DIR="${HOME}/Applications/RuSKKservImporter.app"
KEYCHAIN="${HOME}/Library/Keychains/login.keychain-db"

usage() {
  cat <<EOF
Usage: $0 [--check | create [CERT_NAME]]

  --check            現在のコード署名用証明書と RuSKKservImporter.app の署名状態を確認
  create [CERT_NAME] キーチェーンへ自己署名コード署名証明書を作成・登録
                     （既定名: "RuSKKserv Local Signer"）
EOF
}

do_check() {
  echo "=== Keychain のコード署名用証明書 (security find-identity) ==="
  /usr/bin/security find-identity -v -p codesigning || true

  echo ""
  echo "=== RuSKKservImporter.app の署名状態 ==="
  if [ -d "$APP_DIR" ]; then
    /usr/bin/codesign -dvvv "$APP_DIR" 2>&1 || true
    echo "--- Designated Requirement ---"
    /usr/bin/codesign -d -r- "$APP_DIR" 2>&1 || true
    echo "--- Strict Verify ---"
    if /usr/bin/codesign --verify --deep --strict "$APP_DIR" 2>&1; then
      echo "codesign --verify: OK"
    else
      echo "codesign --verify: FAILED" >&2
      return 1
    fi
  else
    echo "未ビルドです: ${APP_DIR}"
  fi
}

do_create() {
  cert_name="${1:-RuSKKserv Local Signer}"
  case "$cert_name" in
    ""|*["$(printf '\r\n\t')"]*|*\"*|*\'*|*=*|*\\*|*\$*|*\#*|*\;*|*'['*|*']'*)
      echo "error: CERT_NAME に不正な文字が含まれています" >&2
      exit 1
      ;;
  esac

  if ! command -v openssl >/dev/null 2>&1; then
    echo "error: openssl コマンドが見つかりません" >&2
    exit 1
  fi

  tmpdir="$(mktemp -d)"
  trap 'rm -rf "$tmpdir"' EXIT HUP INT TERM

  cat >"${tmpdir}/ext.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions = codesign_ext
prompt = no

[dn]
CN = ${cert_name}

[codesign_ext]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
EOF

  openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
    -keyout "${tmpdir}/key.pem" \
    -out "${tmpdir}/cert.pem" \
    -config "${tmpdir}/ext.cnf" >/dev/null 2>&1

  # コマンドライン引数（ps 出力）へ秘密パスフレーズ文字列を露出させない（CWE-214 対策）ため、
  # umask 077 で保護された 0700 一時ディレクトリ内のみで短命の PKCS#12 を生成し、インポート直後に削除する
  openssl pkcs12 -export \
    -inkey "${tmpdir}/key.pem" \
    -in "${tmpdir}/cert.pem" \
    -out "${tmpdir}/cert.p12" \
    -passout pass: >/dev/null 2>&1

  /usr/bin/security import "${tmpdir}/cert.p12" \
    -k "$KEYCHAIN" \
    -P "" \
    -T /usr/bin/codesign
  rm -f "${tmpdir}/cert.p12" "${tmpdir}/key.pem"

  echo "証明書「${cert_name}」を ${KEYCHAIN} にインポートしました。"
  echo ""
  echo "【次の手順（重要）】"
  echo "1.「キーチェーンアクセス.app」で「${cert_name}」を開き、信頼設定の「コード署名」を「常に信頼」に変更してください"
  echo "   （または以下を実行: security add-trusted-cert -p codeSign -k \"$KEYCHAIN\" ...）。"
  echo "2. ./scripts/setup-codesign-cert.sh --check で有効なコード署名証明書として表示されることを確認してください。"
  echo "3. launchd/config.env に以下を追記し、./scripts/install-launchd.sh install を再実行してください："
  echo "     RUSKKSERV_CODESIGN_IDENTITY=\"${cert_name}\""
  echo "4. 署名切り替え後は「システム設定 → プライバシーとセキュリティ → フルディスクアクセス」で"
  echo "   RuSKKservImporter.app の許可状態を再確認してください。"
}

case "${1:-}" in
  ""|-h|--help|help)
    usage
    ;;
  --check|check)
    do_check
    ;;
  create)
    shift
    do_create "${1:-}"
    ;;
  *)
    echo "unknown command: $1" >&2
    usage
    exit 1
    ;;
esac
