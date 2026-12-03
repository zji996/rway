#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SINGLE_SKILL=0
SINGLE_SKILL_NAME=""
if [ -f "$REPO_ROOT/skill/SKILL.md" ]; then
  SINGLE_SKILL=1
  SKILLS_SRC="$REPO_ROOT/skill"
else
  SKILLS_SRC="$REPO_ROOT/skills"
fi
MARKER=".rway-install"
LEGACY_MARKER=".aia-skills-install"

# Record which host config directories already existed before install.sh creates skill dirs.
HAD_CLAUDE=0
[ -d "$HOME/.claude" ] && HAD_CLAUDE=1
HAD_GEMINI=0
if [ -d "$HOME/.gemini" ] || command -v agy >/dev/null 2>&1 || [ -x "$HOME/.local/bin/agy" ] || [ -x "$HOME/.local/libexec/agy" ]; then
  HAD_GEMINI=1
fi
HAD_CODEX=0
[ -d "$HOME/.codex" ] && HAD_CODEX=1
HAD_RPI=0
[ -d "$HOME/.rpi" ] && HAD_RPI=1

# Shared directories and the agents that scan each of them.
# Only install into ~/.rpi/agent/skills when ~/.rpi already exists (do not pollute clean HOME).
PRIMARY_DIRS=(
  "$HOME/.agents/skills"
  "$HOME/.claude/skills"
  "$HOME/.gemini/config/skills"
)
if [ "$HAD_RPI" -eq 1 ]; then
  PRIMARY_DIRS+=("$HOME/.rpi/agent/skills")
fi
declare -A READERS=(
  ["$HOME/.agents/skills"]="pi codex cursor kilo"
  ["$HOME/.claude/skills"]="claude"
  ["$HOME/.gemini/config/skills"]="agy"
  ["$HOME/.rpi/agent/skills"]="pi"
)
# Agent-specific directories, used only when a skill must skip a shared directory.
declare -A OWN_DIR=(
  [codex]="$HOME/.codex/skills"
  [cursor]="$HOME/.cursor/skills"
  [kilo]="$HOME/.kilo/skills"
)
MANAGED_DIRS=(
  "$HOME/.agents/skills"
  "$HOME/.claude/skills"
  "$HOME/.gemini/config/skills"
  "$HOME/.rpi/agent/skills"
  "$HOME/.codex/skills"
  "$HOME/.cursor/skills"
  "$HOME/.kilo/skills"
)

find_rway_bin() {
  local cand
  for cand in \
    "${RWAY_BIN:-}" \
    "${DELEGATE_BIN:-}" \
    "$REPO_ROOT/skill/bin/rway" \
    "$REPO_ROOT/skill/bin/delegate" \
    "$REPO_ROOT/skills/delegate/bin/delegate" \
    "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release/rway" \
    "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug/rway" \
    "$HOME/.local/bin/rway" \
    "$HOME/.agents/skills/rway/bin/rway" \
    "$HOME/.claude/skills/rway/bin/rway" \
    "$HOME/.gemini/config/skills/rway/bin/rway" \
    "$(command -v rway 2>/dev/null || true)" \
    "$(command -v delegate 2>/dev/null || true)"; do
    if [ -n "$cand" ] && [ -x "$cand" ]; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  return 1
}

find_rway_tui_bin() {
  local cand
  for cand in \
    "${RWAY_TUI_BIN:-}" \
    "${DELEGATE_TUI_BIN:-}" \
    "$REPO_ROOT/skill/bin/rway-tui" \
    "$REPO_ROOT/skill/bin/delegate-tui" \
    "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release/rway-tui" \
    "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug/rway-tui" \
    "$HOME/.local/bin/rway-tui" \
    "$HOME/.agents/skills/rway/bin/rway-tui" \
    "$HOME/.claude/skills/rway/bin/rway-tui" \
    "$HOME/.gemini/config/skills/rway/bin/rway-tui" \
    "$(command -v rway-tui 2>/dev/null || true)"; do
    if [ -n "$cand" ] && [ -x "$cand" ]; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  return 1
}

