#!/usr/bin/env bash
# Put a skill's prebuilt binary at skill/bin/<name> (or skills/<skill>/bin/<name> in multi-skill repos).
#
# A skill that needs one declares `binary: <name>` in its SKILL.md metadata. The release for its version
# (tag <name>-v<version>) carries one static musl build per architecture; the checksums committed in
# bin.sha256 decide what is accepted, so trust stays rooted in this repository.
# Without a download, a checkout that has cargo and crates/<name> builds it instead (--build forces that).
set -euo pipefail

# Test fixtures may override the checkout; normal installs use this script's repository.
REPO_ROOT="${RWAY_REPO_ROOT:-${AIA_SKILLS_REPO_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}}"
# GitHub releases are the default source; an optional private mirror can be set via RWAY_MIRROR_RELEASES.
PRIMARY_RELEASES="${RWAY_RELEASES:-${AIA_SKILLS_RELEASES:-https://github.com/zji996/rway/releases/download}}"
MIRROR_RELEASES="${RWAY_MIRROR_RELEASES:-${AIA_SKILLS_MIRROR_RELEASES:-}}"

usage() {
  echo "usage: fetch-binary.sh [--build] [<skill>...]   download (or build) the binaries these skills declare" >&2
  exit 2
}

BUILD=0
SKILLS=()
for arg in "$@"; do
  case "$arg" in
    --build) BUILD=1 ;;
    -h|--help) usage ;;
    -*) usage ;;
    *) SKILLS+=("$arg") ;;
  esac
done

frontmatter_value() {
  sed -n '/^---$/,/^---$/p' "$1" | sed -n "s/^[[:space:]]*$2:[[:space:]]*//p" | head -1 | tr -d '"'
}

if (( ! ${#SKILLS[@]} )); then
  if [ -f "$REPO_ROOT/skill/SKILL.md" ]; then
    SKILLS+=("$(frontmatter_value "$REPO_ROOT/skill/SKILL.md" name)")
  else
    usage
  fi
fi

resolve_skill_dir() {
  local skill=$1
  if [ -f "$REPO_ROOT/skill/SKILL.md" ]; then
    local single_name
    single_name="$(frontmatter_value "$REPO_ROOT/skill/SKILL.md" name)"
    if [ "$skill" = "$single_name" ] || [ "$skill" = "rway" ] || [ "$skill" = "delegate" ]; then
      printf '%s\n' "$REPO_ROOT/skill"
      return 0
    fi
  fi
  if [ -f "$REPO_ROOT/skills/$skill/SKILL.md" ]; then
    printf '%s\n' "$REPO_ROOT/skills/$skill"
    return 0
  fi
  return 1
}

target_triple() {
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) echo x86_64-unknown-linux-musl ;;
    Linux-aarch64|Linux-arm64) echo aarch64-unknown-linux-musl ;;
    *) echo "unsupported platform: $(uname -s) $(uname -m) (Linux x86_64 or aarch64 only)" >&2; return 1 ;;
  esac
}

sha256_of() { sha256sum "$1" | cut -d' ' -f1; }

download() {
  local url=$1 out=$2
  if command -v curl >/dev/null; then
    curl -fsSL --retry 2 --connect-timeout 10 -o "$out" "$url"
  else
    wget -q -O "$out" "$url"
  fi
}

build_from_source() {
  local name=$1 dest=$2 crate="$REPO_ROOT/crates/$1" built_bin
  [ -f "$crate/Cargo.toml" ] && command -v cargo >/dev/null || return 1
  if [ -f "$REPO_ROOT/Cargo.toml" ] && grep -q '^\[workspace\]' "$REPO_ROOT/Cargo.toml"; then
    echo "  [Build] $name from workspace ($crate)" >&2
    (cd "$REPO_ROOT" && cargo build --release --locked -q -p "$name") || return 1
    built_bin="${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release/$name"
  else
    echo "  [Build] $name from $crate" >&2
    (cd "$crate" && cargo build --release --locked -q) || return 1
    built_bin="${CARGO_TARGET_DIR:-$crate/target}/release/$name"
  fi
  install -m 755 "$built_bin" "$dest"
}

