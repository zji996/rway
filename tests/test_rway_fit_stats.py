"""End-to-end CLI tests for `rway fit stats` (M9)."""

from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


REPO_ROOT = Path(__file__).resolve().parent.parent


def _resolve_bin() -> str:
    env_bin = os.environ.get("DELEGATE_BIN", "").strip()
    if env_bin and Path(env_bin).is_file():
        return env_bin
    for candidate in (
        REPO_ROOT / "target" / "debug" / "rway",
        REPO_ROOT / "target" / "release" / "rway",
        REPO_ROOT / "skill" / "bin" / "rway",
    ):
        if candidate.is_file():
            return str(candidate)
    raise RuntimeError("rway binary not found; build target/debug/rway or set DELEGATE_BIN")


def _iso_days_ago(days: float) -> str:
    dt = datetime.now(timezone.utc) - timedelta(days=days)
    return dt.strftime("%Y-%m-%dT%H:%M:%SZ")


class TestRwayFitStats(unittest.TestCase):
    def setUp(self) -> None:
        self.bin = _resolve_bin()
        self.tmp = tempfile.TemporaryDirectory(prefix="rway-fit-stats-")
        self.root = Path(self.tmp.name)
        self.xdg_config = self.root / "config"
        self.xdg_state = self.root / "state"
        self.xdg_cache = self.root / "cache"
        self.runs_dir = self.root / "runs"
        self.workdir = self.root / "work"
        for d in (
            self.xdg_config / "delegate",
            self.xdg_state / "delegate" / "history" / "demo-0123456789ab",
            self.xdg_cache / "delegate",
            self.runs_dir,
            self.workdir,
        ):
            d.mkdir(parents=True, exist_ok=True)

        self.config_path = self.xdg_config / "delegate" / "config.json"
        self.fit_path = self.xdg_config / "delegate" / "fit.json"
        self.history_path = (
            self.xdg_state / "delegate" / "history" / "demo-0123456789ab" / "history.jsonl"
        )
        self.usage_path = self.xdg_state / "delegate" / "agy-usage.jsonl"

        self.config_bytes = json.dumps(
            {
                "thinking": "medium",
                "models": {
                    "builder-v1": {
                        "model": "agy/acme-polaris-2",
                        "thinking": "medium",
                        "cost": "main",
                    },
                    "reviewer-v1": {
                        "model": "pi/acme-zephyr-1",
                        "thinking": "low",
                        "cost": "low",
                    },
                },
            },
            indent=2,
        ).encode("utf-8")
        self.config_path.write_bytes(self.config_bytes)

        self.manual_note = "实现稳定但复杂变更偶发返工，作为常规 build 首选保留人工观察"
        self.fit_bytes = json.dumps(
            {
                "build": {
                    "builder-v1": {
                        "verdict": "first",
                        "note": self.manual_note,
                        "date": "2026-12-01",
                    }
                }
            },
            ensure_ascii=False,
            indent=2,
        ).encode("utf-8")
        self.fit_path.write_bytes(self.fit_bytes)

        self.env = os.environ.copy()
        self.env.update(
            {
                "XDG_CONFIG_HOME": str(self.xdg_config),
                "XDG_STATE_HOME": str(self.xdg_state),
                "XDG_CACHE_HOME": str(self.xdg_cache),
                "DELEGATE_RUNS": str(self.runs_dir),
                "RWAY_CLI_NAME": "rway",
            }
        )
        for guard in (
            "DELEGATE_AGENT",
            "DELEGATE_PARENT_RUN",
            "PI_DELEGATE_ACTIVE",
            "DELEGATE_RUN_DIR",
            "DELEGATE_LANE_HELD",
        ):
            self.env.pop(guard, None)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def _run(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [self.bin, *args],
            cwd=str(self.workdir),
            env=self.env,
            text=True,
            capture_output=True,
            check=False,
        )

    def _write_ledgers(self, history_rows: list[dict], usage_rows: list[dict]) -> None:
        self.history_path.write_text(
            "\n".join(json.dumps(r, ensure_ascii=False) for r in history_rows) + ("\n" if history_rows else ""),
            encoding="utf-8",
        )
        self.usage_path.write_text(
            "\n".join(json.dumps(r, ensure_ascii=False) for r in usage_rows) + ("\n" if usage_rows else ""),
            encoding="utf-8",
        )

    def test_cross_gen_grouping_metrics_cost_and_readonly(self) -> None:
        recent = _iso_days_ago(2)
        stale = _iso_days_ago(45)

        history_rows = []
        # Group A: builder-v1 · agy/acme-polaris-2 · medium -> 10 finished runs (sufficient)
        # elapsed = [10, 20, ..., 100], 7 first-pass, 2 reworked success, 1 failed (no rework)
        # costs: 6 direct known ($0.10 each), 1 joined known ($0.20 + $0.20 = $0.40),
        #        1 joined partial unknown (fail-closed -> unknown), 2 missing unknown
        # total known = 7, sum = 0.60 + 0.40 = 1.00, avg = 1.00 / 7
        for idx in range(1, 11):
            run_id = f"b2-med-{idx}"
            state = "delivered"
            rework = 0
            cost_fields: dict = {}
            if idx in (8, 9):
                rework = 1
            elif idx == 10:
                state = "failed"
            if idx <= 6:
                cost_fields = {"estimatedCostUsd": 0.10, "costStatus": "known"}
            else:
                cost_fields = {"costStatus": "unknown"}
            row = {
                "runId": run_id,
                "run": run_id,
                "class": "build",
                "alias": "builder-v1",
                "model": "agy/acme-polaris-2",
                "thinking": "medium",
                "state": state,
                "reworkCount": rework,
                "elapsedSeconds": idx * 10,
                "finishedAt": recent,
                **cost_fields,
            }
            history_rows.append(row)

        # Group B: same alias builder-v1, OLD model agy/acme-polaris-1 · medium -> 3 runs (<10 insufficient, all unknown cost)
        for idx in range(1, 4):
            history_rows.append(
                {
                    "runId": f"b1-med-{idx}",
                    "run": f"b1-med-{idx}",
                    "class": "build",
                    "alias": "builder-v1",
                    "model": "agy/acme-polaris-1",
                    "thinking": "medium",
                    "state": "delivered",
                    "reworkCount": 0,
                    "elapsedSeconds": 50,
                    "costStatus": "unknown",
                    "finishedAt": recent,
                }
            )

        # Group C: same alias + new model, DIFFERENT thinking=high -> 2 runs (<10 insufficient)
        for idx in range(1, 3):
            history_rows.append(
                {
                    "runId": f"b2-high-{idx}",
                    "run": f"b2-high-{idx}",
                    "class": "build",
                    "alias": "builder-v1",
                    "model": "agy/acme-polaris-2",
                    "thinking": "high",
                    "state": "applied",
                    "reworkCount": 0,
                    "elapsedSeconds": 80,
                    "estimatedCostUsd": 0.50,
                    "costStatus": "known",
                    "finishedAt": recent,
                }
            )

        # Excluded: stale run outside 30-day window
        history_rows.append(
            {
                "runId": "b2-stale",
                "run": "b2-stale",
                "class": "build",
                "alias": "builder-v1",
                "model": "agy/acme-polaris-2",
                "thinking": "medium",
                "state": "delivered",
                "reworkCount": 0,
                "elapsedSeconds": 999,
                "estimatedCostUsd": 9.99,
                "costStatus": "known",
                "finishedAt": stale,
            }
        )

        # Excluded: active running entry
        history_rows.append(
            {
                "runId": "b2-active",
                "run": "b2-active",
                "class": "build",
                "alias": "builder-v1",
                "model": "agy/acme-polaris-2",
                "thinking": "medium",
                "state": "running",
                "reworkCount": 0,
                "elapsedSeconds": 5,
                "finishedAt": recent,
            }
        )

        # Unclassified run (visible when --class omitted, excluded when --class build)
        history_rows.append(
            {
                "runId": "legacy-unclassified",
                "run": "legacy-unclassified",
                "alias": "reviewer-v1",
                "model": "pi/acme-zephyr-1",
                "thinking": "low",
                "state": "answered",
                "reworkCount": 0,
                "elapsedSeconds": 12,
                "finishedAt": recent,
            }
        )

        usage_rows = [
            # b2-med-7: two rounds both known -> summed $0.40
            {"runId": "b2-med-7", "costStatus": "known", "estimatedCostUsd": 0.20},
            {"runId": "b2-med-7", "costStatus": "known", "estimatedCostUsd": 0.20},
            # b2-med-8: one round known, one round unknown -> entire run fail-closed unknown
            {"runId": "b2-med-8", "costStatus": "known", "estimatedCostUsd": 0.30},
            {"runId": "b2-med-8", "costStatus": "unknown", "estimatedCostUsd": None},
        ]
        self._write_ledgers(history_rows, usage_rows)

        # 1. JSON output filtered to --class build --days 30
        res = self._run("fit", "stats", "--class", "build", "--days", "30", "--json")
        self.assertEqual(res.returncode, 0, res.stderr)
        data = json.loads(res.stdout)
        self.assertEqual(data["windowDays"], 30)
        self.assertEqual(data["classFilter"], "build")
        self.assertEqual(data["minSufficientSamples"], 10)
        self.assertEqual(data["unclassifiedSamples"], 0)
        self.assertTrue(data["generatedAt"])

        groups = data["groups"]
        self.assertEqual(len(groups), 3)

        # Sorted by samples DESC: 10, 3, 2
        g0, g1, g2 = groups
        self.assertEqual((g0["alias"], g0["model"], g0["thinking"]), ("builder-v1", "agy/acme-polaris-2", "medium"))
        self.assertEqual(g0["samples"], 10)
        self.assertTrue(g0["sampleSufficient"])
        self.assertEqual(g0["firstPassCount"], 7)
        self.assertAlmostEqual(g0["firstPassRate"], 0.7, places=6)
        self.assertEqual(g0["reworkCount"], 2)
        self.assertAlmostEqual(g0["reworkRate"], 0.2, places=6)
        self.assertEqual(g0["elapsedP50Secs"], 50)
        self.assertEqual(g0["elapsedP90Secs"], 90)
        self.assertEqual(g0["knownCostSamples"], 7)
        self.assertEqual(g0["unknownCostSamples"], 3)
        self.assertAlmostEqual(g0["totalCostUsd"], 1.0, places=6)
        self.assertAlmostEqual(g0["avgCostUsd"], 1.0 / 7.0, places=6)
        self.assertEqual(
            g0["manualFit"],
            {"verdict": "first", "note": self.manual_note, "date": "2026-12-01"},
        )

        # Old generation model must be separate and marked insufficient with unknown cost
        self.assertEqual((g1["alias"], g1["model"], g1["thinking"]), ("builder-v1", "agy/acme-polaris-1", "medium"))
        self.assertEqual(g1["samples"], 3)
        self.assertFalse(g1["sampleSufficient"])
        self.assertEqual(g1["knownCostSamples"], 0)
        self.assertEqual(g1["unknownCostSamples"], 3)
        self.assertIsNone(g1["avgCostUsd"])
        self.assertIsNone(g1["totalCostUsd"])

        # Different thinking level must be separate and marked insufficient
        self.assertEqual((g2["alias"], g2["model"], g2["thinking"]), ("builder-v1", "agy/acme-polaris-2", "high"))
        self.assertEqual(g2["samples"], 2)
        self.assertFalse(g2["sampleSufficient"])
        self.assertAlmostEqual(g2["avgCostUsd"], 0.50, places=6)

        # 2. Human-readable output (all classes)
        res_human = self._run("fit", "stats")
        self.assertEqual(res_human.returncode, 0, res_human.stderr)
        out = res_human.stdout
        self.assertIn("近 30 天运行统计", out)
        self.assertIn("builder-v1 · agy/acme-polaris-2 · medium", out)
        self.assertIn("builder-v1 · agy/acme-polaris-1 · medium", out)
        self.assertIn("样本不足 (<10)", out)
        self.assertIn("| unknown |", out)
        self.assertIn(self.manual_note, out)
        self.assertIn("(unclassified)", out)

        # 3. Strictly read-only: fit.json and config.json untouched byte-for-byte
        self.assertEqual(self.fit_path.read_bytes(), self.fit_bytes)
        self.assertEqual(self.config_path.read_bytes(), self.config_bytes)

    def test_empty_state_exits_zero(self) -> None:
        self._write_ledgers([], [])
        res = self._run("fit", "stats", "--class", "review", "--days", "7")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("暂无已结束的运行记录", res.stdout)

        res_json = self._run("fit", "stats", "--class", "review", "--days", "7", "--json")
        self.assertEqual(res_json.returncode, 0, res_json.stderr)
        data = json.loads(res_json.stdout)
        self.assertEqual(data["groups"], [])
        self.assertEqual(data["windowDays"], 7)
        self.assertEqual(data["classFilter"], "review")

    def test_invalid_arguments_fail_closed(self) -> None:
        for bad_args in (
            ("fit", "stats", "--class", "invalid-class"),
            ("fit", "stats", "--days", "0"),
            ("fit", "stats", "--days", "-5"),
            ("fit", "stats", "--days", "abc"),
            ("fit", "stats", "--unknown-flag"),
        ):
            res = self._run(*bad_args)
            self.assertNotEqual(res.returncode, 0, f"expected failure for {bad_args}")


if __name__ == "__main__":
    unittest.main()