usage() {
  cat >&2 <<'EOF'
usage: install.sh [--copy] [--force] [--compat-delegate | --no-compat-delegate] [<skill>...]
       install.sh --uninstall [<skill>...]         remove entries installed from this repository
       install.sh --status                         list installed entries and outdated copies

  --copy                copy skill directories instead of linking them (for machines without this checkout)
  --force               replace same-named symlinks that point to another source
  --compat-delegate     keep backward-compatible delegate / delegate-tui symlinks (default: on)
  --no-compat-delegate  do not create delegate / delegate-tui compatibility symlinks
EOF
  exit 2
}

ACTION=install
MODE=link
FORCE=0
COMPAT_DELEGATE=1
SELECTED_SKILLS=()
for arg in "$@"; do
  case "$arg" in
    --force) FORCE=1 ;;
    --copy) MODE=copy ;;
    --compat-delegate) COMPAT_DELEGATE=1 ;;
    --no-compat-delegate) COMPAT_DELEGATE=0 ;;
    --uninstall) ACTION=uninstall ;;
    --status) ACTION=status ;;
    -h|--help) usage ;;
    -*) echo "Unknown option: $arg" >&2; usage ;;
    *) SELECTED_SKILLS+=("$arg") ;;
  esac
done

frontmatter_value() {
  awk -v key="$2" '/^---[[:space:]]*$/ { if (++fence == 2) exit; next }
       fence == 1 && $0 ~ "^[[:space:]]*" key ":" {
         sub(/^[^:]*:[[:space:]]*/, ""); gsub(/[][,"]/, " "); gsub(/\047/, " "); print; exit }' "$1"
}

if [ "$SINGLE_SKILL" -eq 1 ]; then
  SINGLE_SKILL_NAME="$(frontmatter_value "$REPO_ROOT/skill/SKILL.md" name | xargs)"
  [ -n "$SINGLE_SKILL_NAME" ] || SINGLE_SKILL_NAME="rway"
fi

skill_src_dir() {
  local skill=$1
  if [ "$SINGLE_SKILL" -eq 1 ] && [ "$skill" = "$SINGLE_SKILL_NAME" ]; then
    printf '%s\n' "$REPO_ROOT/skill"
  else
    printf '%s\n' "$SKILLS_SRC/$skill"
  fi
}

source_commit() {
  local commit rel_path
  commit="$(git -C "$REPO_ROOT" rev-parse --short HEAD 2>/dev/null)" || { echo unknown; return; }
  if [ "$SINGLE_SKILL" -eq 1 ] && [ "$1" = "$SINGLE_SKILL_NAME" ]; then
    rel_path="skill"
  else
    rel_path="skills/$1"
  fi
  if [ -n "$(git -C "$REPO_ROOT" status --porcelain -- "$rel_path" 2>/dev/null)" ]; then
    commit="$commit-dirty"
  fi
  echo "$commit"
}

marker_file() {
  if [ -f "$1/$MARKER" ]; then
    printf '%s\n' "$1/$MARKER"
  elif [ -f "$1/$LEGACY_MARKER" ]; then
    printf '%s\n' "$1/$LEGACY_MARKER"
  else
    return 1
  fi
}

# An entry is ours if it links into this repository or is a copy carrying our marker.
owned() {
  local entry=$1 target mf
  if [ -L "$entry" ]; then
    target="$(readlink "$entry")"
    if [ "$SINGLE_SKILL" -eq 1 ]; then
      [[ "$target" == "$REPO_ROOT/skill" || "$target" == "$REPO_ROOT/skills/"* ]]
    else
      [[ "$target" == "$SKILLS_SRC/"* ]]
    fi
  else
    mf="$(marker_file "$entry" 2>/dev/null)" || return 1
    grep -qxF "source=$SKILLS_SRC" "$mf" || grep -qxF "source=$REPO_ROOT/skills" "$mf"
  fi
}

remove_entry() {
  if [ -L "$1" ]; then rm -f -- "$1"; else rm -rf -- "$1"; fi
}

marker_field() {
  local mf
  mf="$(marker_file "$1")" || return 1
  sed -n "s/^$2=//p" "$mf" | head -n 1
}

owned_entries() {
  local dir entry
  for dir in "${MANAGED_DIRS[@]}"; do
    [ -d "$dir" ] || continue
    for entry in "$dir"/* "$dir"/.[!.]*; do
      { [ -L "$entry" ] || [ -d "$entry" ]; } && owned "$entry" && printf '%s\n' "$entry"
    done
  done
  return 0
}

sync_bin_compat_links() {
  local bin_dir=$1
  [ -d "$bin_dir" ] || return 0
  if [ "$COMPAT_DELEGATE" -eq 1 ]; then
    if [ -x "$bin_dir/rway" ] || [ -L "$bin_dir/rway" ]; then
      ln -sfn rway "$bin_dir/delegate"
    fi
    if [ -x "$bin_dir/rway-tui" ] || [ -L "$bin_dir/rway-tui" ]; then
      ln -sfn rway-tui "$bin_dir/delegate-tui"
    fi
  else
    if [ -L "$bin_dir/delegate" ] && [ "$(readlink "$bin_dir/delegate")" = "rway" ]; then
      rm -f -- "$bin_dir/delegate"
    fi
    if [ -L "$bin_dir/delegate-tui" ] && [ "$(readlink "$bin_dir/delegate-tui")" = "rway-tui" ]; then
      rm -f -- "$bin_dir/delegate-tui"
    fi
  fi
}

owned_local_bin_target() {
  local cur=$1 td
  if [[ "$cur" == "$REPO_ROOT/"* ]]; then
    return 0
  fi
  if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    td="${CARGO_TARGET_DIR%/}"
    case "$cur" in
      "$td/debug/rway"|"$td/release/rway"|"$td/debug/rway-tui"|"$td/release/rway-tui")
        return 0 ;;
    esac
  fi
  return 1
}

install_local_bin_link() {
  local name=$1 src=$2 dest="$HOME/.local/bin/$1"
  [ -n "$src" ] && [ -x "$src" ] || return 0
  mkdir -p "$HOME/.local/bin"
  if [ -L "$dest" ]; then
    local cur
    cur="$(readlink "$dest")"
    if [ "$cur" = "$src" ]; then
      return 0
    fi
    if owned_local_bin_target "$cur" || [ "$FORCE" -eq 1 ]; then
      ln -sfn -- "$src" "$dest"
      echo "  [Linked] $dest -> $src"
    fi
  elif [ ! -e "$dest" ]; then
    ln -s -- "$src" "$dest"
    echo "  [Linked] $dest -> $src"
  fi
}

install_local_bin_compat_link() {
  local alias_name=$1 target_name=$2 dest="$HOME/.local/bin/$1"
  if [ "$COMPAT_DELEGATE" -eq 1 ]; then
    [ -e "$HOME/.local/bin/$target_name" ] || [ -L "$HOME/.local/bin/$target_name" ] || return 0
    if [ -L "$dest" ]; then
      local cur
      cur="$(readlink "$dest")"
      if [ "$cur" = "$target_name" ]; then
        return 0
      fi
      if owned_local_bin_target "$cur" || [ "$FORCE" -eq 1 ]; then
        ln -sfn -- "$target_name" "$dest"
        echo "  [Linked] $dest -> $target_name"
      fi
    elif [ ! -e "$dest" ]; then
      ln -s -- "$target_name" "$dest"
      echo "  [Linked] $dest -> $target_name"
    fi
  else
    if [ -L "$dest" ] && [ "$(readlink "$dest")" = "$target_name" ]; then
      rm -f -- "$dest"
      echo "  [Removed] $dest (compat symlink disabled)"
    fi
  fi
}

uninstall_local_bin_links() {
  local dest cur
  for dest in "$HOME/.local/bin/delegate" "$HOME/.local/bin/delegate-tui"; do
    if [ -L "$dest" ]; then
      cur="$(readlink "$dest")"
      if [ "$cur" = "rway" ] || [ "$cur" = "rway-tui" ] || owned_local_bin_target "$cur"; then
        rm -f -- "$dest"
        echo "  [Removed] $dest"
      fi
    fi
  done
  for dest in "$HOME/.local/bin/rway" "$HOME/.local/bin/rway-tui"; do
    if [ -L "$dest" ]; then
      cur="$(readlink "$dest")"
      if owned_local_bin_target "$cur"; then
        rm -f -- "$dest"
        echo "  [Removed] $dest"
      fi
    fi
  done
}

# Normalize `delegate` alias to `rway` in single-skill rway repos.
if [ "$SINGLE_SKILL" -eq 1 ] && [ ${#SELECTED_SKILLS[@]} -gt 0 ]; then
  normalized=()
  for skill in "${SELECTED_SKILLS[@]}"; do
    if [ "$skill" = "delegate" ] && [ "$SINGLE_SKILL_NAME" = "rway" ]; then
      normalized+=("rway")
    else
      normalized+=("$skill")
    fi
  done
  SELECTED_SKILLS=("${normalized[@]}")
fi

if [ "$ACTION" = status ]; then
  found=0
  while IFS= read -r entry; do
    found=1
    name="$(basename "$entry")"
    src="$(skill_src_dir "$name")"
    if [ -L "$entry" ]; then
      state="link"
      [ -e "$entry" ] || state="link (broken)"
    elif [ ! -f "$src/SKILL.md" ]; then
      state="copy (source removed)"
    else
      installed="$(marker_field "$entry" version) @ $(marker_field "$entry" commit)"
      current="$(frontmatter_value "$src/SKILL.md" version | xargs) @ $(source_commit "$name")"
      state="copy $installed"
      [ "$installed" = "$current" ] || state="$state (outdated; source is $current)"
    fi
    echo "$entry: $state"
  done < <(owned_entries)
  [ "$found" -eq 1 ] || echo "No entries installed from $SKILLS_SRC"
  exit 0
fi

if [ "$ACTION" = uninstall ]; then
  removed=0
  while IFS= read -r entry; do
    name="$(basename "$entry")"
    if [ ${#SELECTED_SKILLS[@]} -gt 0 ] && [[ " ${SELECTED_SKILLS[*]} " != *" $name "* ]]; then
      continue
    fi
    remove_entry "$entry"
    removed=$((removed + 1))
    echo "  [Removed] $entry"
  done < <(owned_entries)
  if [ ${#SELECTED_SKILLS[@]} -eq 0 ] || [[ " ${SELECTED_SKILLS[*]} " == *" rway "* ]] || [[ " ${SELECTED_SKILLS[*]} " == *" delegate "* ]]; then
    uninstall_local_bin_links
    rway_bin="$(find_rway_bin || true)"
    if [ -n "$rway_bin" ]; then
      [ -f "$HOME/.claude/settings.json" ] && "$rway_bin" install-hooks --host claude --uninstall
      [ -f "$HOME/.gemini/config/hooks.json" ] && "$rway_bin" install-hooks --host agy --uninstall
      [ -f "$HOME/.codex/hooks.json" ] && "$rway_bin" install-hooks --host codex --uninstall
    fi
  fi
  echo "Done! Removed $removed entries."
  exit 0
fi

if [ ${#SELECTED_SKILLS[@]} -eq 0 ]; then
  if [ "$SINGLE_SKILL" -eq 1 ]; then
    SELECTED_SKILLS+=("$SINGLE_SKILL_NAME")
  else
    for skill_path in "$SKILLS_SRC"/*; do
      [ -f "$skill_path/SKILL.md" ] && SELECTED_SKILLS+=("$(basename "$skill_path")")
    done
  fi
fi
if [ ${#SELECTED_SKILLS[@]} -eq 0 ]; then
  echo "No skills found in $SKILLS_SRC" >&2
  exit 1
fi
for skill in "${SELECTED_SKILLS[@]}"; do
  src="$(skill_src_dir "$skill")"
  if [[ ! "$skill" =~ ^[a-z0-9]+(-[a-z0-9]+)*$ ]] || [ ! -f "$src/SKILL.md" ]; then
    echo "Invalid or missing skill: $skill" >&2
    exit 2
  fi
done

# Fills PLAN_INSTALL with the directories that should contain the skill.
plan_skill() {
  local skill=$1 src dir agent excluded blocked
  src="$(skill_src_dir "$skill")"
  PLAN_INSTALL=()
  excluded=" $(frontmatter_value "$src/SKILL.md" exclude-agents) "
  for dir in "${PRIMARY_DIRS[@]}"; do
    blocked=0
    for agent in ${READERS[$dir]}; do
      [[ "$excluded" == *" $agent "* ]] && blocked=1
    done
    if (( ! blocked )); then
      PLAN_INSTALL+=("$dir")
      continue
    fi
    for agent in ${READERS[$dir]}; do
      if [[ "$excluded" != *" $agent "* && -n "${OWN_DIR[$agent]:-}" ]]; then
        PLAN_INSTALL+=("${OWN_DIR[$agent]}")
      fi
    done
  done
}

# Validate every destination before touching anything.
for skill in "${SELECTED_SKILLS[@]}"; do
  plan_skill "$skill"
  for dir in "${PLAN_INSTALL[@]}"; do
    dest="$dir/$skill"
    if owned "$dest"; then
      continue
    elif [ -L "$dest" ]; then
      if [ "$FORCE" -ne 1 ]; then
        echo "Existing link belongs to another source: $dest (use --force to replace it)" >&2
        exit 1
      fi
    elif [ -e "$dest" ]; then
      echo "Existing entry was not installed from this repository: $dest" >&2
      exit 1
    fi
  done
done

replace_entry() {
  local skill=$1 src=$2 dest=$3 mode=$4 staging
  staging="$(mktemp -d "$(dirname "$dest")/.$skill.stage.XXXXXX")" || return 1
  if [ "$mode" = copy ]; then
    if ! cp -R -- "$src" "$staging/new" ||
       ! find "$staging/new" -name __pycache__ -type d -prune -exec rm -rf {} + ||
       ! printf 'source=%s\nversion=%s\ncommit=%s\n' "$SKILLS_SRC" \
         "$(frontmatter_value "$src/SKILL.md" version | xargs)" "$(source_commit "$skill")" > "$staging/new/$MARKER"; then
      rm -rf -- "$staging"
      return 1
    fi
    if [ "$skill" = "rway" ] && [ -d "$staging/new/bin" ]; then
      sync_bin_compat_links "$staging/new/bin"
    fi
  elif ! ln -s -- "$src" "$staging/new"; then
    rm -rf -- "$staging"
    return 1
  fi
  if [ -L "$dest" ] || [ -e "$dest" ]; then
    if ! mv -- "$dest" "$staging/old"; then
      rm -rf -- "$staging"
      return 1
    fi
  fi
  # Test-only fault injection checks the rollback after the old entry is moved.
  if { [ "${AIA_SKILLS_TEST_FAIL_REPLACE:-}" != after_backup ] && mv -- "$staging/new" "$dest"; }; then
    rm -rf -- "$staging"
    return 0
  fi
  if [ -L "$staging/old" ] || [ -e "$staging/old" ]; then
    mv -- "$staging/old" "$dest" || { echo "Restore failed: $staging/old -> $dest" >&2; return 1; }
  fi
  rm -rf -- "$staging"
  return 1
}

echo "=== Installing rway ($MODE) ==="
# A skill that declares `binary:` gets its prebuilt binary first, so a copy carries it too.
# RWAY_SKIP_BINARIES=1 / AIA_SKILLS_SKIP_BINARIES=1 leaves binaries alone (offline checks, installer tests).
for skill in "${SELECTED_SKILLS[@]}"; do
  src="$(skill_src_dir "$skill")"
  if [ -z "${RWAY_SKIP_BINARIES:-${AIA_SKILLS_SKIP_BINARIES:-}}" ] && [ -n "$(frontmatter_value "$src/SKILL.md" binary)" ]; then
    "$REPO_ROOT/scripts/fetch-binary.sh" "$skill" || { echo "Skipping $skill: its binary is missing" >&2; exit 1; }
  fi
  if [ "$MODE" = link ] && [ "$skill" = "rway" ] && [ -d "$src/bin" ]; then
    sync_bin_compat_links "$src/bin"
  fi
done
for skill in "${SELECTED_SKILLS[@]}"; do
  plan_skill "$skill"
  src="$(skill_src_dir "$skill")"
  for dir in "${MANAGED_DIRS[@]}"; do
    dest="$dir/$skill"
    if [[ " ${PLAN_INSTALL[*]} " != *" $dir "* ]]; then
      if { [ -L "$dest" ] || [ -d "$dest" ]; } && owned "$dest"; then
        remove_entry "$dest"
        echo "  [Removed] $dest (not needed for this skill)"
      fi
      continue
    fi
    mkdir -p "$dir"
    if [ "$MODE" = link ]; then
      if [ -L "$dest" ] && [ "$(readlink "$dest")" = "$src" ]; then
        echo "  [Already linked] $dest"
        continue
      fi
      replace_entry "$skill" "$src" "$dest" link
      echo "  [Linked] $dest"
    else
      replace_entry "$skill" "$src" "$dest" copy
      echo "  [Copied] $dest"
    fi
  done
done

while IFS= read -r entry; do
  name="$(basename "$entry")"
  src="$(skill_src_dir "$name")"
  if [ -L "$entry" ]; then
    [ -f "$entry/SKILL.md" ] && continue  # a renamed skill may leave a directory of caches behind
  elif [ -f "$src/SKILL.md" ]; then
    continue
  fi
  remove_entry "$entry"
  echo "  [Pruned] $entry (source skill no longer exists)"
done < <(owned_entries)

# Install ~/.local/bin links and backward-compatible delegate symlinks for rway.
for skill in "${SELECTED_SKILLS[@]}"; do
  if [ "$skill" = "rway" ] || [ "$skill" = "delegate" ]; then
    rway_local_src=""
    tui_local_src=""
    if [ -x "$REPO_ROOT/skill/bin/rway" ]; then
      rway_local_src="$REPO_ROOT/skill/bin/rway"
    elif [ -x "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release/rway" ]; then
      rway_local_src="${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release/rway"
    elif [ -x "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug/rway" ]; then
      rway_local_src="${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug/rway"
    fi
    if [ -x "$REPO_ROOT/skill/bin/rway-tui" ]; then
      tui_local_src="$REPO_ROOT/skill/bin/rway-tui"
    elif [ -x "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release/rway-tui" ]; then
      tui_local_src="${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release/rway-tui"
    elif [ -x "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug/rway-tui" ]; then
      tui_local_src="${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug/rway-tui"
    fi
    install_local_bin_link "rway" "$rway_local_src"
    install_local_bin_link "rway-tui" "$tui_local_src"
    install_local_bin_compat_link "delegate" "rway"
    install_local_bin_compat_link "delegate-tui" "rway-tui"

    # When a supported controller config dir already existed, wire its Stop/PreToolUse hooks
    # via the single `rway install-hooks` entrypoint (which also cleans legacy "delegate" hooks).
    rway_bin="$(find_rway_bin || true)"
    if [ -n "$rway_bin" ]; then
      [ "$HAD_CLAUDE" -eq 1 ] && "$rway_bin" install-hooks --host claude
      [ "$HAD_GEMINI" -eq 1 ] && "$rway_bin" install-hooks --host agy
      [ "$HAD_CODEX" -eq 1 ] && "$rway_bin" install-hooks --host codex
      if [ -z "${RWAY_SKIP_INIT:-}" ] && [ -x "$rway_bin" ]; then
        "$rway_bin" init --auto || true
      fi
    fi
    break
  fi
done

# Warm up state index and archive usage cache asynchronously on install/upgrade.
if [ -z "${RWAY_SKIP_BINARIES:-${AIA_SKILLS_SKIP_BINARIES:-}}" ]; then
  for skill in "${SELECTED_SKILLS[@]}"; do
    if [ "$skill" = "rway" ] || [ "$skill" = "delegate" ]; then
      delegate_state="${XDG_STATE_HOME:-$HOME/.local/state}/delegate"
      rway_bin="$(find_rway_bin || true)"
      if [ -d "$delegate_state" ] && [ -n "$rway_bin" ] && [ -x "$rway_bin" ]; then
        "$rway_bin" _gc-worker </dev/null >/dev/null 2>&1 &
      fi
      break
    fi
  done
fi

echo "Done! Installed ${#SELECTED_SKILLS[@]} skills."
