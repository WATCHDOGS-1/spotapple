#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_PATH="/Applications/SpotApple.app"
LOCAL_CERT_NAME="SpotApple Local Signing"
LOGIN_KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"

FORCE_ADHOC=0
TRUST_CERT=0
SKIP_TESTS=0

for arg in "$@"; do
  case "$arg" in
    --ad-hoc)
      FORCE_ADHOC=1
      ;;
    --trust-cert)
      TRUST_CERT=1
      ;;
    --skip-tests)
      SKIP_TESTS=1
      ;;
    -h|--help)
      cat <<'EOF'
Usage: build_app.sh [OPTIONS]

Options:
  --ad-hoc       Sign ad-hoc (-s -) instead of using a persistent local certificate
  --trust-cert   Add the local signing cert to user trust settings (codeSign policy)
  --skip-tests   Skip cargo test before release build
  -h, --help     Show this help

Environment:
  SPOTAPPLE_SIGN_IDENTITY   Override codesign identity (name or SHA-1)
EOF
      exit 0
      ;;
    *)
      echo "Unknown argument: $arg" >&2
      exit 2
      ;;
  esac
done

find_local_signing_hash() {
  local name="$1"
  local kc="$2"
  security find-identity -p codesigning "$kc" 2>/dev/null \
    | awk -v target="\"$name\"" 'index($0, target) > 0 { print $2; exit }' || true
}

ensure_local_signing_identity() {
  if [ "$FORCE_ADHOC" -eq 1 ]; then
    echo "-"
    return 0
  fi

  if [ -n "${SPOTAPPLE_SIGN_IDENTITY:-}" ]; then
    echo "$SPOTAPPLE_SIGN_IDENTITY"
    return 0
  fi

  # Prefer any already-trusted Apple Developer / Distribution identity if explicitly desired,
  # otherwise reuse or create a dedicated persistent local cert so TCC never re-prompts on rebuilds.
  if [ ! -f "$LOGIN_KEYCHAIN" ]; then
    echo "WARN: Login keychain not found at $LOGIN_KEYCHAIN; falling back to ad-hoc signing." >&2
    echo "-"
    return 0
  fi

  local existing_hash
  existing_hash="$(find_local_signing_hash "$LOCAL_CERT_NAME" "$LOGIN_KEYCHAIN")"
  if [ -n "$existing_hash" ]; then
    echo "$existing_hash"
    return 0
  fi

  if ! command -v openssl >/dev/null 2>&1; then
    echo "WARN: openssl not found; falling back to ad-hoc signing." >&2
    echo "-"
    return 0
  fi

  _CERT_TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/spotapple_cert.XXXXXX")"
  trap 'rm -rf "${_CERT_TMP_DIR:-}"' EXIT
  local tmp_dir="$_CERT_TMP_DIR"

  cat > "$tmp_dir/cert.cnf" <<EOF
[req]
distinguished_name = req_dn
x509_extensions = v3_codesign
prompt = no

[req_dn]
CN = $LOCAL_CERT_NAME

[v3_codesign]
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
basicConstraints = critical, CA:false
EOF

  local pass="spotapple-local-cert"
  if openssl req -x509 -newkey rsa:2048 -days 3650 -nodes \
      -keyout "$tmp_dir/cert.key" -out "$tmp_dir/cert.crt" \
      -config "$tmp_dir/cert.cnf" >/dev/null 2>&1 \
    && openssl pkcs12 -export \
      -in "$tmp_dir/cert.crt" -inkey "$tmp_dir/cert.key" \
      -out "$tmp_dir/cert.p12" -passout "pass:$pass" >/dev/null 2>&1 \
    && security import "$tmp_dir/cert.p12" -k "$LOGIN_KEYCHAIN" \
      -P "$pass" -T /usr/bin/codesign >/dev/null 2>&1; then
    if [ "$TRUST_CERT" -eq 1 ]; then
      security add-trusted-cert -r trustRoot -p codeSign -k "$LOGIN_KEYCHAIN" "$tmp_dir/cert.crt" || true
    fi
    local created_hash
    created_hash="$(find_local_signing_hash "$LOCAL_CERT_NAME" "$LOGIN_KEYCHAIN")"
    if [ -n "$created_hash" ]; then
      echo "Created persistent local signing certificate: $LOCAL_CERT_NAME ($created_hash)" >&2
      echo "$created_hash"
      return 0
    fi
  fi

  echo "WARN: Could not create/import local signing certificate; falling back to ad-hoc signing." >&2
  echo "-"
}

export PATH="$HOME/.cargo/bin:$PATH"
cd "$ROOT"

if [ "$SKIP_TESTS" -eq 0 ]; then
  cargo test
fi
cargo build --release

SIGN_IDENTITY="$(ensure_local_signing_identity)"

mkdir -p "$APP_PATH/Contents/MacOS" "$APP_PATH/Contents/Resources"
cp -f "$ROOT/target/release/spotapple" "$APP_PATH/Contents/MacOS/spotapple"
chmod 755 "$APP_PATH/Contents/MacOS/spotapple"
cp -f "$ROOT/bundle/Info.plist" "$APP_PATH/Contents/Info.plist"
if [ -f "$ROOT/assets/AppIcon.icns" ]; then
  cp -f "$ROOT/assets/AppIcon.icns" "$APP_PATH/Contents/Resources/AppIcon.icns"
fi
xattr -dr com.apple.quarantine "$APP_PATH" 2>/dev/null || true

codesign --force --deep -s "$SIGN_IDENTITY" "$APP_PATH"
codesign --verify --deep --strict "$APP_PATH"

DESIGNATED_REQ="$(codesign -d -r- "$APP_PATH" 2>&1 | awk -F'=> ' '/designated =>/{print $2; exit}')"
echo "Built and installed: $APP_PATH"
echo "Designated requirement: ${DESIGNATED_REQ:-unknown}"
if [[ "$DESIGNATED_REQ" == *"cdhash"* ]]; then
  echo "Signing mode: ad-hoc (CDHash-pinned — Accessibility must be re-granted after rebuilds)"
else
  echo "Signing mode: persistent certificate (Accessibility permission persists across rebuilds)"
fi
