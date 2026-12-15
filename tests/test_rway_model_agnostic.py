"""End-to-end model-agnostic acceptance tests (M7).

Proves that a brand-new set of fictional model IDs and aliases (never referenced anywhere in
production code or presets) works end-to-end purely via config.json across all 6 core paths:
  1. Standard dispatch (`--class build|hard|design`, `--tier scout`) + `rway route explain --json`
  2. High-risk review escalation (`review.highRiskModel: {"role": "critical-review"}`),
     selecting `autoEscalate: true` fictional `arch-lead` and never `expensive-locked`
  3. Rework escalation (`review.reworkModel: {"role": "rework-escalate"}`),
     escalating from `builder-v1` to `builder-v2` while excluding the current alias
  4. Explicit `quotaPool` `autoSwitch` for a fictional `agy` model with zero legacy stems,
     and fail-closed disablement when `quotaPool` is omitted
  5. Canary comparison (`route explain --candidate`) + atomic promotion (`route promote`)
  6. Atomic rollback (`route rollback`) + in-flight run `meta.json` isolation
  7. Static regression guard confirming zero hardcoded generation model names in docs & core code
"""
import json
import os
import re
import sys
import time
import unittest
from pathlib import Path

_TESTS_DIR = str(Path(__file__).resolve().parent)
if _TESTS_DIR not in sys.path:
    sys.path.insert(0, _TESTS_DIR)

import test_delegate as fixtures
import test_delegate_638 as acct_fixtures

REPO_ROOT = Path(__file__).resolve().parent.parent


def _fictional_config() -> dict:
    """Complete model-agnostic config using brand-new fictional models & aliases."""
    return {
        "thinking": "medium",
        "models": {
            "scout-alpha": {
                "model": "pi/acme-zephyr-lite",
                "thinking": "low",
                "cost": "low",
                "capabilities": ["scout", "review", "fast"],
                "modalities": ["text", "image"],
                "contextTokens": 128000,
                "price": {"input": 0.4, "output": 1.6, "cachedInput": 0.04},
                "autoEscalate": False,
            },
            "builder-v1": {
                "model": "agy/acme-polaris-1",
                "thinking": "medium",
                "cost": "main",
                "capabilities": ["code", "review", "scout", "reasoning"],
                "modalities": ["text", "image"],
                "contextTokens": 256000,
                "price": {"input": 2.0, "output": 8.0, "cachedInput": 0.2},
                "autoEscalate": True,
                "quotaPool": "gemini",
            },
            "builder-v2": {
                "model": "agy/acme-polaris-2",
                "thinking": "high",
                "cost": "main",
                "capabilities": ["code", "review", "reasoning", "debug"],
                "modalities": ["text", "image"],
                "contextTokens": 512000,
                "price": {"input": 2.5, "output": 10.0, "cachedInput": 0.25},
                "autoEscalate": True,
                "quotaPool": "gemini",
            },
            "arch-lead": {
                "model": "codex/acme-orion-9",
                "thinking": "high",
                "cost": "high",
                "capabilities": ["code", "review", "reasoning", "architecture", "design"],
                "modalities": ["text", "image"],
                "contextTokens": 400000,
                "price": {"input": 8.0, "output": 24.0, "cachedInput": 0.8},
                "autoEscalate": True,
            },
            "expensive-locked": {
                "model": "codex/acme-titan-x",
                "thinking": "high",
                "cost": "high",
                "capabilities": ["code", "review", "reasoning", "architecture", "design"],
                "modalities": ["text", "image"],
                "contextTokens": 400000,
                "price": {"input": 15.0, "output": 45.0},
                "autoEscalate": False,
            },
            "unpooled-v1": {
                "model": "agy/acme-unpooled-9",
                "thinking": "medium",
                "cost": "main",
                "capabilities": ["code"],
                "modalities": ["text"],
                "contextTokens": 128000,
                "autoEscalate": False,
            },
        },
        "roles": {
            "implement": {
                "candidates": ["builder-v1", "builder-v2"],
                "require": ["code"],
                "modalities": ["text"],
                "minContextTokens": 128000,
                "maxCost": "main",
                "prefer": "ordered",
            },
            "deep-solve": {
                "candidates": ["arch-lead", "builder-v2"],
                "require": ["reasoning"],
                "maxCost": "high",
                "prefer": "ordered",
            },
            "architecture": {
                "candidates": ["arch-lead", "expensive-locked"],
                "require": ["design", "architecture"],
                "maxCost": "high",
                "prefer": "ordered",
            },
            "critical-review": {
                "candidates": ["expensive-locked", "arch-lead"],
                "require": ["review", "reasoning"],
                "maxCost": "high",
                "prefer": "ordered",
            },
            "rework-escalate": {
                "candidates": ["builder-v1", "expensive-locked", "builder-v2"],
                "require": ["code"],
                "maxCost": "high",
                "prefer": "ordered",
            },
        },
        "tiers": {
            "scout": "scout-alpha",
            "review": "builder-v1",
            "write": "builder-v1",
        },
        "classModels": {
            "build": {"role": "implement"},
            "hard": {"role": "deep-solve"},
            "review": "builder-v1",
            "design": {"role": "architecture"},
        },
        "review": {
            "enabled": True,
            "model": "builder-v1",
            "thinking": "medium",
            "highRiskModel": {"role": "critical-review"},
            "reworkModel": {"role": "rework-escalate"},
        },
    }


