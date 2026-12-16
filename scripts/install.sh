#!/usr/bin/env bash
# Builds Cuecast on this Mac and installs it into /Applications.
#
#   curl -fsSL https://raw.githubusercontent.com/SecFathy/Cuecast/main/scripts/install.sh | bash
#
# or, from a clone: scripts/install.sh
set -euo pipefail

REPO_URL="${CUECAST_REPO_URL:-https://github.com/SecFathy/Cuecast.git}"
REF="${CUECAST_REF:-main}"

say() { printf '\033[1m==> %s\033[0m\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

[[ "$(uname -s)" == "Darwin" ]] || die "Cuecast runs on macOS only."
major=$(sw_vers -productVersion | cut -d. -f1)
(( major >= 15 )) || die "Cuecast needs macOS 15 Sequoia or later (this Mac has $(sw_vers -productVersion))."

if ! xcode-select -p >/dev/null 2>&1; then
  xcode-select --install || true
  die "Install the Xcode Command Line Tools from the dialog that just opened, then run this again."
fi

if ! command -v cargo >/dev/null 2>&1; then
  [[ -f "$HOME/.cargo/env" ]] && source "$HOME/.cargo/env"
fi
if ! command -v cargo >/dev/null 2>&1; then
  say "Installing the Rust toolchain (rustup)"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
  source "$HOME/.cargo/env"
fi

if ! cargo tauri --version 2>/dev/null | grep -q '^tauri-cli 2\.'; then
  say "Installing the Tauri CLI (takes a few minutes the first time)"
  cargo install tauri-cli --version "^2" --locked
fi

script_dir=""
if [[ -f "${BASH_SOURCE[0]:-}" ]]; then
  script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
fi
if [[ -n "$script_dir" && -f "$script_dir/../src-tauri/tauri.conf.json" ]]; then
  src=$(cd "$script_dir/.." && pwd)
else
  src="$HOME/Library/Caches/Cuecast/source"
  if [[ -d "$src/.git" ]]; then
    say "Updating the Cuecast source"
    git -C "$src" fetch --depth 1 origin "$REF"
    git -C "$src" checkout -q --force FETCH_HEAD
  else
    say "Downloading the Cuecast source"
    rm -rf "$src"
    mkdir -p "$(dirname "$src")"
    git clone --depth 1 --branch "$REF" "$REPO_URL" "$src"
  fi
fi

say "Building Cuecast (takes a few minutes the first time)"
(cd "$src/src-tauri" && cargo tauri build --bundles app)
built="$src/src-tauri/target/release/bundle/macos/Cuecast.app"
[[ -d "$built" ]] || die "build finished but $built is missing"

dest_dir=/Applications
[[ -w "$dest_dir" ]] || dest_dir="$HOME/Applications"
mkdir -p "$dest_dir"
dest="$dest_dir/Cuecast.app"

if pgrep -xq cuecast; then
  say "Quitting the running Cuecast"
  osascript -e 'quit app "Cuecast"' >/dev/null 2>&1 || true
  sleep 2
fi

say "Installing to $dest"
rm -rf "$dest"
ditto "$built" "$dest"
open "$dest"
say "Done. Cuecast is in $dest_dir and opens from Launchpad, Spotlight or the Dock."
