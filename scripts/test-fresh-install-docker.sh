#!/usr/bin/env bash
# End-to-end fresh-machine blind test in clean Debian containers (zero python3, zero jq,
# zero host HOME state). Verifies all 7 onboarding, hook, migration, copy-uninstall,
# and idempotency scenarios from W537.
#
# Usage:
#   scripts/test-fresh-install-docker.sh [--bin-dir DIR] [--image IMAGE] [--no-build]
#
# Not part of offline scripts/verify.sh (requires Docker daemon); run anytime to re-verify
# the real fresh-install experience end to end.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="rway-fresh-install-test:bookworm-slim"
CUSTOM_IMAGE=0
BIN_DIR=""
NO_BUILD=0

usage() {
  cat >&2 <<'EOF'
usage: test-fresh-install-docker.sh [--bin-dir DIR] [--image IMAGE] [--no-build]

  --bin-dir DIR   Use prebuilt static Linux rway & rway-tui binaries from DIR
  --image IMAGE   Use an existing clean Docker image (must contain bash+git, no python3)
  --no-build      Reuse target/x86_64-unknown-linux-musl/release without running cargo build
EOF
  exit 2
}

while (( $# > 0 )); do
  case "$1" in
    --bin-dir) BIN_DIR="${2:-}"; shift 2 ;;
    --image) IMAGE="${2:-}"; CUSTOM_IMAGE=1; shift 2 ;;
    --no-build) NO_BUILD=1; shift ;;
    -h|--help) usage ;;
    *) echo "Unknown option: $1" >&2; usage ;;
  esac
done

command -v docker >/dev/null 2>&1 || { echo "[FAIL] docker is required" >&2; exit 1; }

ARCH="$(uname -m)"
case "$ARCH" in
  x86_64) MUSL_TARGET="x86_64-unknown-linux-musl" ;;
  aarch64|arm64) MUSL_TARGET="aarch64-unknown-linux-musl" ;;
  *) echo "[FAIL] unsupported host arch: $ARCH" >&2; exit 1 ;;
esac

if [ -z "$BIN_DIR" ]; then
  BIN_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}/$MUSL_TARGET/release"
  if [ "$NO_BUILD" -eq 0 ] || [ ! -x "$BIN_DIR/rway" ] || [ ! -x "$BIN_DIR/rway-tui" ]; then
    echo "=== Building static musl release binaries ($MUSL_TARGET) ==="
    LINKER_VAR="CARGO_TARGET_$(echo "$MUSL_TARGET" | tr 'a-z-' 'A-Z_')_LINKER"
    (cd "$REPO_ROOT" && env "$LINKER_VAR=rust-lld" \
      cargo build --release --locked -p rway -p rway-tui --target "$MUSL_TARGET")
  fi
fi

RWAY_BIN="$BIN_DIR/rway"
TUI_BIN="$BIN_DIR/rway-tui"
[ -x "$RWAY_BIN" ] || { echo "[FAIL] missing executable rway binary: $RWAY_BIN" >&2; exit 1; }
[ -x "$TUI_BIN" ] || { echo "[FAIL] missing executable rway-tui binary: $TUI_BIN" >&2; exit 1; }

if [ "$CUSTOM_IMAGE" -eq 0 ]; then
  if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
    echo "=== Building minimal clean test image ($IMAGE from debian:bookworm-slim + git) ==="
    docker build -q -t "$IMAGE" - <<'DOCKERFILE'