fetch_one_binary() {
  local skill=$1 dir=$2 primary=$3 name=$4 version=$5 target=$6
  local asset expected tmp bin marker url rel_dir
  rel_dir="${dir#"$REPO_ROOT"/}"
  bin="$dir/bin/$name"
  marker="$dir/bin/.$name.installed"
  mkdir -p "$dir/bin"
  asset="$name-$target"
  expected="$(awk -v a="$asset" '$2 == a { print $1 }' "$dir/bin.sha256" 2>/dev/null)"
  if (( BUILD )); then
    install_source "$name" "$bin" "$marker" "$expected" "$version" || {
      echo "Cannot build or verify $name from $REPO_ROOT/crates/$name" >&2
      return 1
    }
    return 0
  fi
  if [ -n "$expected" ] && [ -x "$bin" ] && [ -f "$marker" ] &&
      { [ "$(cat "$marker")" = "$version $expected" ] ||
        [ "$(cat "$marker")" = "source-verified $version $expected" ]; } \
      && [ "$(sha256_of "$bin")" = "$expected" ]; then
    echo "  [Up to date] $bin ($name $version, $target)"
    return 0
  fi
  if [ -z "$expected" ] && [ "${RWAY_REQUIRE_VERIFIED:-${AIA_SKILLS_REQUIRE_VERIFIED:-}}" != 1 ] \
      && [ -x "$bin" ] && [ -f "$marker" ] \
      && [ "$(cat "$marker")" = "source-unverified $(sha256_of "$bin")" ]; then
    echo "  [Up to date] $bin ($name $version, local/synced)"
    return 0
  fi
  if [ -n "$expected" ]; then
    tmp="$(mktemp "$dir/bin/.$name.XXXXXX")"
    local urls=("$PRIMARY_RELEASES/$primary-v$version/$asset")
    [ -n "$MIRROR_RELEASES" ] && urls+=("$MIRROR_RELEASES/$primary-v$version/$asset")
    for url in "${urls[@]}"; do
      if download "$url" "$tmp" 2>/dev/null; then
        if [ "$(sha256_of "$tmp")" = "$expected" ]; then
          chmod 755 "$tmp"
          mv -f "$tmp" "$bin"
          echo "$version $expected" > "$marker"
          echo "  [Downloaded] $bin ($name $version, $target)"
          return 0
        fi
        echo "  [Rejected] $url: checksum does not match $rel_dir/bin.sha256" >&2
      fi
    done
    rm -f "$tmp"
  else
    echo "  [No release] $rel_dir/bin.sha256 lists no $asset" >&2
  fi
  if install_source "$name" "$bin" "$marker" "$expected" "$version"; then
    return 0
  fi
  echo "Cannot install $name $version for $target: download failed and local build is unavailable or unverified." >&2
  echo "  Retry later, or install Rust (https://rustup.rs) and run: $0 --build $skill" >&2
  return 1
}

fetch_skill() {
  local skill=$1 dir=$2 primary extra extras version target name rc=0
  primary="$(frontmatter_value "$dir/SKILL.md" binary)"
  [ -n "$primary" ] || return 0
  version="$(frontmatter_value "$dir/SKILL.md" version)"
  target="$(target_triple)"
  extras="$(frontmatter_value "$dir/SKILL.md" extra-binaries | tr ',[]' '   ')"
  local binaries=("$primary")
  for extra in $extras; do
    binaries+=("$extra")
  done
  for name in "${binaries[@]}"; do
    fetch_one_binary "$skill" "$dir" "$primary" "$name" "$version" "$target" || rc=1
  done
  if [ "$rc" -eq 0 ] && [ "$primary" = "rway" ] && [ -z "$extras" ] && [ -x "$dir/bin/rway" ]; then
    ln -sfn rway "$dir/bin/rway-tui"
    rm -f -- "$dir/bin/.rway-tui.installed"
  fi
  return "$rc"
}

install_source() {
  local name=$1 bin=$2 marker=$3 expected=$4 version=$5 tmp actual
  tmp="$(mktemp "$(dirname "$bin")/.$name.build.XXXXXX")" || return 1
  if ! build_from_source "$name" "$tmp"; then
    rm -f -- "$tmp"
    return 1
  fi
  actual="$(sha256_of "$tmp")"
  if [ -z "$expected" ] || [ "$actual" != "$expected" ]; then
    echo "  [Warning] 本机构建，未经发布校验: $name ($actual)" >&2
    if [ "${RWAY_REQUIRE_VERIFIED:-${AIA_SKILLS_REQUIRE_VERIFIED:-}}" = 1 ]; then
      rm -f -- "$tmp"
      return 1
    fi
    mv -f -- "$tmp" "$bin"
    printf 'source-unverified %s\n' "$actual" > "$marker"
  else
    mv -f -- "$tmp" "$bin"
    printf 'source-verified %s %s\n' "$version" "$expected" > "$marker"
  fi
  echo "  [Built] $bin (local source, checksum ${actual})"
}

status=0
for skill in "${SKILLS[@]}"; do
  dir="$(resolve_skill_dir "$skill" || true)"
  [ -n "$dir" ] && [ -f "$dir/SKILL.md" ] || { echo "Invalid or missing skill: $skill" >&2; exit 2; }
  fetch_skill "$skill" "$dir" || status=1
done
exit $status
