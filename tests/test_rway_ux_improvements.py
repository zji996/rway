import json
import shutil
import sys
import unittest
from pathlib import Path

import test_delegate as fixtures


class RwayUxImprovementsTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp
    fake_pi = fixtures.DelegateTests.fake_pi
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome
    repo = fixtures.DelegateTests.repo

    def install_scripted_pi(self, script_body: str) -> Path:
        log_file = self.work / "scripted-pi-ux.jsonl"
        self.env["SCRIPTED_PI_LOG"] = str(log_file)
        pi = self.bin / "pi"
        pi.write_text(
            f"#!{sys.executable}\n"
            "import json, os, sys, time\n"
            "from pathlib import Path\n"
            "args = sys.argv[1:]\n"
            "if args == ['--version']:\n"
            "    print('fake-pi 1.0')\n"
            "    sys.exit(0)\n"
            "if len(args) >= 2 and args[1] == '--list-models':\n"
            "    print('provider model context max-out thinking images')\n"
            "    print('p m 1M 1K yes yes')\n"
            "    print('p review-m 1M 1K yes yes')\n"
            "    print('p write-m 1M 1K yes yes')\n"
            "    sys.exit(0)\n"
            "stdin_text = sys.stdin.read()\n"
            "sdir = ''\n"
            "sid = ''\n"
            "for i, a in enumerate(args):\n"
            "    if a == '--session-dir' and i + 1 < len(args): sdir = args[i + 1]\n"
            "    elif a == '--session-id' and i + 1 < len(args): sid = args[i + 1]\n"
            "if sdir:\n"
            "    Path(sdir).mkdir(parents=True, exist_ok=True)\n"
            "    (Path(sdir) / f't_{sid or os.getpid()}.jsonl').write_text('{}\\n')\n"
            "log_path = Path(os.environ['SCRIPTED_PI_LOG'])\n"
            "prev = log_path.read_text().splitlines() if log_path.is_file() else []\n"
            "call_idx = len(prev) + 1\n"
            "with log_path.open('a') as fh:\n"
            "    fh.write(json.dumps({'call': call_idx, 'args': args, 'stdin': stdin_text}, ensure_ascii=False) + '\\n')\n"
            "def emit_answer(text):\n"
            "    print(json.dumps({'type': 'message_end', 'message': {'role': 'assistant', 'stopReason': 'stop', 'model': 'p/m', 'usage': {'input': 10, 'output': 5, 'cacheRead': 0}, 'content': [{'type': 'text', 'text': text}]}}), flush=True)\n"
            "    print(json.dumps({'type': 'agent_settled'}), flush=True)\n"
            + script_body
            + "\n",
            encoding="utf-8",
        )
        pi.chmod(0o755)
        self.env["PATH"] = f"{pi.parent}:{self.env.get('PATH', '')}"
        return log_file

    def test_reaccept_new_cmd_restores_delivered_card_work_and_apply(self):
        repo = self.repo({"a.txt": "old\n"})
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED], pre="echo fixed > a.txt")
        failed = self.cli(
            "run",
            "--worktree",
            "--workdir",
            repo,
            "--card",
            "修复验收命令重跑",
            "--accept",
            "false",
            "修改 a.txt",
        )
        state = self.outcome(failed)
        self.assertEqual(state["state"], "rejected")
        self.assertFalse(state["accept"]["ok"])
        run_id = state["run"]
        run_dir = Path(state["dir"])
        wt_dir = Path(state["worktree"])
        self.assertTrue(wt_dir.is_dir())

        res = self.cli("reaccept", "--json", run_id, "grep -q fixed a.txt", cwd=repo)
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        out = json.loads(res.stdout)
        self.assertTrue(out["ok"])
        self.assertEqual(out["state"], "delivered")
        self.assertTrue(out["accept"]["ok"])

        summary = json.loads((run_dir / "summary.json").read_text())
        self.assertEqual(summary["state"], "delivered")
        self.assertTrue(summary["accept"]["ok"])
        card = json.loads((run_dir / "card.json").read_text())
        self.assertEqual(card["state"], "delivered")

        # Linked work item is present and apply now succeeds cleanly without --force.
        meta = json.loads((run_dir / "meta.json").read_text())
        self.assertTrue(meta.get("workId"))
        applied = self.cli("apply", "--json", run_id, cwd=repo)
        self.assertEqual(applied.returncode, 0, applied.stderr + applied.stdout)
        self.assertEqual((repo / "a.txt").read_text(), "fixed\n")

    def test_reaccept_without_cmd_reuses_original_accept(self):
        repo = self.repo({"a.txt": "old\n"})
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED], pre="echo fixed > a.txt")
        failed = self.cli(
            "run",
            "--worktree",
            "--workdir",
            repo,
            "--accept",
            "test -f ok.flag",
            "修改 a.txt",
        )
        state = self.outcome(failed)
        self.assertEqual(state["state"], "rejected")
        wt_dir = Path(state["worktree"])
        (wt_dir / "ok.flag").write_text("ok\n")

        res = self.cli("reaccept", state["run"], cwd=repo, human=True)
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        self.assertIn(f"REACCEPT OK {state['run']}", res.stdout)
        summary = json.loads((Path(state["dir"]) / "summary.json").read_text())
        self.assertEqual(summary["state"], "delivered")

    def test_reaccept_rejects_cleaned_worktree_and_non_rejected_runs(self):
        repo = self.repo({"a.txt": "old\n"})
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED], pre="echo fixed > a.txt")
        ok_run = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "task ok")
        )
        self.assertEqual(ok_run["state"], "delivered")
        bad_state = self.cli("reaccept", ok_run["run"], "true", cwd=repo, human=True)
        self.assertNotEqual(bad_state.returncode, 0)
        self.assertIn("rejected", bad_state.stderr.lower())

        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED], pre="echo fixed2 > a.txt")
        rej_run = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--accept", "false", "task rej")
        )
        self.assertEqual(rej_run["state"], "rejected")
        shutil.rmtree(rej_run["worktree"])
        missing_wt = self.cli("reaccept", rej_run["run"], "true", cwd=repo, human=True)
        self.assertNotEqual(missing_wt.returncode, 0)
        self.assertIn("worktree", missing_wt.stderr.lower())

    def test_reaccept_resumes_auto_review_funnel(self):
        repo = self.repo(
            {
                "a.txt": "old\n",
                ".delegate.json": json.dumps(
                    {"review": {"enabled": True, "skipSmallZeroRisk": True}}
                ),
            }
        )
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED], pre="echo small > a.txt")
        rej = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--accept", "false", "small edit")
        )
        self.assertEqual(rej["state"], "rejected")

        res = self.cli("reaccept", "--json", rej["run"], "grep -q small a.txt", cwd=repo)
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        out = json.loads(res.stdout)
        self.assertTrue(out["ok"])
        self.assertEqual(out["state"], "delivered")
        self.assertEqual(out.get("review", {}).get("verdict"), "PASS")

    def test_reaccept_blocks_protect_violation_and_read_only_violation(self):
        repo = self.repo(
            {
                "a.txt": "old\n",
                "secret.txt": "keep\n",
            }
        )
        self.fake_pi(
            [fixtures.answer("done"), fixtures.SETTLED],
            pre="echo changed > secret.txt && echo ok > a.txt",
        )
        rej = self.outcome(
            self.cli(
                "run",
                "--worktree",
                "--workdir",
                repo,
                "--protect",
                "secret.txt",
                "--accept",
                "false",
                "touch secret",
            )
        )
        self.assertEqual(rej["state"], "rejected")
        run_dir = Path(rej["dir"])
        summary = json.loads((run_dir / "summary.json").read_text())
        self.assertEqual(summary.get("protectViolation"), ["secret.txt"], summary)

        # Even if summary.json also has accept.ok == false, protectViolation must still block reaccept.
        summary["accept"] = {"ok": False, "error": "exit 1"}
        (run_dir / "summary.json").write_text(json.dumps(summary))
        blocked = self.cli("reaccept", rej["run"], "true", cwd=repo, human=True)
        self.assertNotEqual(blocked.returncode, 0)
        self.assertIn("non-acceptance", blocked.stderr.lower())

        # Similarly, readOnlyViolation must block reaccept even when accept.ok == false.
        summary.pop("protectViolation", None)
        summary["readOnlyViolation"] = ["a.txt"]
        (run_dir / "summary.json").write_text(json.dumps(summary))
        blocked_ro = self.cli("reaccept", rej["run"], "true", cwd=repo, human=True)
        self.assertNotEqual(blocked_ro.returncode, 0)
        self.assertIn("non-acceptance", blocked_ro.stderr.lower())

    def test_reaccept_cleans_stale_review_dir_and_runs_real_reviewer_after_cancel(self):
        repo = self.repo(
            {
                "a.txt": "old\n",
                ".delegate.json": json.dumps(
                    {
                        "review": {
                            "enabled": True,
                            "tier": "review",
                            "skipSmallZeroRisk": False,
                        }
                    }
                ),
            }
        )
        # Author writes fixed; first reviewer call (running in parallel with slow accept)
        # logs a sentinel to stderr and sleeps until cancelled; second reviewer call (under reaccept) PASSes.
        rev_counter = self.work / "reviewer-calls.txt"
        self.env["REV_COUNTER"] = str(rev_counter)
        self.install_scripted_pi(
            "import subprocess\n"
            "is_reviewer = ('PASS' in stdin_text and 'REWORK' in stdin_text)\n"
            "if not is_reviewer:\n"
            "    Path('a.txt').write_text('fixed\\n')\n"
            "    subprocess.run(['git', 'add', 'a.txt'], check=True)\n"
            "    subprocess.run(['git', 'commit', '-m', 'fix a.txt'], check=True)\n"
            "    emit_answer('updated a.txt')\n"
            "else:\n"
            "    cnt_path = Path(os.environ['REV_COUNTER'])\n"
            "    n = int(cnt_path.read_text().strip()) + 1 if cnt_path.is_file() else 1\n"
            "    cnt_path.write_text(str(n))\n"
            "    if n == 1 and os.environ.get('REACCEPT_PHASE') != '1':\n"
            "        sys.stderr.write('STALE_CANCELLED_REVIEWER_STDERR_SENTINEL\\n')\n"
            "        sys.stderr.flush()\n"
            "        time.sleep(5)\n"
            "        emit_answer('NEEDS_CONTROLLER\\nshould have been cancelled')\n"
            "    else:\n"
            "        emit_answer('PASS\\nreal reviewer passed after reaccept\\n\\n## 主控重点看\\n无')\n"
        )
        # Accept command sleeps briefly so the parallel reviewer starts and logs the sentinel,
        # then fails and cancels the reviewer.
        rej = self.outcome(
            self.cli(
                "run",
                "--worktree",
                "--workdir",
                repo,
                "--accept",
                "sleep 0.4 && false",
                "update a.txt",
            )
        )
        self.assertEqual(rej["state"], "rejected", rej)
        self.assertFalse(rej["accept"]["ok"])
        run_dir = Path(rej["dir"])
        # Ensure stale artifacts exist in review/round-1/ before reaccept (plant a marker if timing varied).
        stale_round1 = run_dir / "review" / "round-1"
        stale_round1.mkdir(parents=True, exist_ok=True)
        stale_marker = stale_round1 / "stale-cancelled.marker"
        stale_marker.write_text("stale\n")
        with (stale_round1 / "stderr.log").open("a") as fh:
            fh.write("STALE_CANCELLED_REVIEWER_STDERR_SENTINEL\n")

        self.env["REACCEPT_PHASE"] = "1"
        res = self.cli("reaccept", "--json", rej["run"], "grep -q fixed a.txt", cwd=repo)
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        out = json.loads(res.stdout)
        self.assertTrue(out["ok"], out)
        self.assertEqual(out["state"], "delivered")
        self.assertEqual(out.get("review", {}).get("verdict"), "PASS", out)

        # Stale review/round-1 artifacts must have been wiped before re-running review.
        self.assertFalse(stale_marker.exists(), "old review/ directory was not cleaned before reaccept")
        round1_stderr = (run_dir / "review" / "round-1" / "stderr.log").read_text(encoding="utf-8")
        self.assertNotIn("STALE_CANCELLED_REVIEWER_STDERR_SENTINEL", round1_stderr)

        # changes.json must have finalEntries & worktreeHead populated, and summary.json stays aligned.
        changes_doc = json.loads((run_dir / "changes.json").read_text())
        self.assertIn("finalEntries", changes_doc, changes_doc)
        self.assertTrue(changes_doc.get("worktreeHead"), changes_doc)
        summary = json.loads((run_dir / "summary.json").read_text())
        self.assertIsInstance(summary.get("changes"), dict)
        self.assertIn("elapsedSeconds", summary)
        self.assertGreaterEqual(summary.get("turns", 0), 1)
        self.assertTrue(summary.get("model"))
        self.assertIsInstance(summary.get("tokens"), dict)
        self.assertIsInstance(summary.get("usage"), dict)

    def test_reaccept_auto_rework_preserves_summary_stats_and_final_entries(self):
        repo = self.repo(
            {
                "a.txt": "old\n",
                ".delegate.json": json.dumps(
                    {
                        "review": {
                            "enabled": True,
                            "tier": "review",
                            "skipSmallZeroRisk": False,
                        }
                    }
                ),
            }
        )
        # Initial author writes v1; under `reaccept`, reviewer round 1 requests REWORK,
        # author reworks to v2 (and commits), and reviewer round 2 PASSes.
        self.install_scripted_pi(
            "import subprocess\n"
            "is_reviewer = ('PASS' in stdin_text and 'REWORK' in stdin_text)\n"
            "if not is_reviewer:\n"
            "    if os.environ.get('REACCEPT_REWORK_PHASE') != '1':\n"
            "        Path('a.txt').write_text('v1\\n')\n"
            "        emit_answer('wrote v1')\n"
            "    else:\n"
            "        Path('a.txt').write_text('v2\\n')\n"
            "        subprocess.run(['git', 'add', 'a.txt'], check=True)\n"
            "        subprocess.run(['git', 'commit', '-m', 'rework to v2'], check=True)\n"
            "        emit_answer('updated a.txt to v2')\n"
            "else:\n"
            "    if 'v2' in Path('a.txt').read_text():\n"
            "        emit_answer('PASS\\nv2 looks good\\n\\n## 主控重点看\\n无')\n"
            "    else:\n"
            "        emit_answer('REWORK\\nplease update a.txt to v2')\n"
        )
        rej = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--accept", "false", "write version")
        )
        self.assertEqual(rej["state"], "rejected", rej)
        run_dir = Path(rej["dir"])
        wt_dir = Path(rej["worktree"])
        self.assertEqual((wt_dir / "a.txt").read_text(), "v1\n")
        before_sum = json.loads((run_dir / "summary.json").read_text())
        self.assertIn("elapsedSeconds", before_sum)
        before_turns = before_sum.get("turns", 0)
        self.assertGreaterEqual(before_turns, 1)

        self.env["REACCEPT_REWORK_PHASE"] = "1"
        res = self.cli("reaccept", "--json", rej["run"], "grep -q '^v' a.txt", cwd=repo)
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        out = json.loads(res.stdout)
        self.assertTrue(out["ok"], out)
        self.assertEqual(out["state"], "delivered")
        self.assertEqual(out.get("review", {}).get("verdict"), "PASS", out)
        self.assertEqual(out.get("review", {}).get("reworkRounds"), 1, out)

        after_sum = json.loads((run_dir / "summary.json").read_text())
        self.assertIn("elapsedSeconds", after_sum, after_sum)
        self.assertGreater(after_sum.get("turns", 0), before_turns, after_sum)
        self.assertTrue(after_sum.get("model"), after_sum)
        self.assertIsInstance(after_sum.get("tokens"), dict, after_sum)
        self.assertGreater(after_sum["tokens"].get("input", 0), 0, after_sum)
        self.assertIsInstance(after_sum.get("usage"), dict, after_sum)
        self.assertIsInstance(after_sum.get("changes"), dict, after_sum)
        self.assertIn("a.txt", after_sum.get("files", []), after_sum)

        changes_doc = json.loads((run_dir / "changes.json").read_text())
        self.assertIn("finalEntries", changes_doc, changes_doc)
        self.assertTrue(changes_doc.get("worktreeHead"), changes_doc)

        applied = self.cli("apply", "--json", rej["run"], cwd=repo)
        self.assertEqual(applied.returncode, 0, applied.stderr + applied.stdout)
        self.assertEqual((repo / "a.txt").read_text(), "v2\n")

    def test_start_card_sets_display_name_and_distinct_slug(self):
        repo = self.repo({"a.txt": "old\n"})
        shared_prompt = "请按归类报告逐项落实本批次改动并补齐测试"
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED], pre="echo one > a.txt")
        r1 = self.outcome(
            self.cli(
                "run",
                "--worktree",
                "--workdir",
                repo,
                "--card",
                "Batch 2: 修复登录",
                shared_prompt,
            )
        )
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED], pre="echo two > a.txt")
        r2 = self.outcome(
            self.cli(
                "run",
                "--worktree",
                "--workdir",
                repo,
                "--card",
                "Batch 2: 修复退出",
                shared_prompt,
            )
        )
        self.assertEqual(r1["name"], "Batch 2: 修复登录")
        self.assertEqual(r2["name"], "Batch 2: 修复退出")
        self.assertIn("Batch-2-修复登录", r1["run"])
        self.assertIn("Batch-2-修复退出", r2["run"])
        self.assertNotEqual(r1["run"], r2["run"])

        # Explicit --name still takes precedence over --card.
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED], pre="echo three > a.txt")
        r3 = self.outcome(
            self.cli(
                "run",
                "--worktree",
                "--workdir",
                repo,
                "--name",
                "explicit-custom",
                "--card",
                "Batch 2: 不会覆盖显式名称",
                shared_prompt,
            )
        )
        self.assertEqual(r3["name"], "explicit-custom")
        self.assertIn("explicit-custom", r3["run"])

    def test_apply_clean_overrides_clean_on_apply_false_and_reclaims_worktree(self):
        repo = self.repo(
            {
                "a.txt": "old\n",
                ".delegate.json": json.dumps({"worktree": {"cleanOnApply": False}}),
            }
        )
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED], pre="echo new > a.txt")
        state = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--accept", "test -f a.txt", "task")
        )
        wt_dir = Path(state["worktree"])
        self.assertTrue(wt_dir.is_dir())

        # --clean and --keep are mutually exclusive.
        conflict = self.cli("apply", "--clean", "--keep", state["run"], cwd=repo, human=True)
        self.assertNotEqual(conflict.returncode, 0)
        self.assertIn("--clean and --keep are exclusive", conflict.stderr)

        # Default apply respects cleanOnApply: false and explains how to reclaim.
        first = self.cli("apply", state["run"], cwd=repo, human=True)
        self.assertEqual(first.returncode, 0, first.stderr)
        lines = first.stdout.splitlines()
        self.assertEqual(lines[0], f"APPLY OK {state['run']}")
        self.assertEqual(lines[-1], f"APPLY OK {state['run']}")
        self.assertTrue(wt_dir.is_dir())
        self.assertIn("cleanOnApply=false", first.stderr)

        # Re-running apply with --clean reclaims the already-applied worktree and reports it on stderr.
        cleaned = self.cli("apply", "--clean", state["run"], cwd=repo, human=True)
        self.assertEqual(cleaned.returncode, 0, cleaned.stderr)
        c_lines = cleaned.stdout.splitlines()
        self.assertTrue(c_lines[0].startswith(f"APPLY OK {state['run']}"), c_lines[0])
        self.assertTrue(c_lines[-1].startswith(f"APPLY OK {state['run']}"), c_lines[-1])
        self.assertFalse(wt_dir.exists())
        self.assertIn("worktree reclaimed", cleaned.stderr)


if __name__ == "__main__":
    unittest.main()