FROM debian:bookworm-slim
RUN apt-get update -qq \
    && apt-get install -y -qq --no-install-recommends git \
    && rm -rf /var/lib/apt/lists/* \
    && ! command -v python3 \
    && ! command -v python \
    && ! command -v jq
DOCKERFILE
  fi
fi

run_in_clean_container() {
  local name=$1
  local script=$2
  echo "=== $name ($IMAGE) ==="
  docker run --rm \
    -v "$REPO_ROOT:/src:ro" \
    -v "$RWAY_BIN:/bins/rway:ro" \
    -v "$TUI_BIN:/bins/rway-tui:ro" \
    "$IMAGE" \
    bash -euo pipefail -c "$script"
  echo "  [PASS] $name"
}

# Scenario 1: Pure blank container without python3, agy, pi, claude
run_in_clean_container "Scenario 1: blank container (no python3/agy/pi/claude)" '
  for missing in python3 python jq agy pi claude; do
    if command -v "$missing" >/dev/null 2>&1; then
      echo "[FAIL] unexpected tool in blank container: $missing" >&2
      exit 1
    fi
  done

  # 1a: link mode
  export HOME=/tmp/home1
  mkdir -p "$HOME" /work/repo/scripts /work/repo/skill/bin
  cp -R /src/skill/. /work/repo/skill/
  cp /src/scripts/install.sh /work/repo/scripts/install.sh
  cp /bins/rway /work/repo/skill/bin/rway
  cp /bins/rway-tui /work/repo/skill/bin/rway-tui
  chmod +x /work/repo/scripts/install.sh /work/repo/skill/bin/rway /work/repo/skill/bin/rway-tui

  out="$(RWAY_SKIP_BINARIES=1 /work/repo/scripts/install.sh 2>&1)"
  echo "$out"
  [ ! -e "$HOME/.claude/settings.json" ] || { echo "[FAIL] created ~/.claude/settings.json"; exit 1; }
  [ ! -e "$HOME/.gemini/config/hooks.json" ] || { echo "[FAIL] created ~/.gemini/config/hooks.json"; exit 1; }
  [ ! -e "$HOME/.rpi" ] || { echo "[FAIL] created ~/.rpi"; exit 1; }
  printf "%s\n" "$out" | grep -q "宿主环境：未检测到宿主目录" || { echo "[FAIL] misreported hosts on blank machine"; exit 1; }
  if printf "%s\n" "$out" | grep -q "^就绪："; then
    echo "[FAIL] falsely claimed ready on blank machine without backend" >&2
    exit 1
  fi
  printf "%s\n" "$out" | grep -q "下一步：安装 \`agy\` 后运行 \`rway init\`" || { echo "[FAIL] missing next-step hint"; exit 1; }

  # 1b: rway --help piped to head (no BrokenPipe panic), rway hosts, rway tiers, rway init --auto
  export PATH="$HOME/.local/bin:$PATH"
  help_err="$(mktemp)"
  set +o pipefail
  rway --help 2>"$help_err" | head -n 20 >/dev/null
  set -o pipefail
  if [ -s "$help_err" ]; then
    echo "[FAIL] rway --help | head emitted stderr:" >&2
    cat "$help_err" >&2
    exit 1
  fi

  hosts_out="$(rway hosts 2>&1)"
  printf "%s\n" "$hosts_out" | grep -q "正式支持的主控宿主" || { echo "[FAIL] rway hosts unexpected: $hosts_out"; exit 1; }
  printf "%s\n" "$hosts_out" | grep -q "Antigravity CLI (agy)" || { echo "[FAIL] rway hosts missing agy"; exit 1; }

  tiers_rc=0
  tiers_out="$(rway tiers 2>&1)" || tiers_rc=$?
  echo "$tiers_out"
  [ "$tiers_rc" -eq 1 ] || { echo "[FAIL] expected rway tiers exit 1 when unset, got $tiers_rc"; exit 1; }
  printf "%s\n" "$tiers_out" | grep -q "tiers --preset agy" || { echo "[FAIL] rway tiers missing preset guidance"; exit 1; }
  if printf "%s\n" "$tiers_out" | grep -qiE "python|No such file|Traceback"; then
    echo "[FAIL] rway tiers printed scary python/file error" >&2
    exit 1
  fi

  init_out="$(rway init --auto 2>&1)"
  printf "%s\n" "$init_out" | grep -q "宿主环境：未检测到宿主目录" || { echo "[FAIL] repeat init --auto misreported hosts"; exit 1; }
  if printf "%s\n" "$init_out" | grep -q "^就绪："; then
    echo "[FAIL] repeat init --auto falsely claimed ready" >&2
    exit 1
  fi

  # 1c: --copy mode with binaries ONLY in target/release/ (survives deleting target/)
  export HOME=/tmp/home1copy
  mkdir -p "$HOME" /work/repo2/scripts /work/repo2/target/release
  cp -R /src/skill /work/repo2/skill
  rm -rf /work/repo2/skill/bin
  cp /src/scripts/install.sh /work/repo2/scripts/install.sh
  cp /bins/rway /work/repo2/target/release/rway
  cp /bins/rway-tui /work/repo2/target/release/rway-tui
  chmod +x /work/repo2/scripts/install.sh /work/repo2/target/release/rway /work/repo2/target/release/rway-tui
  RWAY_SKIP_BINARIES=1 /work/repo2/scripts/install.sh --copy >/dev/null
  [ ! -e "$HOME/.rpi" ] || { echo "[FAIL] --copy created ~/.rpi"; exit 1; }
  [ -x "$HOME/.agents/skills/rway/bin/rway" ] || { echo "[FAIL] --copy did not bundle bin/rway"; exit 1; }
  rm -rf /work/repo2/target
  "$HOME/.local/bin/rway" --version >/dev/null || { echo "[FAIL] ~/.local/bin/rway broken after deleting target/"; exit 1; }
'

# Scenario 2: Logged-in agy via keyring/OAuth (no ~/.gemini files) + empty accounts.json boundary
run_in_clean_container "Scenario 2: keyring-logged-in agy (no ~/.gemini) + empty accounts.json boundary" '
  cat >/usr/local/bin/agy <<'\''EOF'\''
#!/bin/sh
if [ "${1:-}" = "--version" ]; then echo "1.6.0"; exit 0; fi
if [ "${1:-}" = "models" ]; then
  if [ "${MOCK_AGY_AUTH:-1}" = "1" ]; then
    printf "gemini-4-neon-high\tGemini 4 Neon (High)\n"
    printf "gemini-4-neon-medium\tGemini 4 Neon (Medium)\n"
    printf "gemini-4-carbon-medium\tGemini 4 Carbon (Medium)\n"
    printf "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)\n"
    printf "claude-sonnet-5-5-high\tClaude Sonnet 5.5 (High)\n"
    exit 0
  fi
  echo "not signed in" >&2
  exit 1
fi
exit 1
EOF
  chmod +x /usr/local/bin/agy

  export HOME=/tmp/home2
  mkdir -p "$HOME" /work/repo/scripts /work/repo/skill/bin
  cp -R /src/skill/. /work/repo/skill/
  cp /src/scripts/install.sh /work/repo/scripts/install.sh
  cp /bins/rway /work/repo/skill/bin/rway
  cp /bins/rway-tui /work/repo/skill/bin/rway-tui
  chmod +x /work/repo/scripts/install.sh /work/repo/skill/bin/rway /work/repo/skill/bin/rway-tui

  out="$(MOCK_AGY_AUTH=1 RWAY_SKIP_BINARIES=1 /work/repo/scripts/install.sh 2>&1)"
  echo "$out"
  printf "%s\n" "$out" | grep -q "宿主环境：agy$" || { echo "[FAIL] expected hosts=agy only"; exit 1; }
  printf "%s\n" "$out" | grep -q "host 直通模式" || { echo "[FAIL] did not enable host mode"; exit 1; }
  [ -f "$HOME/.gemini/config/hooks.json" ] || { echo "[FAIL] missing hooks.json"; exit 1; }
  [ ! -e "$HOME/.claude/settings.json" ] || { echo "[FAIL] spurious claude settings.json"; exit 1; }
  grep -q "\"mode\": \"host\"" "$HOME/.config/delegate/agy-accounts/accounts.json" || { echo "[FAIL] accounts.json not mode=host"; exit 1; }
  grep -q "\"neon\"" "$HOME/.config/delegate/config.json" || { echo "[FAIL] missing neon preset"; exit 1; }
  grep -q "\"carbon\"" "$HOME/.config/delegate/config.json" || { echo "[FAIL] missing carbon preset"; exit 1; }
  [ -f "$HOME/.config/delegate/fit.json" ] || { echo "[FAIL] missing fit.json"; exit 1; }

  export PATH="$HOME/.local/bin:$PATH"
  tiers_out="$(rway tiers)"
  if printf "%s\n" "$tiers_out" | grep -q "提示："; then
    echo "[FAIL] unexpected hints from rway tiers:" >&2
    echo "$tiers_out" >&2
    exit 1
  fi

  # Empty accounts.json boundary: unauthed must NOT claim ready; authed must enable host mode
  export HOME=/tmp/home2b
  mkdir -p "$HOME/.config/delegate/agy-accounts"
  printf "{\"schemaVersion\":1,\"mode\":\"fixed\",\"active\":null,\"accounts\":{}}\n" > "$HOME/.config/delegate/agy-accounts/accounts.json"
  unauth_out="$(MOCK_AGY_AUTH=0 /bins/rway init --auto 2>&1)"
  echo "$unauth_out"
  if printf "%s\n" "$unauth_out" | grep -q "^就绪："; then
    echo "[FAIL] empty accounts.json when unauthed falsely claimed ready" >&2
    exit 1
  fi
  printf "%s\n" "$unauth_out" | grep -q "下一步：运行 \`rway init\` 完成首次 agy 登录" || { echo "[FAIL] missing login guidance"; exit 1; }

  auth_out="$(MOCK_AGY_AUTH=1 /bins/rway init --auto 2>&1)"
  printf "%s\n" "$auth_out" | grep -q "host 直通模式" || { echo "[FAIL] empty accounts.json failed to upgrade to host mode"; exit 1; }
  grep -q "\"mode\": \"host\"" "$HOME/.config/delegate/agy-accounts/accounts.json" || { echo "[FAIL] accounts.json did not switch to host"; exit 1; }
'

# Scenario 3: Existing ~/.gemini/antigravity credential file (veteran agy user)
run_in_clean_container "Scenario 3: existing ~/.gemini/antigravity cred file" '
  cat >/usr/local/bin/agy <<'\''EOF'\''
#!/bin/sh
if [ "${1:-}" = "--version" ]; then echo "1.6.0"; exit 0; fi
if [ "${1:-}" = "models" ]; then
  printf "gemini-4-neon-high\tGemini 4 Neon (High)\n"
  printf "gemini-4-carbon-medium\tGemini 4 Carbon (Medium)\n"
  printf "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)\n"
  exit 0
fi
exit 0
EOF
  chmod +x /usr/local/bin/agy

  export HOME=/tmp/home3
  mkdir -p "$HOME/.gemini/antigravity" /work/repo/scripts /work/repo/skill/bin
  cp -R /src/skill/. /work/repo/skill/
  cp /src/scripts/install.sh /work/repo/scripts/install.sh
  cp /bins/rway /work/repo/skill/bin/rway
  cp /bins/rway-tui /work/repo/skill/bin/rway-tui
  chmod +x /work/repo/scripts/install.sh /work/repo/skill/bin/rway /work/repo/skill/bin/rway-tui

  cat >"$HOME/.gemini/antigravity/antigravity-oauth-token" <<'\''EOF'\''
{"auth_method":"consumer","id_token_email":"veteran@example.test","token":{"access_token":"FAKE-ACCESS-3","refresh_token":"FAKE-REFRESH-3","expiry":"2099-01-01T00:00:00Z","token_type":"Bearer"}}
EOF

  out="$(RWAY_SKIP_BINARIES=1 /work/repo/scripts/install.sh 2>&1)"
  echo "$out"
  printf "%s\n" "$out" | grep -q "宿主环境：agy$" || { echo "[FAIL] expected hosts=agy"; exit 1; }
  printf "%s\n" "$out" | grep -q "veteran（已从 ~/.gemini 导入" || { echo "[FAIL] did not import veteran slot"; exit 1; }
  [ ! -e "$HOME/.rpi" ] || { echo "[FAIL] unexpectedly created ~/.rpi"; exit 1; }
  grep -q "\"active\": \"veteran\"" "$HOME/.config/delegate/agy-accounts/accounts.json" || { echo "[FAIL] veteran not active"; exit 1; }

  export PATH="$HOME/.local/bin:$PATH"
  tiers_out="$(rway tiers)"
  printf "%s\n" "$tiers_out" | grep -q "write: neon → agy/gemini-4-neon" || { echo "[FAIL] write tier not agy"; exit 1; }
  if printf "%s\n" "$tiers_out" | grep -q "Pi 里还有"; then
    echo "[FAIL] should not nag about Pi models when Pi is absent" >&2
    exit 1
  fi
  rway protocol | grep -q "\"name\":\"agy\"" || { echo "[FAIL] protocol missing agy"; exit 1; }
'

# Scenario 4: First-run account selection (single host mode & multi-slot unactivated)
run_in_clean_container "Scenario 4: first-run account selection (host mode & multi-slot)" '
  export PATH="/bins:$PATH"
  cat >/usr/local/bin/agy <<'\''EOF'\''
#!/bin/sh
if [ "${1:-}" = "--version" ]; then echo "1.6.0"; exit 0; fi
if [ "${1:-}" = "models" ]; then
  printf "gemini-4-neon-high\tGemini 4 Neon (High)\n"
  printf "gemini-4-carbon-medium\tGemini 4 Carbon (Medium)\n"
  printf "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)\n"
  exit 0
fi
exit 0
EOF
  chmod +x /usr/local/bin/agy

  mkdir -p /work/demo-repo
  git -C /work/demo-repo init -q
  git -C /work/demo-repo config user.name Test
  git -C /work/demo-repo config user.email test@example.test
  echo hi > /work/demo-repo/README.md
  git -C /work/demo-repo add README.md
  git -C /work/demo-repo commit -q -m init
  cd /work/demo-repo

  # 4a: single host mode
  export HOME=/tmp/home4a
  mkdir -p "$HOME"
  rway init --auto >/dev/null
  rway agy accounts | grep -q "委派选号：host" || { echo "[FAIL] agy accounts missing host"; exit 1; }
  pick_out="$(rway agy account pick)"
  echo "$pick_out"
  printf "%s\n" "$pick_out" | grep -q "模式：host（本机默认凭据直通" || { echo "[FAIL] pick misreported host mode"; exit 1; }
  printf "%s\n" "$pick_out" | grep -q "新会话选号 \[Gemini\]：host" || { echo "[FAIL] pick did not select host"; exit 1; }
  rway status | grep -q "运行中 0" || { echo "[FAIL] status failed"; exit 1; }
  rway board | grep -q "在跑 0" || { echo "[FAIL] board failed"; exit 1; }
  rway board --resume | grep -q "Board 恢复摘要" || { echo "[FAIL] board --resume failed"; exit 1; }

  # 4b: multi-slot unactivated -> needs_select guidance -> use auto -> ready
  export HOME=/tmp/home4b
  mkdir -p "$HOME/.config/delegate/agy-accounts/acct-a" "$HOME/.config/delegate/agy-accounts/acct-b"
  printf "{\"auth_method\":\"consumer\",\"id_token_email\":\"a@example.test\",\"token\":{\"access_token\":\"FAKE-A\",\"refresh_token\":\"FAKE-RA\",\"expiry\":\"2099-01-01T00:00:00Z\"}}\n" > "$HOME/.config/delegate/agy-accounts/acct-a/antigravity-oauth-token"
  printf "{\"auth_method\":\"consumer\",\"id_token_email\":\"b@example.test\",\"token\":{\"access_token\":\"FAKE-B\",\"refresh_token\":\"FAKE-RB\",\"expiry\":\"2099-01-01T00:00:00Z\"}}\n" > "$HOME/.config/delegate/agy-accounts/acct-b/antigravity-oauth-token"
  printf "{\"schemaVersion\":1,\"mode\":\"fixed\",\"active\":null,\"accounts\":{\"acct-a\":{\"id\":\"acct-a\",\"email\":\"a@example.test\"},\"acct-b\":{\"id\":\"acct-b\",\"email\":\"b@example.test\"}}}\n" > "$HOME/.config/delegate/agy-accounts/accounts.json"

  init4b="$(rway init --auto 2>&1)"
  echo "$init4b"
  if printf "%s\n" "$init4b" | grep -q "^就绪："; then
    echo "[FAIL] multi-slot unactivated falsely claimed ready" >&2
    exit 1
  fi
  printf "%s\n" "$init4b" | grep -q "下一步：运行 \`rway agy account use\` 选中要启用的 agy 账号" || { echo "[FAIL] missing needs_select next step"; exit 1; }

  rway agy account use auto >/dev/null
  rway agy accounts | grep -q "委派选号：auto" || { echo "[FAIL] auto not active"; exit 1; }
  rway status >/dev/null
  rway board >/dev/null
'

# Scenario 5: Zero-python3 native hooks & violent rm -rf Fail-Open (normal + 128 KiB JSON)
run_in_clean_container "Scenario 5: zero-python3 native hooks & violent rm -rf Fail-Open" '
  ! command -v python3 || { echo "[FAIL] python3 must not exist"; exit 1; }
  cat >/usr/local/bin/agy <<'\''EOF'\''
#!/bin/sh
if [ "${1:-}" = "--version" ]; then echo "1.6.0"; exit 0; fi
if [ "${1:-}" = "models" ]; then printf "gemini-4-neon-high\tGemini 4 Neon (High)\n"; exit 0; fi
exit 0
EOF
  chmod +x /usr/local/bin/agy

  export HOME=/tmp/home5
  mkdir -p "$HOME" /work/repo/scripts /work/repo/skill/bin /work/proj/.local/run/delegate
  git -C /work/proj init -q
  cp -R /src/skill/. /work/repo/skill/
  cp /src/scripts/install.sh /work/repo/scripts/install.sh
  cp /bins/rway /work/repo/skill/bin/rway
  cp /bins/rway-tui /work/repo/skill/bin/rway-tui
  chmod +x /work/repo/scripts/install.sh /work/repo/skill/bin/rway /work/repo/skill/bin/rway-tui

  RWAY_SKIP_BINARIES=1 /work/repo/scripts/install.sh >/dev/null
  PRE_CMD="$(grep -o "\"command\": \".*hook pre-tool-use.*\"" "$HOME/.gemini/config/hooks.json" | sed -e "s/^\"command\": \"//" -e "s/\"$//" -e "s/\\\\\"/\"/g" -e "s/\\\\\\\\/\\\\/g")"
  STOP_CMD="$(grep -o "\"command\": \".*hook check.*\"" "$HOME/.gemini/config/hooks.json" | sed -e "s/^\"command\": \"//" -e "s/\"$//" -e "s/\\\\\"/\"/g" -e "s/\\\\\\\\/\\\\/g")"
  [ -n "$PRE_CMD" ] && [ -n "$STOP_CMD" ] || { echo "[FAIL] failed to extract hook commands"; exit 1; }

  cd /work/proj
  safe_out="$(printf "{\"cwd\":\"/work/proj\",\"toolCall\":{\"name\":\"run_command\",\"args\":{\"CommandLine\":\"ls -la\",\"WaitMsBeforeAsync\":5000}}}" | sh -c "$PRE_CMD")"
  [ "$safe_out" = "{\"decision\":\"allow\"}" ] || { echo "[FAIL] safe cmd: $safe_out"; exit 1; }

  gc_out="$(printf "{\"cwd\":\"/work/proj\",\"toolCall\":{\"name\":\"run_command\",\"args\":{\"CommandLine\":\"git gc --prune=now\",\"WaitMsBeforeAsync\":5000}}}" | sh -c "$PRE_CMD")"
  printf "%s\n" "$gc_out" | grep -q "\"decision\":\"deny\"" || { echo "[FAIL] git gc --prune=now not denied: $gc_out"; exit 1; }
  printf "%s\n" "$gc_out" | grep -q "uncleaned rway runs" || { echo "[FAIL] git gc reason missing rway branding: $gc_out"; exit 1; }

  pgrep_out="$(printf "{\"cwd\":\"/work/proj\",\"toolCall\":{\"name\":\"run_command\",\"args\":{\"CommandLine\":\"pgrep -f worker\",\"WaitMsBeforeAsync\":5000}}}" | sh -c "$PRE_CMD")"
  printf "%s\n" "$pgrep_out" | grep -q "\"decision\":\"deny\"" || { echo "[FAIL] pgrep -f not denied: $pgrep_out"; exit 1; }

  wait_out="$(printf "{\"cwd\":\"/work/proj\",\"toolCall\":{\"name\":\"run_command\",\"args\":{\"CommandLine\":\"rway wait --any\",\"WaitMsBeforeAsync\":5000}}}" | sh -c "$PRE_CMD")"
  printf "%s\n" "$wait_out" | grep -q "\"decision\":\"deny\"" || { echo "[FAIL] fg rway wait not denied: $wait_out"; exit 1; }
  printf "%s\n" "$wait_out" | grep -q "rway wait/run/reply --wait" || { echo "[FAIL] wait reason missing rway branding: $wait_out"; exit 1; }

  stop_out="$(printf "{\"conversationId\":\"conv-5\"}" | sh -c "$STOP_CMD")"
  [ "$stop_out" = "{}" ] || { echo "[FAIL] stop hook: $stop_out"; exit 1; }

  # Violently delete ~/.local/bin and all skill directories, then verify Fail-Open with normal & >128 KiB stdin
  rm -rf "$HOME/.local/bin" "$HOME/.gemini/config/skills" "$HOME/.claude/skills" "$HOME/.agents/skills"
  pre_fo="$(printf "{\"toolCall\":{\"name\":\"run_command\",\"args\":{\"CommandLine\":\"echo hi\"}}}" | sh -c "$PRE_CMD")"
  [ "$pre_fo" = "{\"decision\":\"allow\"}" ] || { echo "[FAIL] pre fail-open small: $pre_fo"; exit 1; }
  stop_fo="$(printf "{\"conversationId\":\"conv-5\"}" | sh -c "$STOP_CMD")"
  [ "$stop_fo" = "{}" ] || { echo "[FAIL] stop fail-open small: $stop_fo"; exit 1; }

  BIG_PAD="$(dd if=/dev/zero bs=1024 count=132 2>/dev/null | tr "\0" "A")"
  BIG_JSON="{\"toolCall\":{\"name\":\"run_command\",\"args\":{\"CommandLine\":\"echo ${BIG_PAD}\"}}}"
  [ "${#BIG_JSON}" -gt 131072 ] || { echo "[FAIL] big payload too small: ${#BIG_JSON}"; exit 1; }
  pre_big="$(printf "%s" "$BIG_JSON" | sh -c "$PRE_CMD")"
  [ "$pre_big" = "{\"decision\":\"allow\"}" ] || { echo "[FAIL] pre fail-open 128KiB: $pre_big"; exit 1; }
  stop_big="$(printf "%s" "$BIG_JSON" | sh -c "$STOP_CMD")"
  [ "$stop_big" = "{}" ] || { echo "[FAIL] stop fail-open 128KiB: $stop_big"; exit 1; }
'

# Scenario 6: Legacy delegate migration + --copy uninstall after deleting source build artifacts (zero python3/jq)
run_in_clean_container "Scenario 6: legacy delegate migration & --copy uninstall after deleting build artifacts" '
  ! command -v python3 && ! command -v jq || { echo "[FAIL] python3/jq must not exist"; exit 1; }
  export HOME=/tmp/home6
  mkdir -p "$HOME/.gemini/config" "$HOME/.claude" /work/repo/scripts /work/repo/target/release
  cp -R /src/skill /work/repo/skill
  rm -rf /work/repo/skill/bin
  cp /src/scripts/install.sh /work/repo/scripts/install.sh
  cp /bins/rway /work/repo/target/release/rway
  cp /bins/rway-tui /work/repo/target/release/rway-tui
  chmod +x /work/repo/scripts/install.sh /work/repo/target/release/rway /work/repo/target/release/rway-tui

  cat >"$HOME/.gemini/config/hooks.json" <<'\''EOF'\''
{
  "delegate": {
    "Stop": [
      {"type": "command", "command": "python3 \"$HOME/.gemini/config/skills/delegate/hooks/claude-code-stop.py\""}
    ],
    "PreToolUse": [
      {"matcher": "run_command", "hooks": [{"type": "command", "command": "python3 \"$HOME/.gemini/config/skills/delegate/hooks/claude-code-background.py\" --format agy"}]}
    ]
  },
  "my-user-hook": {
    "Stop": [{"type": "command", "command": "echo keep-agy-user"}]
  }
}
EOF
  cat >"$HOME/.claude/settings.json" <<'\''EOF'\''
{
  "theme": "dark",
  "hooks": {
    "Stop": [
      {"hooks": [{"type": "command", "command": "python3 \"$HOME/.claude/skills/delegate/hooks/claude-code-stop.py\""}]},
      {"hooks": [{"type": "command", "command": "echo keep-claude-user"}]}
    ],
    "PreToolUse": [
      {"matcher": "Bash", "hooks": [{"type": "command", "command": "python3 \"$HOME/.claude/skills/delegate/hooks/claude-code-background.py\""}]}
    ]
  }
}
EOF

  RWAY_SKIP_BINARIES=1 /work/repo/scripts/install.sh --copy >/dev/null
  # Assert atomic migration & user hooks preserved
  for cfg in "$HOME/.gemini/config/hooks.json" "$HOME/.claude/settings.json"; do
    grep -q "hook pre-tool-use" "$cfg" || { echo "[FAIL] missing native pre-tool-use in $cfg"; exit 1; }
    grep -q "hook check" "$cfg" || { echo "[FAIL] missing native stop hook in $cfg"; exit 1; }
    if grep -qE "claude-code-|skills/delegate/|python3" "$cfg"; then
      echo "[FAIL] legacy python/delegate hook left in $cfg" >&2
      cat "$cfg" >&2
      exit 1
    fi
  done
  grep -q "echo keep-agy-user" "$HOME/.gemini/config/hooks.json" || { echo "[FAIL] lost agy user hook"; exit 1; }
  grep -q "echo keep-claude-user" "$HOME/.claude/settings.json" || { echo "[FAIL] lost claude user hook"; exit 1; }
  if grep -q "\"delegate\"" "$HOME/.gemini/config/hooks.json"; then
    echo "[FAIL] legacy delegate group left in hooks.json" >&2
    exit 1
  fi

  # Delete source build artifacts completely, then run --uninstall
  rm -rf /work/repo/target
  un_out="$(/work/repo/scripts/install.sh --uninstall 2>&1)"
  echo "$un_out"
  if printf "%s\n" "$un_out" | grep -q "\[WARN\]"; then
    echo "[FAIL] unexpected WARN during --uninstall:" >&2
    echo "$un_out" >&2
    exit 1
  fi

  for cfg in "$HOME/.gemini/config/hooks.json" "$HOME/.claude/settings.json"; do
    if grep -qE "rway|delegate|hook check|hook pre-tool-use" "$cfg"; then
      echo "[FAIL] leftover rway hook in $cfg after --uninstall:" >&2
      cat "$cfg" >&2
      exit 1
    fi
  done
  grep -q "echo keep-agy-user" "$HOME/.gemini/config/hooks.json" || { echo "[FAIL] lost agy user hook on uninstall"; exit 1; }
  grep -q "echo keep-claude-user" "$HOME/.claude/settings.json" || { echo "[FAIL] lost claude user hook on uninstall"; exit 1; }
  for leftover in \
    "$HOME/.agents/skills/rway" \
    "$HOME/.claude/skills/rway" \
    "$HOME/.gemini/config/skills/rway" \
    "$HOME/.local/bin/rway" \
    "$HOME/.local/bin/rway-tui" \
    "$HOME/.local/bin/delegate" \
    "$HOME/.local/bin/delegate-tui"; do
    if [ -e "$leftover" ] || [ -L "$leftover" ]; then
      echo "[FAIL] leftover after --uninstall: $leftover" >&2
      exit 1
    fi
  done
'

# Scenario 7: Idempotent reinstall & foreign ~/.local/bin/rway conflict warning
run_in_clean_container "Scenario 7: idempotent reinstall & foreign ~/.local/bin/rway WARN" '
  export HOME=/tmp/home7
  mkdir -p "$HOME" /work/repo/scripts /work/repo/skill/bin
  cp -R /src/skill/. /work/repo/skill/
  cp /src/scripts/install.sh /work/repo/scripts/install.sh
  cp /bins/rway /work/repo/skill/bin/rway
  cp /bins/rway-tui /work/repo/skill/bin/rway-tui
  chmod +x /work/repo/scripts/install.sh /work/repo/skill/bin/rway /work/repo/skill/bin/rway-tui

  RWAY_SKIP_BINARIES=1 /work/repo/scripts/install.sh >/dev/null
  run2="$(RWAY_SKIP_BINARIES=1 /work/repo/scripts/install.sh 2>&1)"
  echo "$run2"
  printf "%s\n" "$run2" | grep -q "\[Already linked\]" || { echo "[FAIL] second install not idempotent"; exit 1; }
  [ ! -e "$HOME/.claude/settings.json" ] || { echo "[FAIL] 2nd install created ~/.claude/settings.json"; exit 1; }
  [ ! -e "$HOME/.gemini/config/hooks.json" ] || { echo "[FAIL] 2nd install created ~/.gemini/config/hooks.json"; exit 1; }
  [ ! -e "$HOME/.rpi" ] || { echo "[FAIL] 2nd install created ~/.rpi"; exit 1; }

  # Foreign ~/.local/bin/rway -> explicit [WARN], untouched foreign binary, no hijacked delegate symlink
  export HOME=/tmp/home7b
  mkdir -p "$HOME/.local/bin"
  printf "#!/bin/sh\necho foreign-binary\n" > "$HOME/.local/bin/rway"
  chmod +x "$HOME/.local/bin/rway"
  warn_err="$(mktemp)"
  RWAY_SKIP_BINARIES=1 /work/repo/scripts/install.sh >/dev/null 2>"$warn_err"
  cat "$warn_err"
  grep -q "\[WARN\]" "$warn_err" || { echo "[FAIL] missing [WARN] on foreign ~/.local/bin/rway"; exit 1; }
  grep -q ".local/bin/rway" "$warn_err" || { echo "[FAIL] WARN missing path"; exit 1; }
  [ "$("$HOME/.local/bin/rway")" = "foreign-binary" ] || { echo "[FAIL] foreign binary overwritten"; exit 1; }
  if [ -e "$HOME/.local/bin/delegate" ] || [ -L "$HOME/.local/bin/delegate" ]; then
    echo "[FAIL] should not link ~/.local/bin/delegate to foreign rway" >&2
    exit 1
  fi
'

echo "=== ALL 7 DOCKER FRESH-INSTALL SCENARIOS PASSED ==="
