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

# Detect whether a host config dir has real host state beyond our own `skills/` directory
# (so a second install.sh run never mistakes our previously created `~/.claude/skills` for Claude).
has_non_skills_entries() {
  local dir=$1 entry base
  [ -d "$dir" ] || return 1
  for entry in "$dir"/* "$dir"/.[!.]*; do
    [ -e "$entry" ] || [ -L "$entry" ] || continue
    base="$(basename "$entry")"
    [ "$base" = "skills" ] && continue
    return 0
  done
  return 1
}

has_real_gemini_state() {
  local entry base
  if [ -f "$HOME/.gemini/config/hooks.json" ] || command -v agy >/dev/null 2>&1 || [ -x "$HOME/.local/bin/agy" ] || [ -x "$HOME/.local/libexec/agy" ]; then
    return 0
  fi
  [ -d "$HOME/.gemini" ] || return 1
  for entry in "$HOME/.gemini"/* "$HOME/.gemini"/.[!.]*; do
    [ -e "$entry" ] || [ -L "$entry" ] || continue
    base="$(basename "$entry")"
    if [ "$base" = "config" ]; then
      has_non_skills_entries "$HOME/.gemini/config" && return 0
      continue
    fi
    return 0
  done
  return 1
}

host_config_has_legacy_hooks() {
  local cfg=$1
  [ -f "$cfg" ] || return 1
  grep -qE 'claude-code-(background|stop)\.py|skills/delegate/|delegate-unmerged\.sh|delegate-waiter\.sh|delegate hook (stop|check)|"delegate"' "$cfg" 2>/dev/null
}

# Record which host config directories already existed before install.sh creates skill dirs.
HAD_CLAUDE=0
if [ -f "$HOME/.claude/settings.json" ] || [ -f "$HOME/.claude.json" ] || command -v claude >/dev/null 2>&1 || has_non_skills_entries "$HOME/.claude"; then
  HAD_CLAUDE=1
fi
HAD_GEMINI=0
if has_real_gemini_state; then
  HAD_GEMINI=1
fi
HAD_CODEX=0
if [ -d "$HOME/.codex" ] || command -v codex >/dev/null 2>&1; then
  HAD_CODEX=1
fi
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

resolve_source_rway_bin() {
  if [ -x "$REPO_ROOT/skill/bin/rway" ]; then
    printf '%s\n' "$REPO_ROOT/skill/bin/rway"
  elif [ -x "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release/rway" ]; then
    printf '%s\n' "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release/rway"
  elif [ -x "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug/rway" ]; then
    printf '%s\n' "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug/rway"
  else
    return 1
  fi
}

resolve_source_rway_tui_bin() {
  if [ -x "$REPO_ROOT/skill/bin/rway-tui" ]; then
    printf '%s\n' "$REPO_ROOT/skill/bin/rway-tui"
  elif [ -x "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release/rway-tui" ]; then
    printf '%s\n' "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release/rway-tui"
  elif [ -x "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug/rway-tui" ]; then
    printf '%s\n' "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug/rway-tui"
  else
    return 1
  fi
}

owned_local_bin_target() {
  local cur=$1 td d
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
  for d in "${MANAGED_DIRS[@]}"; do
    case "$cur" in
      "$d/rway/bin/rway"|"$d/rway/bin/rway-tui"|"$d/delegate/bin/delegate"|"$d/delegate/bin/delegate-tui")
        return 0 ;;
    esac
  done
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
    else
      echo "  [WARN] $dest already links to $cur (skipped; use --force to point it to $src)" >&2
    fi
  elif [ -e "$dest" ]; then
    echo "  [WARN] $dest already exists and is not a symlink managed by this repo (skipped; remove it manually or use another path to link $src)" >&2
  else
    ln -s -- "$src" "$dest"
    echo "  [Linked] $dest -> $src"
  fi
}

install_local_bin_compat_link() {
  local alias_name=$1 target_name=$2 dest="$HOME/.local/bin/$1" target_path="$HOME/.local/bin/$2"
  if [ "$COMPAT_DELEGATE" -eq 1 ]; then
    # Only create compat alias when the primary ~/.local/bin/<target_name> is a symlink managed by us
    # (never point delegate -> foreign rway if ~/.local/bin/rway was skipped as an unmanaged binary).
    if [ ! -L "$target_path" ] || ! owned_local_bin_target "$(readlink "$target_path")"; then
      return 0
    fi
    if [ -L "$dest" ]; then
      local cur
      cur="$(readlink "$dest")"
      if [ "$cur" = "$target_name" ]; then
        return 0
      fi
      if owned_local_bin_target "$cur" || [ "$FORCE" -eq 1 ]; then
        ln -sfn -- "$target_name" "$dest"
        echo "  [Linked] $dest -> $target_name"
      else
        echo "  [WARN] $dest already links to $cur (skipped; use --force to point it to $target_name)" >&2
      fi
    elif [ -e "$dest" ]; then
      echo "  [WARN] $dest already exists and is not a symlink managed by this repo (skipped)" >&2
    else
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

# Binary-independent fallback to strip rway/delegate hook entries from a host JSON config
# while preserving all unrelated user hooks and writing a .bak backup before modifying.
fallback_cleanup_one_host_hook() {
  local host=$1 cfg=$2
  [ -f "$cfg" ] || return 0
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$host" "$cfg" <<'PY'
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path

host = sys.argv[1]
cfg_path = Path(sys.argv[2])
try:
    raw = cfg_path.read_text(encoding="utf-8")
except OSError:
    sys.exit(0)
if not raw.strip():
    sys.exit(0)
try:
    doc = json.loads(raw)
except ValueError:
    print(f"  [WARN] {cfg_path} is not valid JSON; skipped fallback hook cleanup", file=sys.stderr)
    sys.exit(0)
if not isinstance(doc, dict):
    sys.exit(0)

STOP_MARKERS = (
    "delegate-unmerged.sh",
    "delegate-waiter.sh",
    "claude-code-stop.py",
    "delegate hook stop",
    "rway hook stop",
    "hook check",
    "skills/delegate/",
    "skills/rway/",
)
PRE_MARKERS = (
    "claude-code-background.py",
    "hook pre-tool",
    "skills/delegate/",
    "skills/rway/",
)

def matches(cmd, markers):
    return isinstance(cmd, str) and any(m in cmd for m in markers)

def strip_flat(entries, markers):
    out = []
    for entry in entries:
        if isinstance(entry, dict) and matches(entry.get("command"), markers):
            continue
        out.append(entry)
    return out

def strip_grouped(entries, markers):
    out = []
    for entry in entries:
        if not isinstance(entry, dict):
            out.append(entry)
            continue
        if matches(entry.get("command"), markers):
            continue
        sub = entry.get("hooks")
        if isinstance(sub, list):
            kept = [h for h in sub if not (isinstance(h, dict) and matches(h.get("command"), markers))]
            if kept:
                upd = dict(entry)
                upd["hooks"] = kept
                out.append(upd)
            elif not sub:
                out.append(entry)
        else:
            out.append(entry)
    return out

if host == "agy":
    for group in ("rway", "delegate"):
        sec = doc.get(group)
        if not isinstance(sec, dict):
            continue
        if isinstance(sec.get("Stop"), list):
            kept = strip_flat(sec["Stop"], STOP_MARKERS)
            if kept:
                sec["Stop"] = kept
            else:
                sec.pop("Stop", None)
        if isinstance(sec.get("PreToolUse"), list):
            kept = strip_grouped(sec["PreToolUse"], PRE_MARKERS)
            if kept:
                sec["PreToolUse"] = kept
            else:
                sec.pop("PreToolUse", None)
        if not sec:
            doc.pop(group, None)
else:
    sec = doc.get("hooks")
    if isinstance(sec, dict):
        if isinstance(sec.get("Stop"), list):
            kept = strip_grouped(sec["Stop"], STOP_MARKERS)
            if kept:
                sec["Stop"] = kept
            else:
                sec.pop("Stop", None)
        if isinstance(sec.get("PreToolUse"), list):
            kept = strip_grouped(sec["PreToolUse"], PRE_MARKERS)
            if kept:
                sec["PreToolUse"] = kept
            else:
                sec.pop("PreToolUse", None)
        if not sec:
            doc.pop("hooks", None)

new_raw = json.dumps(doc, indent=2, ensure_ascii=False) + "\n"
if new_raw != raw:
    bak = cfg_path.with_name(cfg_path.name + ".bak")
    shutil.copy2(cfg_path, bak)
    fd, tmp_name = tempfile.mkstemp(prefix=".rway-hook-clean-", dir=str(cfg_path.parent))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(new_raw)
        os.replace(tmp_name, cfg_path)
    except Exception:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise
    print(f"Removed rway {host} hooks from {cfg_path} (fallback cleanup).")
PY
  elif command -v jq >/dev/null 2>&1; then
    local tmp
    tmp="$(mktemp "${cfg}.rway-clean.XXXXXX")" || return 0
    local stop_re='delegate-unmerged\.sh|delegate-waiter\.sh|claude-code-stop\.py|delegate hook stop|rway hook stop|hook check|skills/delegate/|skills/rway/'
    local pre_re='claude-code-background\.py|hook pre-tool|skills/delegate/|skills/rway/'
    local ok=0
    if [ "$host" = "agy" ]; then
      jq --arg sr "$stop_re" --arg pr "$pre_re" '
        def clean_group:
          (if (.Stop? | type) == "array" then
             .Stop |= map(select(((.command? // "") | test($sr)) | not))
             | if (.Stop | length) == 0 then del(.Stop) else . end
           else . end)
          | (if (.PreToolUse? | type) == "array" then
               .PreToolUse |= map(
                 if ((.command? // "") | test($pr)) then empty
                 elif (.hooks? | type) == "array" then
                   (.hooks |= map(select(((.command? // "") | test($pr)) | not)))
                   | if (.hooks | length) == 0 then empty else . end
                 else . end
               )
               | if (.PreToolUse | length) == 0 then del(.PreToolUse) else . end
             else . end);
        (if (.rway? | type) == "object" then .rway |= clean_group | if (.rway | length) == 0 then del(.rway) else . end else . end)
        | (if (.delegate? | type) == "object" then .delegate |= clean_group | if (.delegate | length) == 0 then del(.delegate) else . end else . end)
      ' "$cfg" > "$tmp" 2>/dev/null && ok=1
    else
      jq --arg sr "$stop_re" --arg pr "$pre_re" '
        def clean_grouped($re):
          map(
            if ((.command? // "") | test($re)) then empty
            elif (.hooks? | type) == "array" then
              (.hooks |= map(select(((.command? // "") | test($re)) | not)))
              | if (.hooks | length) == 0 then empty else . end
            else . end
          );
        if (.hooks? | type) == "object" then
          .hooks |= (
            (if (.Stop? | type) == "array" then
               .Stop |= clean_grouped($sr)
               | if (.Stop | length) == 0 then del(.Stop) else . end
             else . end)
            | (if (.PreToolUse? | type) == "array" then
                 .PreToolUse |= clean_grouped($pr)
                 | if (.PreToolUse | length) == 0 then del(.PreToolUse) else . end
               else . end)
          )
          | if (.hooks | length) == 0 then del(.hooks) else . end
        else . end
      ' "$cfg" > "$tmp" 2>/dev/null && ok=1
    fi
    if [ "$ok" -eq 1 ]; then
      if ! cmp -s "$cfg" "$tmp"; then
        cp -p -- "$cfg" "${cfg}.bak"
        mv -f -- "$tmp" "$cfg"
        echo "Removed rway $host hooks from $cfg (jq fallback cleanup)."
      else
        rm -f -- "$tmp"
      fi
    else
      rm -f -- "$tmp"
      echo "  [WARN] $cfg could not be cleaned via jq fallback; skipped" >&2
    fi
  else
    echo "  [WARN] rway binary, python3, and jq are all unavailable; skipped hook cleanup for $cfg" >&2
  fi
}

uninstall_host_hooks() {
  local rway_bin
  rway_bin="$(find_rway_bin || true)"
  local pair host cfg
  for pair in \
    "claude:$HOME/.claude/settings.json" \
    "agy:$HOME/.gemini/config/hooks.json" \
    "codex:$HOME/.codex/hooks.json"; do
    host="${pair%%:*}"
    cfg="${pair#*:}"
    [ -f "$cfg" ] || continue
    if [ -n "$rway_bin" ] && "$rway_bin" install-hooks --host "$host" --uninstall; then
      continue
    fi
    fallback_cleanup_one_host_hook "$host" "$cfg"
  done
}

if [ "$ACTION" = uninstall ]; then
  # Uninstall host hooks FIRST while binaries are still present (with binary-free fallback
  # if binaries were already deleted), before removing skill dirs and ~/.local/bin links.
  if [ ${#SELECTED_SKILLS[@]} -eq 0 ] || [[ " ${SELECTED_SKILLS[*]} " == *" rway "* ]] || [[ " ${SELECTED_SKILLS[*]} " == *" delegate "* ]]; then
    uninstall_host_hooks
  fi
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
    if [ "$skill" = "rway" ]; then
      # In --copy mode, bundle built binaries into the copied skill dir even when they only
      # live under target/{release,debug}/, so deleting source build artifacts never breaks
      # `~/.local/bin/rway`, native hooks, or `--uninstall` on machines without python3/jq.
      local src_rway src_tui
      if [ ! -x "$staging/new/bin/rway" ]; then
        src_rway="$(resolve_source_rway_bin || true)"
        if [ -n "$src_rway" ]; then
          if ! mkdir -p "$staging/new/bin" || ! cp -L -- "$src_rway" "$staging/new/bin/rway" || ! chmod 755 "$staging/new/bin/rway"; then
            rm -rf -- "$staging"
            return 1
          fi
        fi
      fi
      if [ ! -x "$staging/new/bin/rway-tui" ]; then
        src_tui="$(resolve_source_rway_tui_bin || true)"
        if [ -n "$src_tui" ]; then
          if ! mkdir -p "$staging/new/bin" || ! cp -L -- "$src_tui" "$staging/new/bin/rway-tui" || ! chmod 755 "$staging/new/bin/rway-tui"; then
            rm -rf -- "$staging"
            return 1
          fi
        fi
      fi
      if [ -d "$staging/new/bin" ]; then
        sync_bin_compat_links "$staging/new/bin"
      fi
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
    if [ "$MODE" = copy ]; then
      # In --copy mode, point ~/.local/bin/{rway,rway-tui} to the self-contained copied skill
      # binaries so deleting the source repo or target/ artifacts leaves installed binaries intact.
      for cand_dir in "$HOME/.agents/skills" "$HOME/.claude/skills" "$HOME/.gemini/config/skills" "$HOME/.rpi/agent/skills"; do
        if [ -z "$rway_local_src" ] && [ -x "$cand_dir/rway/bin/rway" ]; then
          rway_local_src="$cand_dir/rway/bin/rway"
        fi
        if [ -z "$tui_local_src" ] && [ -x "$cand_dir/rway/bin/rway-tui" ]; then
          tui_local_src="$cand_dir/rway/bin/rway-tui"
        fi
      done
    fi
    if [ -z "$rway_local_src" ]; then
      rway_local_src="$(resolve_source_rway_bin || true)"
    fi
    if [ -z "$tui_local_src" ]; then
      tui_local_src="$(resolve_source_rway_tui_bin || true)"
    fi
    install_local_bin_link "rway" "$rway_local_src"
    install_local_bin_link "rway-tui" "$tui_local_src"
    install_local_bin_compat_link "delegate" "rway"
    install_local_bin_compat_link "delegate-tui" "rway-tui"

    # When a supported controller config dir already existed (or any host config file carries
    # legacy delegate/claude-code-*.py hooks), wire/migrate its Stop & PreToolUse hooks
    # atomically via `rway install-hooks` into native Fail-Open hooks.
    rway_bin="$(find_rway_bin || true)"
    if [ -n "$rway_bin" ]; then
      if [ "$HAD_CLAUDE" -eq 1 ] || host_config_has_legacy_hooks "$HOME/.claude/settings.json"; then
        "$rway_bin" install-hooks --host claude
      fi
      if [ "$HAD_GEMINI" -eq 1 ] || host_config_has_legacy_hooks "$HOME/.gemini/config/hooks.json"; then
        "$rway_bin" install-hooks --host agy
      fi
      if [ "$HAD_CODEX" -eq 1 ] || host_config_has_legacy_hooks "$HOME/.codex/hooks.json"; then
        "$rway_bin" install-hooks --host codex
      fi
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