class RwayModelAgnosticTests(unittest.TestCase):
    fake_pi = fixtures.DelegateTests.fake_pi
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome
    repo = fixtures.DelegateTests.repo
    until = fixtures.DelegateTests.until

    def setUp(self):
        fixtures.DelegateTests.setUp(self)
        self.fake_home = self.work / "home"
        self.fake_home.mkdir(mode=0o700, exist_ok=True)
        self.env["HOME"] = str(self.fake_home)
        self.env["XDG_CONFIG_HOME"] = str(self.fake_home / ".config")
        for k in (
            "DELEGATE_SCOUT_MODEL",
            "DELEGATE_REVIEW_MODEL",
            "DELEGATE_WRITE_MODEL",
            "DELEGATE_THINKING",
            "RWAY_SCOUT_MODEL",
            "RWAY_REVIEW_MODEL",
            "RWAY_WRITE_MODEL",
            "RWAY_THINKING",
            "DELEGATE_AGY_BIN",
            "DELEGATE_CODEX_BIN",
        ):
            self.env.pop(k, None)
        self._install_fake_pi_fictional()

    def _config_path(self) -> Path:
        return Path(self.env["XDG_CONFIG_HOME"]) / "delegate" / "config.json"

    def _write_config(self, cfg: dict | None = None) -> Path:
        cfg_path = self._config_path()
        cfg_path.parent.mkdir(parents=True, exist_ok=True)
        cfg_path.write_text(json.dumps(cfg or _fictional_config(), indent=2) + "\n", encoding="utf-8")
        return cfg_path

    def _install_fake_pi_fictional(self):
        self.fake_pi(
            [fixtures.answer("pi fictional ok"), fixtures.SETTLED],
            list_models_pre=(
                'printf "provider model context max-out thinking images\\n'
                'pi acme-zephyr-lite 128k 8k yes yes\\n"; exit 0'
            ),
        )

    def _install_fake_agy(self, script_body: str, *, gate_file: Path | None = None, ready_file: Path | None = None) -> Path:
        acct_file = Path(self.env["XDG_CONFIG_HOME"]) / "delegate/agy-accounts/accounts.json"
        if not acct_file.exists():
            self._seed_two_agy_accounts_and_quota(
                alpha_gem=(85.0, 85.0),
                beta_gem=(85.0, 85.0),
                alpha_claude=(85.0, 85.0),
                beta_claude=(85.0, 85.0),
            )
        log_file = self.work / "agy-calls.jsonl"
        if log_file.exists():
            log_file.unlink()
        agy = self.work / "bin" / "agy"
        agy.parent.mkdir(parents=True, exist_ok=True)
        gate_snippet = ""
        if ready_file is not None:
            gate_snippet += f"Path({str(ready_file)!r}).write_text('ready', encoding='utf-8')\n"
        if gate_file is not None:
            gate_snippet += (
                f"import time as _t\n"
                f"while not Path({str(gate_file)!r}).exists():\n"
                f"    _t.sleep(0.02)\n"
            )
        agy.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "argv = sys.argv[1:]\n"
            "if '--version' in argv:\n"
            "    print('1.5.25')\n"
            "    sys.exit(0)\n"
            "if argv == ['models']:\n"
            "    print('acme-polaris-1-medium\\tAcme Polaris 1 (Medium)')\n"
            "    print('acme-polaris-1-high\\tAcme Polaris 1 (High)')\n"
            "    print('acme-polaris-2-medium\\tAcme Polaris 2 (Medium)')\n"
            "    print('acme-polaris-2-high\\tAcme Polaris 2 (High)')\n"
            "    print('acme-unpooled-9-medium\\tAcme Unpooled 9 (Medium)')\n"
            "    sys.exit(0)\n"
            "model = ''\n"
            "effort = ''\n"
            "conv_in = ''\n"
            "for i, a in enumerate(argv):\n"
            "    if a == '--model' and i + 1 < len(argv):\n"
            "        model = argv[i + 1]\n"
            "    elif a == '--effort' and i + 1 < len(argv):\n"
            "        effort = argv[i + 1]\n"
            "    elif a == '--conversation' and i + 1 < len(argv):\n"
            "        conv_in = argv[i + 1]\n"
            "for _lvl in ('xhigh', 'medium', 'high', 'low', 'max'):\n"
            "    if model.endswith('-' + _lvl):\n"
            "        model, effort = model[:-len(_lvl) - 1], _lvl\n"
            "        break\n"
            "raw_in = sys.stdin.readline()\n"
            "msg = json.loads(raw_in.strip().splitlines()[-1]) if raw_in.strip() else {}\n"
            "content = msg.get('message', {}).get('content', '')\n"
            "is_reviewer = ('独立只读审查员' in content or '增量 diff' in content)\n"
            f"log_path = Path({str(log_file)!r})\n"
            "calls = log_path.read_text().splitlines() if log_path.exists() else []\n"
            "call_idx = len(calls) + 1\n"
            "with log_path.open('a', encoding='utf-8') as f:\n"
            "    f.write(json.dumps({'idx': call_idx, 'model': model, 'effort': effort, 'is_reviewer': is_reviewer, 'conv_in': conv_in, 'content': content}) + '\\n')\n"
            "conv_id = conv_in or f'conv-{model}-{call_idx}'\n"
            "def emit_ok(text, usage=None):\n"
            "    u = usage or {'input_tokens': 1200, 'output_tokens': 250, 'cache_read_tokens': 400}\n"
            "    print(json.dumps({'event':'init','conversation_id':conv_id}), flush=True)\n"
            "    print(json.dumps({'event':'step_update','step_update':{'step_index':1,'step_type':'agent_response','state':'DONE','text_delta':text}}), flush=True)\n"
            "    print(json.dumps({'event':'result','result':{'conversation_id':conv_id,'status':'SUCCESS','response':text,'usage':u}}), flush=True)\n"
            + gate_snippet
            + script_body
            + "\n",
            encoding="utf-8",
        )
        agy.chmod(0o755)
        self.env["DELEGATE_AGY_BIN"] = str(agy)
        return log_file

    def _install_fake_codex(self, reply_text: str = "codex fictional ok") -> Path:
        log_file = self.work / "codex-calls.jsonl"
        if log_file.exists():
            log_file.unlink()
        codex = self.work / "bin" / "codex"
        codex.parent.mkdir(parents=True, exist_ok=True)
        codex.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "argv = sys.argv[1:]\n"
            "if argv == ['--version']:\n"
            "    print('codex-cli 0.177.3')\n"
            "    sys.exit(0)\n"
            "model = ''\n"
            "for i, a in enumerate(argv):\n"
            "    if a in ('-m', '--model') and i + 1 < len(argv):\n"
            "        model = argv[i + 1]\n"
            "stdin_text = sys.stdin.read()\n"
            "is_reviewer = ('独立只读审查员' in stdin_text or '增量 diff' in stdin_text)\n"
            f"log_path = Path({str(log_file)!r})\n"
            "calls = log_path.read_text().splitlines() if log_path.exists() else []\n"
            "call_idx = len(calls) + 1\n"
            "with log_path.open('a', encoding='utf-8') as f:\n"
            "    f.write(json.dumps({'idx': call_idx, 'model': model, 'argv': argv, 'is_reviewer': is_reviewer}) + '\\n')\n"
            f"text = {reply_text!r}\n"
            "print(json.dumps({'type': 'thread.started', 'thread_id': f'th-acme-{call_idx}'}), flush=True)\n"
            "print(json.dumps({'type': 'turn.started'}), flush=True)\n"
            "print(json.dumps({'type': 'item.completed', 'item': {'id': 'item_1', 'type': 'agent_message', 'text': text}}), flush=True)\n"
            "print(json.dumps({'type': 'turn.completed', 'usage': {'input_tokens': 1000, 'cached_input_tokens': 200, 'output_tokens': 180}}), flush=True)\n",
            encoding="utf-8",
        )
        codex.chmod(0o755)
        self.env["DELEGATE_CODEX_BIN"] = str(codex)
        return log_file

    def _read_jsonl(self, path: Path) -> list[dict]:
        if not path.exists():
            return []
        return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]

    def _find_run_dir(self, name: str) -> Path:
        runs_dir = Path(self.env["DELEGATE_RUNS"])
        matches = [p for p in runs_dir.iterdir() if p.is_dir() and name in p.name]
        self.assertEqual(len(matches), 1, f"expected 1 run matching {name}, found {matches}")
        return matches[0]

    def _seed_two_agy_accounts_and_quota(self, alpha_gem, beta_gem, alpha_claude, beta_claude):
        vault_dir = self.fake_home / ".gemini/agy-swap"
        vault_dir.mkdir(parents=True, exist_ok=True)
        vault = {
            "account:alpha@example.test": acct_fixtures._b64_vault_entry("alpha@example.test", "AT-ALPHA", "RT-ALPHA"),
            "account:beta@example.test": acct_fixtures._b64_vault_entry("beta@example.test", "AT-BETA", "RT-BETA"),
        }
        (vault_dir / "vault.json").write_text(json.dumps(vault), encoding="utf-8")
        (vault_dir / "accounts.json").write_text(
            json.dumps({"alpha@example.test": {"name": "Alpha"}, "beta@example.test": {"name": "Beta"}}),
            encoding="utf-8",
        )
        acct_fixtures._write_live_creds(self.fake_home, "alpha@example.test", "AT-ALPHA", "RT-ALPHA")
        imp = self.cli("agy", "account", "import-agy-swap", "--json", human=True)
        self.assertEqual(imp.returncode, 0, imp.stderr)
        use = self.cli("agy", "account", "use", "auto", "--json", human=True)
        self.assertEqual(use.returncode, 0, use.stderr)

        now = int(time.time())
        now_iso = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now))
        quota_path = Path(self.env["XDG_STATE_HOME"]) / "delegate/agy-quota.json"
        quota_path.parent.mkdir(parents=True, exist_ok=True)
        quota_path.write_text(
            json.dumps(
                {
                    "schemaVersion": 1,
                    "updatedAt": now_iso,
                    "updatedEpoch": now,
                    "accounts": {
                        "alpha": {
                            "ok": True,
                            "fetchedAt": now_iso,
                            "fetchedEpoch": now,
                            "entries": [
                                {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": alpha_gem[0], "resetAt": "2099-01-01T00:00:00Z"},
                                {"pool": "Gemini Models", "window": "weekly", "remainingPct": alpha_gem[1], "resetAt": "2099-01-07T00:00:00Z"},
                                {"pool": "Claude and GPT models", "window": "fiveHour", "remainingPct": alpha_claude[0], "resetAt": "2099-01-01T00:00:00Z"},
                                {"pool": "Claude and GPT models", "window": "weekly", "remainingPct": alpha_claude[1], "resetAt": "2099-01-07T00:00:00Z"},
                            ],
                        },
                        "beta": {
                            "ok": True,
                            "fetchedAt": now_iso,
                            "fetchedEpoch": now,
                            "entries": [
                                {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": beta_gem[0], "resetAt": "2099-01-01T00:00:00Z"},
                                {"pool": "Gemini Models", "window": "weekly", "remainingPct": beta_gem[1], "resetAt": "2099-01-07T00:00:00Z"},
                                {"pool": "Claude and GPT models", "window": "fiveHour", "remainingPct": beta_claude[0], "resetAt": "2099-01-01T00:00:00Z"},
                                {"pool": "Claude and GPT models", "window": "weekly", "remainingPct": beta_claude[1], "resetAt": "2099-01-07T00:00:00Z"},
                            ],
                        },
                    },
                }
            ),
            encoding="utf-8",
        )

    # ------------------------------------------------------------------
    # 1. Standard dispatch + `rway route explain --json`
    # ------------------------------------------------------------------
    def test_1_standard_dispatch_and_route_explain_with_fictional_models(self):
        self._write_config()
        self._install_fake_pi_fictional()
        self._install_fake_agy("emit_ok('agy fictional ok')")
        self._install_fake_codex("codex fictional ok")
        repo = self.repo({"src/app.txt": "hello\n", ".delegate.json": json.dumps({"scoutFirst": False})})

        cases = [
            (["--class", "build"], "builder-v1", "agy/acme-polaris-1", "implement"),
            (["--class", "hard"], "arch-lead", "codex/acme-orion-9", "deep-solve"),
            (["--class", "design"], "arch-lead", "codex/acme-orion-9", "architecture"),
            (["--tier", "scout"], "scout-alpha", "pi/acme-zephyr-lite", None),
        ]
        for idx, (flags, want_alias, want_model, want_role) in enumerate(cases, 1):
            exp = self.cli("route", "explain", *flags, "--json", cwd=repo, human=True)
            self.assertEqual(exp.returncode, 0, f"{flags}: {exp.stderr}")
            data = json.loads(exp.stdout)
            self.assertTrue(data["ok"], data)
            self.assertEqual(data["alias"], want_alias)
            self.assertEqual(data["modelId"], want_model)
            self.assertEqual(data.get("matchedRole"), want_role)

            run_name = f"std-dispatch-{idx}"
            st = self.outcome(
                self.cli("run", "--read-only", "--workdir", str(repo), "--name", run_name, *flags, f"probe {idx}")
            )
            meta = json.loads((Path(st["dir"]) / "meta.json").read_text(encoding="utf-8"))
            self.assertEqual(meta["modelName"], want_alias)
            self.assertEqual(meta["model"], want_model)
            self.assertEqual(meta["routeDecision"]["alias"], want_alias)
            self.assertEqual(meta["routeDecision"]["modelId"], want_model)

    # ------------------------------------------------------------------
    # 2. High-risk review escalation (`critical-review` role)
    # ------------------------------------------------------------------
    def test_2_high_risk_review_selects_auto_escalate_fictional_and_rejects_locked(self):
        self._write_config()
        self._install_fake_agy(
            "if is_reviewer:\n"
            "    emit_ok('PASS\\nstandard reviewer should not handle high-risk\\n')\n"
            "else:\n"
            "    Path('src/critical.rs').parent.mkdir(parents=True, exist_ok=True)\n"
            "    Path('src/critical.rs').write_text('pub fn critical() -> i32 { 42 }\\n')\n"
            "    emit_ok('updated critical file')\n"
        )
        codex_log = self._install_fake_codex("PASS\n高危审查通过\n\n## 主控重点看\n无\n")
        repo = self.repo(
            {
                "src/critical.rs": "pub fn critical() -> i32 { 1 }\n",
                ".delegate.json": json.dumps(
                    {
                        "accept": "true",
                        "review": True,
                        "scoutFirst": False,
                        "controllerReviewPaths": ["src/critical.rs"],
                    }
                ),
            }
        )

        res = self.cli("run", "--name", "fictional-high-risk", "--workdir", str(repo), "--worktree", "修改高危路径")
        self.assertEqual(res.returncode, 0, res.stderr)

        codex_calls = [c for c in self._read_jsonl(codex_log) if c["is_reviewer"]]
        self.assertEqual(len(codex_calls), 1, codex_calls)
        self.assertEqual(codex_calls[0]["model"], "acme-orion-9")
        self.assertNotIn("acme-titan-x", json.dumps(codex_calls))

        run_dir = self._find_run_dir("fictional-high-risk")
        rev_doc = json.loads((run_dir / "review.json").read_text(encoding="utf-8"))
        # `controllerReviewPaths` upgrades PASS to NEEDS_CONTROLLER after high-risk review completes.
        self.assertEqual(rev_doc["verdict"], "NEEDS_CONTROLLER")
        self.assertFalse(rev_doc.get("pausedHighRisk", False), rev_doc)
        self.assertEqual(rev_doc["riskLevel"], "high")
        self.assertEqual(rev_doc["model"], "codex/acme-orion-9")

    # ------------------------------------------------------------------
    # 3. Rework escalation (`rework-escalate` role, excludes current alias)
    # ------------------------------------------------------------------
    def test_3_rework_escalation_switches_from_builder_v1_to_builder_v2_excluding_current(self):
        self._write_config()
        # Author round 1 runs on builder-v1 (acme-polaris-1) and writes a >50 line diff so reviewer runs.
        # Reviewer round 1 returns REWORK -> supervise resolves `review.reworkModel` (`rework-escalate`),
        # excludes currently-used `builder-v1`, rejects `expensive-locked` (`autoEscalate: false`),
        # and escalates author round 2 to `builder-v2` (acme-polaris-2, high).
        # Reviewer round 2 returns PASS.
        agy_log = self._install_fake_agy(
            "if is_reviewer:\n"
            "    rev_count = sum(1 for l in log_path.read_text().splitlines() if json.loads(l)['is_reviewer'])\n"
            "    if rev_count == 1:\n"
            "        emit_ok('REWORK\\n请补全错误处理后再提交\\n')\n"
            "    else:\n"
            "        emit_ok('PASS\\n返工修复确认通过\\n\\n## 主控重点看\\n无\\n')\n"
            "else:\n"
            "    auth_count = sum(1 for l in log_path.read_text().splitlines() if not json.loads(l)['is_reviewer'])\n"
            "    lines = [f'pub fn f_{i}() -> i32 {{ {auth_count * 100 + i} }}' for i in range(60)]\n"
            "    Path('src/rework_target.rs').parent.mkdir(parents=True, exist_ok=True)\n"
            "    Path('src/rework_target.rs').write_text('\\n'.join(lines) + '\\n')\n"
            "    emit_ok(f'author round {auth_count} done')\n"
        )
        codex_log = self._install_fake_codex("should not be called")
        repo = self.repo(
            {
                "src/rework_target.rs": "// initial\n",
                ".delegate.json": json.dumps({"accept": "true", "review": True, "scoutFirst": False}),
            }
        )

        res = self.cli(
            "run",
            "--name",
            "fictional-rework",
            "--class",
            "build",
            "--workdir",
            str(repo),
            "--worktree",
            "实现功能并经返工升档",
        )
        self.assertEqual(res.returncode, 0, res.stderr)

        calls = self._read_jsonl(agy_log)
        author_calls = [c for c in calls if not c["is_reviewer"]]
        self.assertEqual(len(author_calls), 2, calls)
        self.assertEqual(author_calls[0]["model"], "acme-polaris-1")
        self.assertEqual(author_calls[1]["model"], "acme-polaris-2")
        self.assertEqual(author_calls[1]["effort"], "high")
        # `expensive-locked` (codex/acme-titan-x, autoEscalate: false) must never be called
        self.assertEqual(self._read_jsonl(codex_log), [])

        run_dir = self._find_run_dir("fictional-rework")
        rev_doc = json.loads((run_dir / "review.json").read_text(encoding="utf-8"))
        self.assertEqual(rev_doc["verdict"], "PASS")

    # ------------------------------------------------------------------
    # 4. Explicit `quotaPool` autoSwitch vs fail-closed when omitted
    # ------------------------------------------------------------------
    def test_4_explicit_quota_pool_autoswitch_and_unpooled_fail_closed(self):
        self._write_config()
        self._install_fake_agy("emit_ok('unused')")
        self._seed_two_agy_accounts_and_quota(
            alpha_gem=(15.0, 70.0),
            beta_gem=(92.0, 88.0),
            alpha_claude=(90.0, 90.0),
            beta_claude=(10.0, 60.0),
        )

        # Fictional `builder-v2` (`agy/acme-polaris-2`) has zero known model-name stems,
        # but declares `"quotaPool": "gemini"` -> autoSwitch picks `beta`.
        pick_pooled = self.cli("agy", "account", "pick", "--model", "builder-v2", "--json", human=True)
        self.assertEqual(pick_pooled.returncode, 0, pick_pooled.stderr)
        doc_pooled = json.loads(pick_pooled.stdout)
        self.assertEqual(doc_pooled["mode"], "auto")
        self.assertEqual(doc_pooled["selected"], "beta")
        self.assertTrue(doc_pooled["wouldSwitch"], doc_pooled)

        # Fictional `unpooled-v1` (`agy/acme-unpooled-9`) omits `quotaPool` -> fail-closed:
        # disables autoSwitch, stays on active `alpha`, and hints `quotaPool` / `config migrate-models`.
        pick_unpooled = self.cli("agy", "account", "pick", "--model", "unpooled-v1", "--json", human=True)
        self.assertEqual(pick_unpooled.returncode, 0, pick_unpooled.stderr)
        doc_unpooled = json.loads(pick_unpooled.stdout)
        self.assertEqual(doc_unpooled["selected"], "alpha")
        self.assertFalse(doc_unpooled["wouldSwitch"], doc_unpooled)
        self.assertIn("quotaPool", doc_unpooled["reason"])

    # ------------------------------------------------------------------
    # 5 & 6. Canary explain -> atomic promote -> rollback + in-flight isolation
    # ------------------------------------------------------------------
    def test_5_and_6_canary_promote_rollback_and_inflight_isolation(self):
        cfg_path = self._write_config()
        raw_before = cfg_path.read_text(encoding="utf-8")
        repo = self.repo({"src/mod.txt": "v1\n", ".delegate.json": json.dumps({"scoutFirst": False})})

        # 5a. Canary comparison via `route explain --class build --candidate builder-v2 --json`
        exp = self.cli("route", "explain", "--class", "build", "--candidate", "builder-v2", "--json", cwd=repo, human=True)
        self.assertEqual(exp.returncode, 0, exp.stderr)
        exp_data = json.loads(exp.stdout)
        self.assertTrue(exp_data["production"]["eligible"], exp_data)
        self.assertTrue(exp_data["candidate"]["eligible"], exp_data)
        comp = exp_data["comparison"]
        self.assertEqual(comp["productionAlias"], "builder-v1")
        self.assertEqual(comp["candidateAlias"], "builder-v2")
        self.assertTrue(comp["candidateEligible"], comp)
        digest_before = exp_data["configDigest"]

        # 5b. Start an in-flight run #1 BEFORE promote (held at gate_file)
        ready_file = self.work / "inflight.ready"
        gate_file = self.work / "inflight.gate"
        self._install_fake_agy("emit_ok('inflight run 1 ok')", gate_file=gate_file, ready_file=ready_file)
        start1 = self.cli(
            "start",
            "--read-only",
            "--class",
            "build",
            "--workdir",
            str(repo),
            "--name",
            "inflight-builder-v1",
            "in-flight task before promote",
        )
        self.assertEqual(start1.returncode, 0, start1.stderr)
        try:
            self.until(ready_file.exists, "in-flight agy process enters gate")

            run1_dir = self._find_run_dir("inflight-builder-v1")
            meta1_path = run1_dir / "meta.json"
            meta1_before = json.loads(meta1_path.read_text(encoding="utf-8"))
            self.assertEqual(meta1_before["modelName"], "builder-v1")
            self.assertEqual(meta1_before["model"], "agy/acme-polaris-1")
            self.assertEqual(meta1_before["routeDecision"]["configDigest"], digest_before)

            # 5c. Atomic promote `implement` -> `builder-v2` while run #1 is still in-flight
            prom = self.cli("route", "promote", "implement", "builder-v2", "--json", human=True)
            self.assertEqual(prom.returncode, 0, prom.stderr)
            prom_data = json.loads(prom.stdout)
            self.assertTrue(prom_data["ok"])
            self.assertTrue(prom_data["changed"])
            self.assertEqual(prom_data["afterCandidates"], ["builder-v2", "builder-v1"])

            # 5d. Switch fake agy to ungated for new run #2 -> immediately picks `builder-v2`
            # (run #1 already spawned and stays gated on gate_file)
            self._install_fake_agy("emit_ok('after promote run 2 ok')")
            st2 = self.outcome(
                self.cli(
                    "run",
                    "--read-only",
                    "--class",
                    "build",
                    "--workdir",
                    str(repo),
                    "--name",
                    "after-promote-v2",
                    "task after promote",
                )
            )
            meta2 = json.loads((Path(st2["dir"]) / "meta.json").read_text(encoding="utf-8"))
            self.assertEqual(meta2["modelName"], "builder-v2")
            self.assertEqual(meta2["model"], "agy/acme-polaris-2")
            self.assertNotEqual(meta2["routeDecision"]["configDigest"], digest_before)

            # 6a. Atomic rollback restores exact original config (`builder-v1`)
            rb = self.cli("route", "rollback", "--json", human=True)
            self.assertEqual(rb.returncode, 0, rb.stderr)
            rb_data = json.loads(rb.stdout)
            self.assertTrue(rb_data["ok"])
            self.assertTrue(rb_data["restored"])
            self.assertEqual(rb_data["restoredDigest"], prom_data["beforeDigest"])
            self.assertEqual(cfg_path.read_text(encoding="utf-8"), raw_before)
        finally:
            gate_file.write_text("go", encoding="utf-8")

        # 6b. Wait for in-flight run #1 to finish; verify its meta.json kept original decision
        wait1 = self.cli("wait", "inflight-builder-v1")
        self.assertEqual(wait1.returncode, 0, wait1.stderr)
        meta1_after = json.loads(meta1_path.read_text(encoding="utf-8"))
        self.assertEqual(meta1_after["modelName"], "builder-v1")
        self.assertEqual(meta1_after["model"], "agy/acme-polaris-1")
        self.assertEqual(meta1_after["routeDecision"], meta1_before["routeDecision"])

        # 6c. New run #3 after rollback immediately routes back to `builder-v1`
        st3 = self.outcome(
            self.cli(
                "run",
                "--read-only",
                "--class",
                "build",
                "--workdir",
                str(repo),
                "--name",
                "after-rollback-v1",
                "task after rollback",
            )
        )
        meta3 = json.loads((Path(st3["dir"]) / "meta.json").read_text(encoding="utf-8"))
        self.assertEqual(meta3["modelName"], "builder-v1")
        self.assertEqual(meta3["model"], "agy/acme-polaris-1")
        self.assertEqual(meta3["routeDecision"]["configDigest"], digest_before)

    # ------------------------------------------------------------------
    # Static regression guard (mirrors scripts/check.sh)
    # ------------------------------------------------------------------
    def test_7_static_regression_guard_no_hardcoded_generation_models(self):
        forbidden = re.compile(
            r"\b(?:neon-med|neon|carbon|hydrogen|astra|gemini-4-neon|gemini-4-carbon|gemini-4-hydrogen|gpt-6\.3-astra)\b",
            re.I,
        )
        cfg_test_mod = re.compile(r"^\s*#\[cfg\(test\)\]\s*\n\s*(?:pub\s+)?mod\s+", re.M)

        doc_targets = [
            "skill/SKILL.md",
            "skill/references/model-routing.md",
            "skill/references/configuration.md",
            "skill/references/worktable.md",
            "evals/rway.md",
        ]
        rust_targets = [
            "crates/rway/src/route.rs",
            "crates/rway/src/route_ops.rs",
            "crates/rway/src/launch.rs",
            "crates/rway/src/review.rs",
            "crates/rway/src/supervise.rs",
            "crates/rway/src/models.rs",
            "crates/rway/src/agy_accounts/pool_eval.rs",
        ]

        hits = []
        for rel in doc_targets:
            for lineno, line in enumerate((REPO_ROOT / rel).read_text(encoding="utf-8").splitlines(), 1):
                m = forbidden.search(line)
                if m:
                    hits.append(f"{rel}:{lineno}: {m.group(0)}")

        for rel in rust_targets:
            src = (REPO_ROOT / rel).read_text(encoding="utf-8")
            mod_match = cfg_test_mod.search(src)
            prod_src = src[: mod_match.start()] if mod_match else src
            for lineno, line in enumerate(prod_src.splitlines(), 1):
                m = forbidden.search(line)
                if m:
                    hits.append(f"{rel}:{lineno}: {m.group(0)}")

        self.assertEqual(hits, [], f"Hardcoded generation model names leaked into docs/runtime: {hits}")


if __name__ == "__main__":
    unittest.main()
