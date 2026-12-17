#!/usr/bin/env bash
# Builds a signed + notarized universal release of Cuecast, ready to give to anyone.
#
# Required:
#   APPLE_SIGNING_IDENTITY   "Developer ID Application: Your Name (TEAMID)"
#   notarization, either:    APPLE_ID + APPLE_PASSWORD (app-specific password) + APPLE_TEAM_ID
#                        or: APPLE_API_KEY + APPLE_API_ISSUER + APPLE_API_KEY_PATH
# Optional (auto-updates):
#   CUECAST_UPDATE_URL       https://your-host/cuecast/latest.json  (where you'll upload latest.json).
#                            Without it the app checks GitHub Releases, but no update files are made.
#   CUECAST_DOWNLOAD_BASE    https://your-host/cuecast/             (where you'll upload the .app.tar.gz)
#   TAURI_SIGNING_PRIVATE_KEY_PATH  defaults to ~/.tauri/cuecast-updater.key (keep it secret, back it up)
#
# Before each release: bump "version" and bundle.macOS.bundleVersion in src-tauri/tauri.conf.json.
set -euo pipefail
cd "$(dirname "$0")/.."

die() { echo "error: $*" >&2; exit 1; }
[[ -n "${APPLE_SIGNING_IDENTITY:-}" ]] || die "set APPLE_SIGNING_IDENTITY (see the top of this script)"
security find-identity -v -p codesigning | grep -qF "$APPLE_SIGNING_IDENTITY" \
  || die "signing identity not found in your keychain: $APPLE_SIGNING_IDENTITY"
if [[ -z "${APPLE_ID:-}${APPLE_API_KEY:-}" ]]; then
  die "set APPLE_ID/APPLE_PASSWORD/APPLE_TEAM_ID or APPLE_API_KEY/APPLE_API_ISSUER/APPLE_API_KEY_PATH for notarization"
fi
rustup target list --installed | grep -q x86_64-apple-darwin || rustup target add x86_64-apple-darwin

VERSION=$(python3 -c "import json;print(json.load(open('src-tauri/tauri.conf.json'))['version'])")
echo "==> Cuecast $VERSION"

python3 scripts/gen-licenses.py

UPDATER=false
if [[ -n "${CUECAST_UPDATE_URL:-}" ]]; then
  UPDATER=true
  KEY="${TAURI_SIGNING_PRIVATE_KEY_PATH:-$HOME/.tauri/cuecast-updater.key}"
  [[ -f "$KEY" ]] || die "updater key not found: $KEY"
  export TAURI_SIGNING_PRIVATE_KEY="$(cat "$KEY")"
  export TAURI_SIGNING_PRIVATE_KEY_PASSWORD="${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}"
  export CUECAST_UPDATE_URL
fi

CONFIG=$(python3 - <<PY
import json
print(json.dumps({"bundle": {"createUpdaterArtifacts": $( $UPDATER && echo True || echo False ),
                             "macOS": {"signingIdentity": "$APPLE_SIGNING_IDENTITY"}}}))
PY
)

echo "==> Building, signing and notarizing (this takes several minutes)"
(cd src-tauri && cargo tauri build --target universal-apple-darwin --config "$CONFIG")

OUT=src-tauri/target/universal-apple-darwin/release/bundle
APP="$OUT/macos/Cuecast.app"
DMG=$(ls "$OUT"/dmg/*.dmg | head -1)

echo "==> Notarizing the disk image"
if [[ -n "${APPLE_API_KEY:-}" ]]; then
  xcrun notarytool submit "$DMG" --key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY" --issuer "$APPLE_API_ISSUER" --wait
else
  xcrun notarytool submit "$DMG" --apple-id "$APPLE_ID" --password "$APPLE_PASSWORD" --team-id "$APPLE_TEAM_ID" --wait
fi
xcrun stapler staple "$DMG"

echo "==> Verifying"
codesign --verify --deep --strict --verbose=1 "$APP"
codesign -d --entitlements - "$APP" 2>/dev/null | grep -q "device.camera" || die "camera entitlement missing"
spctl -a -vv "$APP"
xcrun stapler validate "$APP"
spctl -a -t open --context context:primary-signature -vv "$DMG"

if $UPDATER; then
  TARBALL=$(ls "$OUT"/macos/*.app.tar.gz | head -1)
  SIG=$(cat "$TARBALL.sig")
  BASE="${CUECAST_DOWNLOAD_BASE:-$(dirname "$CUECAST_UPDATE_URL")/}"
  URL="${BASE%/}/$(basename "$TARBALL" | sed 's/ /%20/g')"
  python3 - "$VERSION" "$URL" "$SIG" > "$OUT/latest.json" <<'PY'
import json, sys, datetime
v, url, sig = sys.argv[1:]
plat = {"signature": sig, "url": url}
print(json.dumps({"version": v, "notes": f"Cuecast {v}",
                  "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
                  "platforms": {"darwin-aarch64": plat, "darwin-x86_64": plat}}, indent=2))
PY
  echo "==> Upload for auto-update: $TARBALL  and  $OUT/latest.json"
fi

echo
echo "Done. Give people: $DMG"
