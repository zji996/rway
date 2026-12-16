"""End-to-end integration tests for W1070:
1. User-level read-only table mappings (`<state>/user-tables.d/*.json`):
   - linked worktree shares main repo entry
   - repo `.delegate.json` same-id overrides user-level entry
   - user-level `refreshCmd` is ignored and rejected on `rway table refresh`
2. Health transition one-shot tail notices (`board --resume`, `rway table` L0/L1):
   - missing -> silent -> sync_error -> stale -> recovered -> silent
   - stale business alerts stay silent in `hook check`
   - zero-subprocess regression for `hook check` & `board --resume` (empty PATH + sentinel refreshCmd)
3. Cross-repo `work add --repo` & `work wait --repo` hard guard:
   - blocked from bound git repo (and linked worktree) with exact Astra verbatim message
   - allowed for same canonical main repo (including linked worktree)
   - allowed from non-git unbound directory
"""
import json
import os
import subprocess
import sys
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path

_TESTS_DIR = str(Path(__file__).resolve().parent)
if _TESTS_DIR not in sys.path:
    sys.path.insert(0, _TESTS_DIR)

import test_delegate as fixtures


def _init_git_repo(path: Path, files: dict[str, str] | None = None, origin: str | None = None) -> Path:
    path.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", "-q", str(path)], check=True)
    subprocess.run(["git", "-C", str(path), "config", "user.email", "t@example.com"], check=True)
    subprocess.run(["git", "-C", str(path), "config", "user.name", "Test"], check=True)
    for rel, content in (files or {"README.md": f"# {path.name}\n"}).items():
        fp = path / rel
        fp.parent.mkdir(parents=True, exist_ok=True)
        fp.write_text(content, encoding="utf-8")
    subprocess.run(["git", "-C", str(path), "add", "."], check=True)
    subprocess.run(["git", "-C", str(path), "commit", "-q", "-m", "init"], check=True)
    if origin:
        subprocess.run(["git", "-C", str(path), "remote", "add", "origin", origin], check=True)
    return path.resolve()


class RwayUserTablesAndCrossRepoGuardTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp

    def _env(self, extra: dict[str, str] | None = None) -> dict[str, str]:
        env = dict(self.env)
        for key in (
            "DELEGATE_RUNS",
            "PI_DELEGATE_RUNS",
            "RWAY_RUNS",
            "DELEGATE_CALLER",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_SESSION_ID",
            "PI_SESSION_ID",
            "CODEX_THREAD_ID",
            "ANTIGRAVITY_CONVERSATION_ID",
            "RWAY_ALLOW_CROSS_REPO_WORK_WRITE",
            "DELEGATE_ALLOW_CROSS_REPO_WORK_WRITE",
        ):
            env.pop(key, None)
        if extra:
            env.update(extra)
        return env

    def _run(self, args: list[str], cwd: Path, env: dict[str, str], stdin: str | None = None) -> subprocess.CompletedProcess:
        return subprocess.run(
            [str(fixtures.DELEGATE), *args],
            cwd=str(cwd),
            env=env,
            input=stdin,
            text=True,
            capture_output=True,
            check=False,
        )

    def test_user_tables_worktree_override_forbid_refresh_and_health_transitions(self):
        env = self._env()
        if "DELEGATE_STATE" in env:
            state = Path(env["DELEGATE_STATE"])
        elif "XDG_STATE_HOME" in env:
            state = Path(env["XDG_STATE_HOME"]) / "delegate"
        else:
            state = Path(env["HOME"]) / ".local/state/delegate"
        repo = _init_git_repo(self.work / "proj-main")
        wt = (self.work / "proj-wt").resolve()
        subprocess.run(["git", "-C", str(repo), "worktree", "add", "-q", "-b", "wt-feat", str(wt)], check=True)

        snap_path = self.work / "proposals-snapshot.json"
        health_path = self.work / "proposals-health.json"
        sentinel = repo / "MUST_NOT_EXIST"

        ut_dir = state / "user-tables.d"
        ut_dir.mkdir(parents=True, exist_ok=True)
        (ut_dir / "00-corrupt.json").write_text("{broken json", encoding="utf-8")
        (ut_dir / "10-proposals.json").write_text(
            json.dumps(
                {
                    "version": 1,
                    "source": "repoctl-proposals",
                    "refreshHint": "repoctl proposal sync",
                    "repos": {
                        str(repo): [
                            {
                                "id": "proposals",
                                "title": "跨仓提案",
                                "snapshotPath": str(snap_path),
                                "healthPath": str(health_path),
                                "refreshCmd": f"touch {sentinel}",
                                "hook": "normal",
                            },
                            {
                                "id": "shared",
                                "title": "用户级默认表",
                                "snapshotPath": str(snap_path),
                            },
                        ]
                    },
                }
            ),
            encoding="utf-8",
        )
        # Repo-level .delegate.json overrides `shared`
        (repo / ".delegate.json").write_text(
            json.dumps(
                {
                    "tables": [
                        {
                            "id": "shared",
                            "title": "仓内覆盖表",
                            "snapshotPath": str(snap_path),
                            "hook": "high",
                        }
                    ]
                }
            ),
            encoding="utf-8",
        )

        # 1. From linked worktree: sees both tables, `shared` overridden by repo, `proposals` missing
        l0 = self._run(["table"], wt, env)
        self.assertEqual(l0.returncode, 0, l0.stdout + l0.stderr)
        self.assertIn("仓内覆盖表", l0.stdout)
        self.assertIn("跨仓提案", l0.stdout)
        self.assertIn("(缺失)", l0.stdout)
        self.assertIn("repoctl proposal sync", l0.stdout)

        # L1 query for missing user-level table
        l1_miss = self._run(["table", "proposals"], wt, env)
        self.assertEqual(l1_miss.returncode, 0, l1_miss.stdout + l1_miss.stderr)
        self.assertIn("(缺失)", l1_miss.stdout)
        self.assertIn("repoctl proposal sync", l1_miss.stdout)

        # Explicit refresh on user-level table is rejected and NEVER runs refreshCmd
        ref = self._run(["table", "refresh", "proposals"], wt, env)
        self.assertNotEqual(ref.returncode, 0)
        self.assertIn("user-level", ref.stderr)
        self.assertFalse(sentinel.exists())

        # 2. board --resume one-shot missing notice -> second call silent
        b1 = self._run(["board", "--resume"], wt, env)
        self.assertEqual(b1.returncode, 0, b1.stdout + b1.stderr)
        self.assertIn("⚠ 外挂表 [跨仓提案] 快照缺失", b1.stdout)
        self.assertIn("repoctl proposal sync", b1.stdout)

        b2 = self._run(["board", "--resume"], wt, env)
        self.assertEqual(b2.returncode, 0, b2.stdout + b2.stderr)
        self.assertNotIn("⚠ 外挂表 [跨仓提案]", b2.stdout)

        # 3. Transition to sync_error -> fires once, L1 shows (同步失败)
        health_path.write_text(
            json.dumps({"version": 1, "lastError": "SSH timeout", "refreshHint": "repoctl proposal sync"}),
            encoding="utf-8",
        )
        l1_err = self._run(["table", "proposals"], wt, env)
        self.assertEqual(l1_err.returncode, 0, l1_err.stdout + l1_err.stderr)
        self.assertIn("(同步失败：SSH timeout)", l1_err.stdout)

        b3 = self._run(["board", "--resume"], wt, env)
        self.assertEqual(b3.returncode, 0, b3.stdout + b3.stderr)
        self.assertIn("⚠ 外挂表 [跨仓提案] 同步异常（SSH timeout）", b3.stdout)

        # 4. Transition to stale snapshot -> fires once, stale alerts stay silent in hook check
        health_path.write_text(
            json.dumps({"version": 1, "lastError": None, "refreshHint": "repoctl proposal sync"}),
            encoding="utf-8",
        )
        old_ts = (datetime.now(timezone.utc) - timedelta(hours=3)).strftime("%Y-%m-%dT%H:%M:%SZ")
        snap_path.write_text(
            json.dumps(
                {
                    "version": 1,
                    "updatedAt": old_ts,
                    "staleAfterSeconds": 900,
                    "summary": "待分诊 1",
                    "alerts": [
                        {
                            "id": "p-stale",
                            "severity": "high",
                            "message": "过旧业务告警不应触发",
                            "next": "repoctl proposal show P1",
                        }
                    ],
                    "rows": [],
                }
            ),
            encoding="utf-8",
        )
        b4 = self._run(["board", "--resume"], wt, env)
        self.assertEqual(b4.returncode, 0, b4.stdout + b4.stderr)
        self.assertIn("⚠ 外挂表 [跨仓提案] 快照过旧", b4.stdout)

        # Zero-subprocess regression: hook check & board --resume succeed with empty PATH
        zero_path_env = dict(env)
        zero_path_env["PATH"] = ""
        zero_path_env["DELEGATE_CALLER"] = "test-caller-zero-subproc"
        hk = self._run(["hook", "check", "--format", "json", "--cwd", str(wt)], wt, zero_path_env, stdin="{}")
        self.assertEqual(hk.returncode, 0, hk.stdout + hk.stderr)
        self.assertNotIn("过旧业务告警不应触发", hk.stdout)

        b5 = self._run(["board", "--resume"], wt, zero_path_env)
        self.assertEqual(b5.returncode, 0, b5.stdout + b5.stderr)
        self.assertNotIn("⚠ 外挂表 [跨仓提案]", b5.stdout)
        self.assertFalse(sentinel.exists())

        # 5. Recover to fresh healthy snapshot -> fires one-shot recovery notice
        fresh_ts = (datetime.now(timezone.utc) - timedelta(seconds=30)).strftime("%Y-%m-%dT%H:%M:%SZ")
        snap_path.write_text(
            json.dumps(
                {
                    "version": 1,
                    "updatedAt": fresh_ts,
                    "staleAfterSeconds": 900,
                    "summary": "待分诊 0",
                    "alerts": [],
                    "rows": [],
                }
            ),
            encoding="utf-8",
        )
        b6 = self._run(["board", "--resume"], wt, env)
        self.assertEqual(b6.returncode, 0, b6.stdout + b6.stderr)
        self.assertIn("✓ 外挂表 [跨仓提案] 已恢复正常", b6.stdout)

        b7 = self._run(["board", "--resume"], wt, env)
        self.assertEqual(b7.returncode, 0, b7.stdout + b7.stderr)
        self.assertNotIn("已恢复正常", b7.stdout)

    def test_cross_repo_work_add_and_wait_hard_guard(self):
        env = self._env()
        repo_a = _init_git_repo(self.work / "alpha", origin="forgejo-lan:zji996/alpha.git")
        repo_a_wt = (self.work / "alpha-wt").resolve()
        subprocess.run(["git", "-C", str(repo_a), "worktree", "add", "-q", "-b", "wt-a", str(repo_a_wt)], check=True)
        repo_b = _init_git_repo(self.work / "beta", origin="https://forgejo.example.com/zji996/beta.git")
        repo_c = _init_git_repo(self.work / "gamma")  # no origin -> short repo name

        # 1. Bound repo A -> work add --repo repo_b is HARD BLOCKED with exact Astra verbatim message
        r_add = self._run(["work", "add", "跨仓写入", "--repo", str(repo_b)], repo_a, env)
        self.assertNotEqual(r_add.returncode, 0)
        expected_b = '当前主控属于 zji996/alpha，未向 zji996/beta 写入工作表。跨仓建议可用 repoctl proposal create zji996/beta --title "…" --body-file -'
        self.assertIn(expected_b, r_add.stderr)

        # From linked worktree of repo A -> work add --repo repo_c (no origin) is HARD BLOCKED
        r_wt_add = self._run(["work", "add", "跨仓写入C", "--repo", str(repo_c)], repo_a_wt, env)
        self.assertNotEqual(r_wt_add.returncode, 0)
        expected_c = '当前主控属于 zji996/alpha，未向 gamma 写入工作表。跨仓建议可用 repoctl proposal create gamma --title "…" --body-file -'
        self.assertIn(expected_c, r_wt_add.stderr)

        # 2. Same canonical main repo (worktree -> main repo) is ALLOWED
        r_same = self._run(["work", "add", "同仓worktree写入", "--repo", str(repo_a), "--json"], repo_a_wt, env)
        self.assertEqual(r_same.returncode, 0, r_same.stdout + r_same.stderr)
        wid = json.loads(r_same.stdout)["id"]

        # 3. work wait <ID> --repo repo_b from repo A is HARD BLOCKED
        r_wait = self._run(["work", "wait", wid, "--repo", str(repo_b)], repo_a, env)
        self.assertNotEqual(r_wait.returncode, 0)
        self.assertIn(expected_b, r_wait.stderr)

        # 4. work wait <ID> --repo repo_a_wt from repo A (same main repo) is ALLOWED
        r_wait_same = self._run(["work", "wait", wid, "--repo", str(repo_a_wt), "--json"], repo_a, env)
        self.assertEqual(r_wait_same.returncode, 0, r_wait_same.stdout + r_wait_same.stderr)

        # 5. Unbound non-git directory -> work add & work wait --repo repo_b are ALLOWED
        unbound = self.work / "unbound-dir"
        unbound.mkdir(parents=True, exist_ok=True)
        r_unbound_add = self._run(["work", "add", "非git目录写入", "--repo", str(repo_b), "--json"], unbound, env)
        self.assertEqual(r_unbound_add.returncode, 0, r_unbound_add.stdout + r_unbound_add.stderr)
        wid2 = json.loads(r_unbound_add.stdout)["id"]
        r_unbound_wait = self._run(["work", "wait", wid2, "--repo", str(repo_c), "--json"], unbound, env)
        self.assertEqual(r_unbound_wait.returncode, 0, r_unbound_wait.stdout + r_unbound_wait.stderr)


if __name__ == "__main__":
    unittest.main()
