<p align="center">
  <img src="docs/assets/hero.webp" alt="rway — Local-First Multi-Agent Engineering Orchestrator" width="100%" />
</p>

<p align="center">
  <strong>Parallel worktree lanes, independent review, background premerge, iteration-speed gates, and a zero-lock 4-tab TUI cockpit — in static Rust binaries (Linux only).</strong>
</p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <img alt="Version" src="https://img.shields.io/badge/version-7.0.0-F59E0B?style=flat-square" />
  <img alt="Rust" src="https://img.shields.io/badge/rust-static%20musl-0F172A?style=flat-square&logo=rust" />
  <img alt="Platform" src="https://img.shields.io/badge/linux-x86__64%20%7C%20aarch64-38BDF8?style=flat-square" />
  <img alt="License" src="https://img.shields.io/badge/license-AGPL--3.0--only-34D399?style=flat-square" />
</p>

---

## Why `rway`?

Running one coding agent is easy. Running **four to eight agents in parallel across real repositories** breaks down fast:

- **Mainline collisions**: agents overwrite each other's working tree or race on `target/` and `node_modules/`.
- **Context explosion**: reading thousands of lines of worker chat logs bloats the controller agent's context window.
- **Unverified landings**: diffs land without independent review, layered tests, or risk checks.
- **Cold rebuilds & slow gates**: every fresh branch pays full compilation and re-runs unchanged test steps.
- **Silent drift & code bloat**: large files quietly grow into unmaintainable monoliths while long-running tasks stall unseen.

**`rway`** (*run + way / runway / railway*) is a local-first, single-binary Rust orchestrator designed for controller agents (Claude Code, Antigravity `agy`, Codex) and human engineers. Heavy work runs off-mainline in reusable worktree lanes; the controller reviews by structured **L0–L3 Review Cards**, not raw transcripts; verified changes fast-forward onto `main` with `rway land`.

<p align="center">
  <img src="docs/assets/rway-lifecycle.svg" alt="rway Run Lifecycle" width="100%" />
</p>

---

## Core Capabilities

| Capability | What it does |
| --- | --- |
| **Isolated Worktree Pool** | Reusable worktree slots preserve `target/`, `node_modules/`, and caches across tasks. Enforces path ownership (`--protect`), pins snapshots (`refs/delegate/<run>`) against `git gc`, and auto-cleans after landing. |
| **Scout → Write → Review Pipeline** | Caches read-only codebase maps across follow-up runs, runs layered `acceptRules` (fast checks first, slow checks in parallel with an independent read-only reviewer), and loops `REWORK` verdicts back with exact file:line pointers. |
| **Background Premerge & `rway land`** | A per-repo `_merge-worker` 3-way merges `PASS` runs onto current `HEAD` off-mainline and runs verification before you even ask. `rway land` fast-forwards verified changes in `<2s`, commits with traceability trailers, and archives all evidence. |
| **L0–L3 Review Cards & Code Health Ratchet** | Progressive disclosure from 1-line status (L0) → 1-screen Review Card (L1) → risky hunks only (L2) → full diff (L3). Built-in zero-config monolith/hotspot tracking (`prod_lines × recent_commits`) and net-production-line ratchets that never penalize adding inline tests. |
| **Native Iteration Speed (`step` & `gate`)** | Built-in cross-worktree content-hash step memoization (`rway step` / `rway steps`) and gate budget/CPU regression tracking (`rway gate`, using `wait4` user+sys time and slowest-test extraction). |
| **Worktable, DAG Queue & Owner Desk** | Machine-wide `work.jsonl` 7-state tracker with dependency prerequisites, deterministic zero-LLM DAG auto-dispatch (`rway queue`), ETA calibration, and `rway work ask` (`Qxx`) to surface only high-leverage human decisions. |
| **Multi-Account Quota & Compute Router** | Load-balances across account pools with real usage telemetry, defers host login switches safely, serializes heavy builds via cgroup-aware jobserver `lane` queues, and offloads builds/GPU jobs over SSH or Colab. |
| **Zero-Lock `rway tui` Cockpit** | Built directly into the single static `rway` binary (with `rway-tui` / `delegate-tui` symlinks), driven by in-process `state/index.json` snapshots and Linux `inotify` across 4 tabs (`1 Overview / 2 Work / 3 Quota / 4 Events`) with first-run account selection — never blocks dispatch or reads. |

---

## Architecture

<p align="center">
  <img src="docs/assets/rway-architecture.svg" alt="rway Architecture" width="100%" />
