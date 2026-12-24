#!/usr/bin/env bash
# Builds Cuecast on this Mac and installs it into /Applications.
#
#   curl -fsSL https://raw.githubusercontent.com/SecFathy/Cuecast/main/scripts/install.sh | bash
#
# or, from a clone: git pull && scripts/install.sh
set -euo pipefail

REPO_URL="${CUECAST_REPO_URL:-https://github.com/SecFathy/Cuecast.git}"
REF="${CUECAST_REF:-main}"
CACHE_SRC="$HOME/Library/Caches/Cuecast/source"
CACHE_MARKER=".cuecast-installer"
MIN_RUST_MINOR=92
QUIT_TIMEOUT_SECONDS=60

say() { printf '\033[1m==> %s\033[0m\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

check_mac() {
  [[ "$(uname -s)" == "Darwin" ]] || die "Cuecast runs on macOS only."
  local major
  major=$(sw_vers -productVersion | cut -d. -f1)
  (( major >= 15 )) || die "Cuecast needs macOS 15 Sequoia or later (this Mac has $(sw_vers -productVersion))."
  if ! xcode-select -p >/dev/null 2>&1; then
    xcode-select --install || true
    die "Install the Xcode Command Line Tools from the dialog that just opened, then run this again."
  fi
}

fetch_into() {
  local dir=$1
  git -C "$dir" fetch --depth 1 origin "$REF"
  git -C "$dir" checkout -q --force FETCH_HEAD
}

resolve_source() {
  local script_dir=""
  if [[ -f "${BASH_SOURCE[0]:-}" ]]; then
    script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
  fi
  if [[ -n "$script_dir" && -f "$script_dir/../src-tauri/tauri.conf.json" ]]; then
    src=$(cd "$script_dir/.." && pwd)
    say "Building the clone at $src as it is (run git pull first to update it)"
    return
  fi

  src=$CACHE_SRC
  if [[ -f "$src/$CACHE_MARKER" && -d "$src/.git" ]] \
    && [[ "$(git -C "$src" remote get-url origin 2>/dev/null)" == "$REPO_URL" ]]; then
    say "Updating the Cuecast source"
    fetch_into "$src"
    return
  fi

  if [[ -e "$src" ]]; then
    [[ -f "$src/$CACHE_MARKER" ]] \
      || die "$src exists but this installer didn't create it. Move it away, then run this again."
    rm -rf "$src"
  fi
  say "Downloading the Cuecast source"
  mkdir -p "$src"
  touch "$src/$CACHE_MARKER"
  git -C "$src" init -q
  printf '%s\n' "/$CACHE_MARKER" >>"$src/.git/info/exclude"
  git -C "$src" remote add origin "$REPO_URL"
  fetch_into "$src"
}

rust_is_new_enough() {
  local version major rest minor
  version=$(rustc --version 2>/dev/null | awk '{print $2}') || return 1
  major=${version%%.*}
  rest=${version#*.}
  minor=${rest%%.*}
  [[ "$major" =~ ^[0-9]+$ && "$minor" =~ ^[0-9]+$ ]] || return 1
  (( major > 1 || (major == 1 && minor >= MIN_RUST_MINOR) ))
}

ensure_rust() {
  local cargo_env="${CARGO_HOME:-$HOME/.cargo}/env"
  if ! command -v cargo >/dev/null 2>&1 && [[ -f "$cargo_env" ]]; then
    # shellcheck source=/dev/null
    source "$cargo_env"
  fi
  if ! command -v cargo >/dev/null 2>&1; then
    say "Installing the Rust toolchain (rustup)"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
    # shellcheck source=/dev/null
    source "$cargo_env"
  fi

  if ! rust_is_new_enough; then
    local found
    found=$(rustc --version 2>/dev/null || echo "no rustc")
    if command -v rustup >/dev/null 2>&1; then
      say "Updating Rust ($found is too old)"
      rustup update stable
    fi
    rust_is_new_enough || die "Cuecast needs Rust 1.$MIN_RUST_MINOR or later, but this Mac has $found.
If you use rustup, run: rustup default stable && rustup update stable
Otherwise update Rust the way you installed it (for example brew upgrade rust), then run this again."
  fi

  if ! cargo tauri --version 2>/dev/null | grep -q '^tauri-cli 2\.'; then
    say "Installing the Tauri CLI (takes a few minutes the first time)"
    cargo install tauri-cli --version "^2" --locked
  fi
}

build_app() {
  say "Building Cuecast (takes a few minutes the first time)"
  local target_dir
  target_dir=$(cargo metadata --format-version 1 --no-deps \
    | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
  [[ -n "$target_dir" ]] || die "couldn't find Cargo's target directory"
  cargo tauri build --bundles app
  built="$target_dir/release/bundle/macos/Cuecast.app"
  [[ -d "$built" ]] || die "build finished but $built is missing"
}

choose_destination() {
  local system=/Applications user="$HOME/Applications"
  if [[ -n "${CUECAST_INSTALL_DIR:-}" ]]; then
    dest_dir=$CUECAST_INSTALL_DIR
  elif [[ -d "$system/Cuecast.app" ]]; then
    dest_dir=$system
    [[ -d "$user/Cuecast.app" ]] && warn "another copy is in $user; delete it so only one Cuecast is left."
  elif [[ -d "$user/Cuecast.app" ]]; then
    dest_dir=$user
  elif [[ -w "$system" ]]; then
    dest_dir=$system
  else
    dest_dir=$user
  fi
  mkdir -p "$dest_dir"
  [[ -w "$dest_dir" ]] \
    || die "this account can't write to $dest_dir. If Cuecast is already there, ask an administrator to delete $dest_dir/Cuecast.app, then run this again."
  dest="$dest_dir/Cuecast.app"
}

# The app itself, not the "cuecast --mcp" helpers that AI apps keep running.
cuecast_running() {
  local pid
  for pid in $(pgrep -u "$(id -u)" -x cuecast); do
    [[ "$(ps -o args= -p "$pid" 2>/dev/null)" == *" --mcp"* ]] || return 0
  done
  return 1
}

quit_running_cuecast() {
  cuecast_running || return 0
  say "Quitting the running Cuecast"
  osascript -e 'quit app "Cuecast"' >/dev/null 2>&1 || true
  local waited=0
  while cuecast_running; do
    (( waited < QUIT_TIMEOUT_SECONDS )) \
      || die "Cuecast is still running (it may be saving a recording). Quit it, then run this again. Nothing was changed."
    sleep 1
    waited=$(( waited + 1 ))
  done
}

install_app() {
  local staged="$dest_dir/.Cuecast-new-$$" old="$dest_dir/.Cuecast-old-$$"
  say "Installing to $dest"
  rm -rf "$staged"
  if ! ditto "$built" "$staged"; then
    rm -rf "$staged"
    die "couldn't copy Cuecast to $dest_dir. The installed copy wasn't changed."
  fi
  if [[ -e "$dest" ]] && ! mv "$dest" "$old"; then
    rm -rf "$staged"
    die "couldn't replace $dest. The installed copy wasn't changed."
  fi
  if ! mv "$staged" "$dest"; then
    [[ -e "$old" ]] && mv "$old" "$dest"
    rm -rf "$staged"
    die "couldn't move the new Cuecast into $dest_dir. The installed copy wasn't changed."
  fi
  if [[ -e "$old" ]]; then
    rm -rf "$old" || warn "couldn't delete the previous copy at $old"
  fi
}

main() {
  check_mac
  resolve_source
  cd "$src/src-tauri"
  ensure_rust
  build_app
  choose_destination
  quit_running_cuecast
  install_app
  open "$dest" || true
  say "Done. Cuecast is in $dest_dir. Open it from Spotlight or the Applications folder."
}

main "$@"
