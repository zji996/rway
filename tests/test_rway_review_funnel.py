"""End-to-end tests for W559 Batch 1:
- Zero-risk small diff (<50 net lines, 0 high/0 medium risk, acceptance passed) skips LLM -> direct PASS
- `review.skipSmallZeroRisk: false` toggle re-enables LLM review on small diffs
- High-risk rule hits / controllerReviewPaths auto-escalate reviewer to `neon` (high), never `carbon`
- Pure line count (>=50 / large diff) stays on default `neon-med` and never auto-escalates to `carbon`
- Diffs > 24 KB use P11 indexing (`git diff --stat` + risk hits + line ranges) without raw diff dump
- `history.jsonl` persists optional telemetry fields (`thinking`, `riskLevel`, `diffLines`, `reviewUsage`, `scoutUsage`)
"""
import json
import unittest
from pathlib import Path

import test_delegate as fixtures


class RwayReviewFunnelTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome
    repo = fixtures.DelegateTests.repo

    def state_dir(self) -> Path:
        return Path(self.env["XDG_STATE_HOME"]) / "delegate"

    def write_user_config(self, doc: dict) -> None:
        cfg_dir = Path(self.env["XDG_CONFIG_HOME"]) / "delegate"
        cfg_dir.mkdir(parents=True, exist_ok=True)
        (cfg_dir / "config.json").write_text(json.dumps(doc))
        for k in (
            "DELEGATE_SCOUT_MODEL",
            "DELEGATE_REVIEW_MODEL",
            "DELEGATE_WRITE_MODEL",
            "DELEGATE_THINKING",
            "RWAY_SCOUT_MODEL",
            "RWAY_REVIEW_MODEL",
            "RWAY_WRITE_MODEL",
            "RWAY_THINKING",
        ):
            self.env.pop(k, None)

    def install_scripted_agy(self, script_body: str, review_cfg: dict | None = None) -> Path:
        log_file = self.work / "agy-calls.jsonl"
        if log_file.exists():
            log_file.unlink()
        agy = self.work / "bin" / "agy"
        agy.parent.mkdir(parents=True, exist_ok=True)
        agy.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "argv = sys.argv[1:]\n"
            "if '--version' in argv:\n"
            "    print('1.5.20')\n"
            "    sys.exit(0)\n"
            "if argv == ['models']:\n"
            "    print('gemini-4-neon-medium  Gemini 4 Neon (Medium)')\n"
            "    print('gemini-4-neon-high    Gemini 4 Neon (High)')\n"
            "    print('gemini-4-carbon-medium Gemini 4 Carbon (Medium)')\n"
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
            "with log_path.open('a') as f:\n"
            "    f.write(json.dumps({'idx': call_idx, 'model': model, 'effort': effort, 'is_reviewer': is_reviewer, 'content': content}) + '\\n')\n"
            "conv_id = conv_in or f'conv-{model}-{call_idx}'\n"
            "def emit_ok(text, usage=None):\n"
            "    u = usage or {'input_tokens': 1200, 'output_tokens': 250, 'cache_read_tokens': 500}\n"
            "    print(json.dumps({'event':'init','conversation_id':conv_id}), flush=True)\n"
            "    print(json.dumps({'event':'step_update','step_update':{'step_index':1,'step_type':'agent_response','state':'DONE','text_delta':text}}), flush=True)\n"
            "    print(json.dumps({'event':'result','result':{'conversation_id':conv_id,'status':'SUCCESS','response':text,'usage':u}}), flush=True)\n"
            + script_body
            + "\n"
        )
        agy.chmod(0o755)
        self.env["PATH"] = f"{agy.parent}:{self.env.get('PATH', '')}"
        cfg = {
            "models": {
                "neon": {"model": "agy/gemini-4-neon", "thinking": "high", "cost": "main", "autoEscalate": True},
                "neon-med": {"model": "agy/gemini-4-neon", "thinking": "medium", "cost": "main"},
                "carbon": {"model": "agy/gemini-4-carbon", "thinking": "medium", "cost": "high", "autoEscalate": False},
            },
            "roles": {
                "critical-review": {
                    "candidates": ["carbon", "neon"],
                    "maxCost": "main",
                },
            },
            "thinking": "medium",
            "tiers": {
                "scout": "neon-med",
                "review": "neon-med",
                "write": "neon-med",
            },
            "review": review_cfg
            if review_cfg is not None
            else {
                "enabled": True,
                "model": "neon-med",
                "thinking": "medium",
                "highRiskModel": {"role": "critical-review"},
            },
        }
        self.write_user_config(cfg)
        return log_file

    def read_calls(self, log_file: Path) -> list[dict]:
        if not log_file.exists():
            return []
        return [json.loads(line) for line in log_file.read_text().splitlines() if line.strip()]

    def find_run_dir(self, name_substr: str) -> Path:
        runs_root = Path(self.env["DELEGATE_RUNS"])
        matches = [p for p in runs_root.iterdir() if p.is_dir() and name_substr in p.name]
        self.assertEqual(len(matches), 1, f"expected 1 run matching {name_substr}, got {matches}")
        return matches[0]

    def read_history_entries(self) -> list[dict]:
        hist_root = self.state_dir() / "history"
        if not hist_root.exists():
            return []
        out = []
        for f in hist_root.rglob("history.jsonl"):
            for line in f.read_text(encoding="utf-8").splitlines():
                if line.strip():
                    out.append(json.loads(line))
        return out

    def test_small_zero_risk_diff_skips_llm_and_records_reason_and_history(self):
        script = (
            "if is_reviewer:\n"
            "    emit_ok('PASS\\n不应该被调用\\n')\n"
            "else:\n"
            "    Path('notes.txt').write_text('hello\\nworld\\n')\n"
            "    emit_ok('已更新 notes.txt')\n"
        )
        log_file = self.install_scripted_agy(script)
        repo = self.repo(
            {
                "notes.txt": "hello\n",
                ".delegate.json": json.dumps({"accept": "true", "review": True, "scoutFirst": False}),
            }
        )
        res = self.cli("run", "--name", "small-zero-risk", "--workdir", str(repo), "--worktree", "小改 notes")
        self.assertEqual(res.returncode, 0, res.stderr)

        calls = self.read_calls(log_file)
        rev_calls = [c for c in calls if c["is_reviewer"]]
        self.assertEqual(rev_calls, [], f"expected zero LLM reviewer calls, got {rev_calls}")

        run_dir = self.find_run_dir("small-zero-risk")
        self.assertFalse(
            (run_dir / "review" / "round-1").exists(),
            "zero-LLM skip should not leave an empty review/round-1 directory",
        )
        rev_doc = json.loads((run_dir / "review.json").read_text(encoding="utf-8"))
        self.assertEqual(rev_doc["verdict"], "PASS")
        self.assertEqual(rev_doc["scope"], "small_zero_risk_skip")
        self.assertTrue(rev_doc["smallZeroRiskSkip"])
        self.assertIn("零 LLM", rev_doc["skipReason"])
        self.assertEqual(rev_doc["riskLevel"], "none")

        card = self.cli("card", "small-zero-risk", cwd=repo)
        self.assertEqual(card.returncode, 0, card.stderr)
        self.assertIn("小改零风险免审", card.stdout)

        # Verify history.jsonl captured thinking, riskLevel, diffLines
        fin = [e for e in self.read_history_entries() if e.get("event") == "finish" and e.get("name") == "small-zero-risk"]
        self.assertEqual(len(fin), 1, fin)
        self.assertEqual(fin[0].get("thinking"), "medium")
        self.assertEqual(fin[0].get("riskLevel"), "none")
        self.assertEqual(fin[0].get("diffLines"), 1)

    def test_high_risk_escalates_to_neon_high_and_large_diff_uses_24kb_index_never_carbon(self):
        script = (
            "if is_reviewer:\n"
            "    emit_ok('PASS\\n已按索引核查完毕\\n\\n## 主控重点看\\n无\\n', {'input_tokens': 3300, 'output_tokens': 410, 'cache_read_tokens': 900})\n"
            "else:\n"
            "    lines = ['// generated payload line ' + str(i) + ' ' + ('x' * 70) for i in range(420)]\n"
            "    Path('src/big.rs').parent.mkdir(parents=True, exist_ok=True)\n"
            "    Path('src/big.rs').write_text('\\n'.join(lines) + '\\n')\n"
            "    emit_ok('写入大改动')\n"
        )
        log_file = self.install_scripted_agy(script)
        repo = self.repo(
            {
                "src/big.rs": "// initial\n",
                ".delegate.json": json.dumps(
                    {
                        "accept": "true",
                        "review": True,
                        "scoutFirst": False,
                        "controllerReviewPaths": ["src/big.rs"],
                    }
                ),
            }
        )
        res = self.cli("run", "--name", "big-high-risk", "--workdir", str(repo), "--worktree", "修改关键路径大文件")
        self.assertEqual(res.returncode, 0, res.stderr)

        rev_calls = [c for c in self.read_calls(log_file) if c["is_reviewer"]]
        self.assertEqual(len(rev_calls), 1, rev_calls)
        rev = rev_calls[0]
        # Escalated to neon(high), NEVER carbon!
        self.assertEqual(rev["model"], "gemini-4-neon")
        self.assertEqual(rev["effort"], "high")
        self.assertNotIn("carbon", rev["model"])
        # >24 KB diff is indexed, NOT dumped as raw ```diff
        self.assertNotIn("```diff", rev["content"])
        self.assertIn("24 KB", rev["content"])
        self.assertIn("src/big.rs", rev["content"])
        self.assertIn("L1-", rev["content"])

        fin = [e for e in self.read_history_entries() if e.get("event") == "finish" and e.get("name") == "big-high-risk"]
        self.assertEqual(len(fin), 1, fin)
        self.assertEqual(fin[0].get("riskLevel"), "high")
        self.assertGreater(fin[0].get("diffLines", 0), 400)
        self.assertEqual(fin[0].get("reviewUsage", {}).get("input"), 3300)

    def test_high_risk_fails_closed_without_high_risk_model_never_guesses_neon(self):
        script = (
            "if is_reviewer:\n"
            "    emit_ok('PASS\\n不应该被调用\\n')\n"
            "else:\n"
            "    Path('src/critical.rs').parent.mkdir(parents=True, exist_ok=True)\n"
            "    Path('src/critical.rs').write_text('pub fn critical() -> i32 { 2 }\\n')\n"
            "    emit_ok('修改关键路径')\n"
        )
        # Explicitly omit `highRiskModel` even though `models.neon` exists in user config.
        log_file = self.install_scripted_agy(
            script,
            review_cfg={"enabled": True, "model": "neon-med", "thinking": "medium"},
        )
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
        res = self.cli("run", "--name", "hr-fail-closed", "--workdir", str(repo), "--worktree", "修改关键路径")
        self.assertEqual(res.returncode, 0, res.stderr)

        rev_calls = [c for c in self.read_calls(log_file) if c["is_reviewer"]]
        self.assertEqual(rev_calls, [], f"fail-closed high-risk pause must not invoke reviewer LLM: {rev_calls}")

        run_dir = self.find_run_dir("hr-fail-closed")
        rev_doc = json.loads((run_dir / "review.json").read_text(encoding="utf-8"))
        self.assertEqual(rev_doc["verdict"], "NEEDS_CONTROLLER")
        self.assertTrue(rev_doc["pausedHighRisk"])
        self.assertEqual(rev_doc["upgradedBy"], "highRiskModelUnavailable")
        self.assertEqual(rev_doc["highRiskErrorCode"], "high_risk_model_not_configured")
        self.assertIn("review.highRiskModel", rev_doc["error"])


if __name__ == "__main__":
    unittest.main()