</p>

### Design Principles

1. **Facts before judgment**: anything a program can compute — diffs, risk flags, inline-test stripping, step hashes, CPU regressions, file ownership — is deterministic Rust code, not an LLM prompt.
2. **Zero-lock reads, `<5ms` writes**: every read path (`status`, `work`, `events`, `card`, `rway-tui`, Stop hooks) is strictly lock-free against atomic snapshots; control-plane mutations hold a single short lock with zero subprocesses inside.
3. **Progressive disclosure & compression as index**: summaries stay compact and always carry deterministic pointers back to lossless archives (`result.md`, `round-N-verdict.md`, `diff`, `events.jsonl.gz`).
4. **Alert, never silently truncate**: stalled or looping runs emit controller-side alerts without killing in-flight work behind your back.

---

## Quick Start

### Install (Linux x86_64 / aarch64 only)

```bash
curl -fsSL https://raw.githubusercontent.com/zji996/rway/main/scripts/bootstrap.sh | bash
```

Or build directly from the Cargo workspace:

```bash
git clone https://github.com/zji996/rway.git
cd rway
cargo build --release --workspace
./scripts/install.sh
```

> **Backward compatibility**: installing `rway` creates both `rway` / `rway-tui` and compatibility symlinks `delegate` / `delegate-tui`, and automatically reads existing `.delegate.json`, `.iteration-speed.json`, and `~/.local/state/delegate/` ledgers.

### Typical 4-Command Workflow

> **Zero-guesswork first-run setup**: `install.sh` automatically runs `rway init --auto` (imports existing host `agy` credentials or enables keyring `mode="host"` passthrough and writes the recommended strategy preset without overwriting existing config). If `agy` is not signed in yet, run `rway init` once to sign in and activate in one step, or use `rway agy account use` / `rway tiers --preset agy` to pick an account and apply the recommended routing preset. Environment overrides support `RWAY_*` (with `DELEGATE_*` fallback).

```bash
# 1. Dispatch a verifiable task in an isolated worktree (returns in <50ms)
rway start --tier write --name fix-parser \
  --prompt-file .local/briefs/fix-parser.md \
  --accept "cargo test -p my-parser"

# 2. Wait reactively for any finished task (run in background from your controller agent)
rway wait --any

# 3. Inspect the 1-screen L1 Review Card (summary, reviewer verdict, risk & size ratchet)
rway card <run-id>

# 4. Fast-forward verify, commit, archive, and clean worktree in one step
rway land <run-id>
```

### Everyday Companion Commands

```bash
rway init                        # First-run agy login/import & recommended preset (never overwrites user config)
rway tui                         # Launch the 4-tab zero-lock terminal cockpit (1 Overview / 2 Work / 3 Quota / 4 Events)
rway status                      # Cross-repo active tasks, pending landings, owner Qxx
rway work                        # Machine-wide worktable & dependency chains
rway lines --by repo             # Production lines, checkup milestones, monoliths & hotspots
rway step --name clippy -- cargo clippy -- -D warnings
rway gate --name full --budget 6m -- ./scripts/gate.sh
```

---

## Repository Layout

```text
rway/
├── Cargo.toml                   # Single-binary Cargo workspace (rway + built-in rway tui)
├── crates/
│   └── rway/                    # Core CLI, worktree pool, review cards, step/gate, quota router & built-in ratatui 4-tab cockpit (src/tui/)
├── skill/                       # Agent skill package (SKILL.md, hooks, references)
├── scripts/                     # bootstrap, install, release-binary, verify, check
├── tests/                       # End-to-end Python & CLI integration suites
└── docs/assets/                 # Logo, hero banner, and vector architecture diagrams
```

---

## Agent & Hook Integration

`rway` ships a lightweight agent skill (`skill/SKILL.md`) plus zero-lock host hooks for **Claude Code**, **Antigravity (`agy`)**, and **Codex**:

```bash
rway install-hooks --host claude   # Installs Stop hook & background-wait guard
rway install-hooks --host agy      # Installs Antigravity Stop hook
```

- **Stop hook** prevents a controller agent from ending its turn while unread deliveries, worker questions, or stalled runs remain unresolved.
- **PreToolUse guard** ensures long `rway wait` commands always run asynchronously instead of blocking the foreground shell.

---

## License

AGPL-3.0-only (starting from v7.1.0) — see [LICENSE](LICENSE). Commercial dual-licensing is available from AIA Tech Co.
