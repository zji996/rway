"""End-to-end integration tests for CLI default Git repository isolation:
- `work`, `work --owner`, `board --resume`, `status` default scoping + `--all-repos`
- linked worktree mapping back to main repo & non-git cwd machine-wide fallback
- `work close` idle-wake scoping and stdout de-noising
- `wait` / `wait --since` tail ETA cross-repo leakage prevention
"""
import json
import subprocess
import sys
import unittest
from pathlib import Path

_TESTS_DIR = str(Path(__file__).resolve().parent)
if _TESTS_DIR not in sys.path:
    sys.path.insert(0, _TESTS_DIR)

import test_delegate as fixtures


def _init_git_repo(path: Path, files: dict[str, str]) -> Path:
    path.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", "-q", str(path)], check=True)
    subprocess.run(["git", "-C", str(path), "config", "user.email", "t@example.com"], check=True)
    subprocess.run(["git", "-C", str(path), "config", "user.name", "Test"], check=True)
    for rel, content in files.items():
        fp = path / rel
        fp.parent.mkdir(parents=True, exist_ok=True)
        fp.write_text(content, encoding="utf-8")
    subprocess.run(["git", "-C", str(path), "add", "."], check=True)
    subprocess.run(["git", "-C", str(path), "commit", "-q", "-m", "init"], check=True)
    return path.resolve()


def _parse_ndjson(text: str) -> list[dict]:
    return [json.loads(line) for line in text.splitlines() if line.strip()]


class RwayRepoIsolationTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp
    fake_pi = fixtures.DelegateTests.fake_pi
    outcome = fixtures.DelegateTests.outcome
    until = fixtures.DelegateTests.until

    def _make_repo(self, name: str, files: dict[str, str] | None = None) -> Path:
        r = _init_git_repo(self.work / name, files or {"README.md": f"# {name}\n"})
        self.addCleanup(fixtures.settle_supervisors, r / ".local/run/delegate")
        return r

    def _env(self) -> dict[str, str]:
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
            "ANTIGRAVITY_AGENT",
        ):
            env.pop(key, None)
        env["CLAUDE_CODE_SESSION_ID"] = "sess-repo-iso"
        return env

    def _run(self, args: list[str], cwd: Path, env: dict[str, str]) -> subprocess.CompletedProcess:
        return subprocess.run(
            [str(fixtures.DELEGATE), *args],
            cwd=cwd,
            env=env,
            text=True,
            capture_output=True,
            timeout=30,
        )

    def _state_dir(self) -> Path:
        return Path(self.env["XDG_STATE_HOME"]) / "delegate"

    def test_work_and_owner_repo_isolation_with_worktree_and_prefix_collision(self):
        env = self._env()
        edge = self._make_repo("edgefabric")
        edge_extra = self._make_repo("edgefabric-extra")
        poly = self._make_repo("polygod")

        # Create a linked worktree of edgefabric
        edge_wt = self.work / "edgefabric-wt"
        subprocess.run(
            ["git", "-C", str(edge), "worktree", "add", "-q", "-b", "wt-iso", str(edge_wt)],
            check=True,
        )

        # Seed work items & owner items across all 3 repos
        for repo, title in [
            (edge, "edge-core-task"),
            (edge_extra, "edge-extra-sibling-task"),
            (poly, "polygod-unrelated-task"),
        ]:
            r = self._run(["work", "add", title, "--class", "feat"], repo, env)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

        for repo, ask in [
            (edge, "edge-owner-question"),
            (poly, "polygod-owner-question"),
        ]:
            r = self._run(
                [
                    "work",
                    "ask",
                    "nod",
                    ask,
                    "--rec",
                    "yes",
                    "--if-undecided",
                    "wait",
                    "--cost",
                    "1m",
                ],
                repo,
                env,
            )
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

        # 1. Default `work` inside edgefabric AND inside linked worktree sees only edgefabric
        for cwd in (edge, edge_wt):
            res = self._run(["work"], cwd, env)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertIn("edge-core-task", res.stdout)
            self.assertNotIn("edge-extra-sibling-task", res.stdout)
            self.assertNotIn("polygod-unrelated-task", res.stdout)
            self.assertIn("其他仓另有 3 项开放", res.stdout)
            self.assertIn("work --all-repos", res.stdout)

            jres = self._run(["work", "--json"], cwd, env)
            self.assertEqual(jres.returncode, 0, jres.stdout + jres.stderr)
            docs = _parse_ndjson(jres.stdout)
            summary = [d["workSummary"] for d in docs if "workSummary" in d][0]
            self.assertEqual(summary["otherReposOpenCount"], 3)

        # 2. `work --all-repos` shows all repos and zero otherReposOpenCount
        all_res = self._run(["work", "--all-repos"], edge, env)
        self.assertEqual(all_res.returncode, 0, all_res.stdout + all_res.stderr)
        self.assertIn("edge-core-task", all_res.stdout)
        self.assertIn("edge-extra-sibling-task", all_res.stdout)
        self.assertIn("polygod-unrelated-task", all_res.stdout)
        self.assertNotIn("其他仓另有", all_res.stdout)

        # 3. `--all-repos` + `--repo` conflict returns usage error
        bad = self._run(["work", "--all-repos", "--repo", "edgefabric"], edge, env)
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("--all-repos cannot be combined with --repo", bad.stderr + bad.stdout)

        # 4. `work --owner` isolates to current repo and reports silent footer count
        own = self._run(["work", "--owner"], edge, env)
        self.assertEqual(own.returncode, 0, own.stdout + own.stderr)
        self.assertIn("edge-owner-question", own.stdout)
        self.assertNotIn("polygod-owner-question", own.stdout)
        self.assertIn("其他仓另有 1 项待所有者处理", own.stdout)

        own_j = self._run(["work", "--owner", "--json"], edge, env)
        self.assertEqual(own_j.returncode, 0, own_j.stdout + own_j.stderr)
        own_sum = [d["ownerSummary"] for d in _parse_ndjson(own_j.stdout) if "ownerSummary" in d][0]
        self.assertEqual(own_sum["otherReposOpenCount"], 1)

        # 5. Non-git cwd falls back to machine-wide view
        non_git = self._run(["work"], self.work, env)
        self.assertEqual(non_git.returncode, 0, non_git.stdout + non_git.stderr)
        self.assertIn("edge-core-task", non_git.stdout)
        self.assertIn("polygod-unrelated-task", non_git.stdout)
        self.assertNotIn("其他仓另有", non_git.stdout)

    def test_board_resume_and_status_repo_isolation(self):
        env = self._env()
        edge = self._make_repo("edgefabric")
        poly = self._make_repo("polygod")
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED])

        self._run(["work", "add", "edge-board-card", "--class", "feat"], edge, env)
        self._run(["work", "add", "poly-board-card", "--class", "feat"], poly, env)

        # Start one finished read-only run in each repo
        st_e = self._run(["start", "--read-only", "--name", "edge-scout", "check edge"], edge, env)
        self.assertEqual(st_e.returncode, 0, st_e.stdout + st_e.stderr)
        rid_e = st_e.stdout.strip().splitlines()[0].split()[-1]
        self._run(["wait", rid_e], edge, env)

        st_p = self._run(["start", "--read-only", "--name", "poly-scout", "check poly"], poly, env)
        self.assertEqual(st_p.returncode, 0, st_p.stdout + st_p.stderr)
        rid_p = st_p.stdout.strip().splitlines()[0].split()[-1]
        self._run(["wait", rid_p], poly, env)

        # 1. `board --resume` in edgefabric hides polygod card and shows silent footer
        br = self._run(["board", "--resume"], edge, env)
        self.assertEqual(br.returncode, 0, br.stdout + br.stderr)
        self.assertIn("edge-board-card", br.stdout)
        self.assertNotIn("poly-board-card", br.stdout)
        self.assertIn("其他仓另有", br.stdout)

        br_j = self._run(["board", "--resume", "--json"], edge, env)
        self.assertEqual(br_j.returncode, 0, br_j.stdout + br_j.stderr)
        bdoc = json.loads(br_j.stdout)
        self.assertGreaterEqual(bdoc["otherReposOpenCount"], 1)

        # `board --all-repos` without --resume/--json errors
        bad_b = self._run(["board", "--all-repos"], edge, env)
        self.assertNotEqual(bad_b.returncode, 0)
        self.assertIn("--all-repos and --repo require --resume or --json", bad_b.stderr + bad_b.stdout)

        # `board --resume --all-repos` shows both repos
        br_all = self._run(["board", "--resume", "--all-repos"], edge, env)
        self.assertEqual(br_all.returncode, 0, br_all.stdout + br_all.stderr)
        self.assertIn("edge-board-card", br_all.stdout)
        self.assertIn("poly-board-card", br_all.stdout)
        self.assertNotIn("其他仓另有", br_all.stdout)

        # 2. `status` in edgefabric reports otherReposOpenCount; `status --all` isolates to edgefabric
        s_def = self._run(["status"], edge, env)
        self.assertEqual(s_def.returncode, 0, s_def.stdout + s_def.stderr)
        self.assertNotIn("poly-scout", s_def.stdout)
        self.assertIn("其他仓另有", s_def.stdout)

        s_json = self._run(["status", "--json"], edge, env)
        self.assertEqual(s_json.returncode, 0, s_json.stdout + s_json.stderr)
        s_sum = [d["statusSummary"] for d in _parse_ndjson(s_json.stdout) if "statusSummary" in d][0]
        self.assertGreaterEqual(s_sum["otherReposOpenCount"], 1)

        s_all_cur = self._run(["status", "--all"], edge, env)
        self.assertEqual(s_all_cur.returncode, 0, s_all_cur.stdout + s_all_cur.stderr)
        self.assertIn("edge-scout", s_all_cur.stdout)
        self.assertNotIn("poly-scout", s_all_cur.stdout)

        # `status --all --all-repos` shows both repos
        s_all_repos = self._run(["status", "--all", "--all-repos"], edge, env)
        self.assertEqual(s_all_repos.returncode, 0, s_all_repos.stdout + s_all_repos.stderr)
        self.assertIn("edge-scout", s_all_repos.stdout)
        self.assertIn("poly-scout", s_all_repos.stdout)
        self.assertNotIn("其他仓另有", s_all_repos.stdout)

        # Explicit run ID lookup works cross-repo
        s_id = self._run(["status", rid_p], edge, env)
        self.assertEqual(s_id.returncode, 0, s_id.stdout + s_id.stderr)
        self.assertIn("poly-scout", s_id.stdout)

    def test_close_does_not_wake_other_repo_yield_or_pollute_stdout(self):
        env = self._env()
        edge = self._make_repo("edgefabric")
        poly = self._make_repo("polygod")

        r1 = self._run(["work", "add", "edge-close-me", "--class", "feat", "--json"], edge, env)
        self.assertEqual(r1.returncode, 0, r1.stdout + r1.stderr)
        wid_edge = json.loads(r1.stdout)["id"]

        r2 = self._run(["work", "add", "poly-yield-item", "--class", "feat", "--json"], poly, env)
        self.assertEqual(r2.returncode, 0, r2.stdout + r2.stderr)
        wid_poly = json.loads(r2.stdout)["id"]

        d = self._run(
            ["work", "defer", wid_poly, "--reason", "yield other repo", "--kind", "yield"],
            poly,
            env,
        )
        self.assertEqual(d.returncode, 0, d.stdout + d.stderr)

        # Backdate poly's deferAt/stateSince/updatedAt so it would qualify for idle wake if unscoped
        work_file = self._state_dir() / "work.jsonl"
        old_ts = "2020-01-01T00:00:00Z"
        updated_lines = []
        for line in work_file.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            obj = json.loads(line)
            if obj["id"] == wid_poly:
                obj["deferAt"] = old_ts
                obj["stateSince"] = old_ts
                obj["updatedAt"] = old_ts
            updated_lines.append(json.dumps(obj, ensure_ascii=False))
        work_file.write_text("\n".join(updated_lines) + "\n", encoding="utf-8")

        # Closing edgefabric's card must NOT wake polygod's yield item or print it to stdout
        cl = self._run(["work", "close", wid_edge, "--evidence", "done"], edge, env)
        self.assertEqual(cl.returncode, 0, cl.stdout + cl.stderr)
        self.assertNotIn(wid_poly, cl.stdout)
        self.assertNotIn("poly-yield-item", cl.stdout)

        # Persisted state in work.jsonl must still be deferred (not woken by edgefabric's close)
        persisted = {
            json.loads(line)["id"]: json.loads(line)
            for line in work_file.read_text(encoding="utf-8").splitlines()
            if line.strip()
        }
        self.assertEqual(persisted[wid_poly]["state"], "deferred")

    def test_wait_and_wait_since_tail_eta_does_not_leak_other_repo_chain(self):
        env = self._env()
        edge = self._make_repo("edgefabric")
        poly = self._make_repo("polygod")
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED])

        # Create a 2-step open write chain in polygod (edgefabric has no open work items)
        p1 = self._run(["work", "add", "poly-step-1", "--class", "feat", "--json"], poly, env)
        self.assertEqual(p1.returncode, 0, p1.stdout + p1.stderr)
        wid_p1 = json.loads(p1.stdout)["id"]
        p2 = self._run(
            ["work", "add", "poly-step-2", "--class", "feat", "--after-work", wid_p1, "--json"],
            poly,
            env,
        )
        self.assertEqual(p2.returncode, 0, p2.stdout + p2.stderr)
        wid_p2 = json.loads(p2.stdout)["id"]

        # Run a read-only scout in edgefabric and wait for it
        st = self._run(["start", "--read-only", "--name", "edge-eta-check", "check"], edge, env)
        self.assertEqual(st.returncode, 0, st.stdout + st.stderr)
        rid = st.stdout.strip().splitlines()[0].split()[-1]

        w = self._run(["wait", rid], edge, env)
        self.assertEqual(w.returncode, 0, w.stdout + w.stderr)
        self.assertNotIn(wid_p1, w.stdout)
        self.assertNotIn(wid_p2, w.stdout)
        self.assertNotIn("链 [", w.stdout)

        # Also check `wait --since 2` (after polygod work_updated events) does not leak polygod's chain in tail ETA
        ws = self._run(["wait", "--since", "2"], edge, env)
        self.assertEqual(ws.returncode, 0, ws.stdout + ws.stderr)
        self.assertNotIn(wid_p1, ws.stdout)
        self.assertNotIn(wid_p2, ws.stdout)
        self.assertNotIn("链 [", ws.stdout)


if __name__ == "__main__":
    unittest.main()
