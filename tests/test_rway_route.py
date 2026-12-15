import json
import os
import subprocess
import sys
import unittest
from pathlib import Path

_TESTS_DIR = str(Path(__file__).resolve().parent)
if _TESTS_DIR not in sys.path:
    sys.path.insert(0, _TESTS_DIR)

import test_delegate as fixtures


class RwayRouteTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp
    fake_pi = fixtures.DelegateTests.fake_pi
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome

    def _write_user_config(self, cfg: dict):
        for k in ("DELEGATE_SCOUT_MODEL", "DELEGATE_REVIEW_MODEL", "DELEGATE_WRITE_MODEL"):
            self.env.pop(k, None)
        cfg_path = Path(self.env["XDG_CONFIG_HOME"]) / "delegate" / "config.json"
        cfg_path.parent.mkdir(parents=True, exist_ok=True)
        cfg_path.write_text(json.dumps(cfg, indent=2))

    def _route_config(self) -> dict:
        return {
            "thinking": "medium",
            "models": {
                "text-cheap": {
                    "model": "p/scout-m",
                    "cost": "low",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text"],
                    "contextTokens": 200000,
                    "price": {"input": 1.0, "output": 4.0},
                },
                "vision-expensive": {
                    "model": "p/write-m",
                    "cost": "main",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "contextTokens": 200000,
                    "price": {"input": 5.0, "output": 20.0},
                },
                "vision-cheap": {
                    "model": "p/review-m",
                    "cost": "low",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "contextTokens": 200000,
                    "price": {"input": 2.0, "output": 8.0},
                },
                "no-price-model": {
                    "model": "p/m",
                    "cost": "main",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "contextTokens": 200000,
                },
            },
            "roles": {
                "deep-cheapest": {
                    "candidates": ["text-cheap", "vision-expensive", "vision-cheap"],
                    "require": ["deep"],
                    "prefer": "cheapest",
                },
                "design-vision": {
                    "candidates": ["text-cheap", "vision-cheap"],
                    "require": ["deep"],
                    "modalities": ["image"],
                    "prefer": "ordered",
                },
                "impossible": {
                    "candidates": ["text-cheap", "vision-cheap"],
                    "require": ["quantum-reasoning"],
                },
            },
            "tiers": {
                "scout": "vision-cheap",
                "review": "vision-cheap",
                "write": "vision-expensive",
            },
            "classModels": {
                "hard": {"role": "deep-cheapest"},
                "build": "vision-cheap",
                "design": {"role": "design-vision"},
            },
        }

    def test_route_help_exits_zero(self):
        for args in (
            ("route", "--help"),
            ("route", "explain", "--help"),
            ("help", "route"),
        ):
            res = self.cli(*args, human=True)
            self.assertEqual(res.returncode, 0, f"{args}: {res.stderr}")
            self.assertIn("explain", res.stdout)
            self.assertIn("--candidate", res.stdout)

    def test_route_explain_matches_real_launch_for_class_role_and_image(self):
        self._write_user_config(self._route_config())
        self.fake_pi([fixtures.answer("ok"), fixtures.SETTLED])

        # 1. Without --image: `route explain --class hard --json` matches real `launch --class hard`
        exp = self.cli("route", "explain", "--class", "hard", "--json", human=True)
        self.assertEqual(exp.returncode, 0, exp.stderr)
        exp_data = json.loads(exp.stdout)
        self.assertTrue(exp_data["ok"])
        self.assertEqual(exp_data["alias"], "text-cheap")
        self.assertEqual(exp_data["modelId"], "p/scout-m")
        self.assertEqual(exp_data["thinking"], "high")
        self.assertEqual(exp_data["matchedRole"], "deep-cheapest")
        self.assertEqual(exp_data["matchedPolicy"], "class:hard -> role:deep-cheapest")
        self.assertEqual(exp_data["pricingBasis"], "100k_in_10k_out_0_cache")
        self.assertTrue(exp_data["configDigest"].startswith("sha256:"))

        state = self.outcome(
            self.cli("run", "--read-only", "--class", "hard", "--name", "route-hard", "check")
        )
        meta = json.loads((Path(state["dir"]) / "meta.json").read_text())
        self.assertEqual(meta["modelName"], exp_data["alias"])
        self.assertEqual(meta["model"], exp_data["modelId"])
        self.assertEqual(meta["thinking"], exp_data["thinking"])
        self.assertEqual(meta["routeDecision"]["alias"], exp_data["alias"])
        self.assertEqual(meta["routeDecision"]["matchedPolicy"], exp_data["matchedPolicy"])
        self.assertEqual(meta["routeDecision"]["matchedRole"], exp_data["matchedRole"])
        self.assertEqual(meta["routeDecision"]["configDigest"], exp_data["configDigest"])
        self.assertAlmostEqual(
            meta["routeDecision"]["estimatedCostUsd"], exp_data["estimatedCostUsd"], places=6
        )

        # 2. With --image: both `route explain --class hard --image` and real `launch --class hard --image`
        # filter out text-only `text-cheap` and pick cheapest image-capable `vision-cheap`.
        img = self.work / "shot.png"
        img.write_bytes(b"\x89PNG\r\n\x1a\n")

        exp_img = self.cli("route", "explain", "--class", "hard", "--image", "--json", human=True)
        self.assertEqual(exp_img.returncode, 0, exp_img.stderr)
        exp_img_data = json.loads(exp_img.stdout)
        self.assertEqual(exp_img_data["alias"], "vision-cheap")
        self.assertEqual(exp_img_data["modelId"], "p/review-m")
        self.assertEqual(exp_img_data["thinking"], "high")

        self.fake_pi([fixtures.answer("ok img"), fixtures.SETTLED])
        state_img = self.outcome(
            self.cli(
                "run",
                "--read-only",
                "--class",
                "hard",
                "--image",
                str(img),
                "--name",
                "route-img",
                "inspect image",
            )
        )
        meta_img = json.loads((Path(state_img["dir"]) / "meta.json").read_text())
        self.assertEqual(meta_img["modelName"], exp_img_data["alias"])
        self.assertEqual(meta_img["model"], exp_img_data["modelId"])
        self.assertEqual(meta_img["thinking"], exp_img_data["thinking"])
        self.assertEqual(meta_img["routeDecision"]["alias"], exp_img_data["alias"])

    def test_class_role_fail_closed_on_no_eligible_candidate(self):
        cfg = self._route_config()
        cfg["classModels"]["design"] = {"role": "impossible"}
        self._write_user_config(cfg)
        self.fake_pi([fixtures.answer("should not run"), fixtures.SETTLED])

        # Real launch must fail closed with structured Chinese diagnostics
        res = self.cli("start", "--read-only", "--class", "design", "analyze", human=True)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("路由选型失败", res.stderr)
        self.assertIn("missing_capability", res.stderr)
        self.assertIn("text-cheap", res.stderr)

        # `route explain` reports matching failure code and candidate evaluations
        exp = self.cli("route", "explain", "--class", "design", "--json", human=True)
        self.assertEqual(exp.returncode, 1, exp.stdout + exp.stderr)
        data = json.loads(exp.stdout)
        self.assertFalse(data["ok"])
        self.assertEqual(data["error"]["code"], "no_eligible_candidate")
        self.assertEqual(len(data["evaluations"]), 2)
        self.assertEqual(data["evaluations"][0]["rejections"][0]["code"], "missing_capability")

    def test_route_explain_candidate_comparison_json_and_text(self):
        self._write_user_config(self._route_config())

        # Eligible candidate (`vision-expensive`) vs production (`text-cheap`)
        res_ok = self.cli(
            "route",
            "explain",
            "--class",
            "hard",
            "--candidate",
            "vision-expensive",
            "--json",
            human=True,
        )
        self.assertEqual(res_ok.returncode, 0, res_ok.stderr)
        data_ok = json.loads(res_ok.stdout)
        self.assertTrue(data_ok["production"]["eligible"])
        self.assertTrue(data_ok["candidate"]["eligible"])
        self.assertEqual(data_ok["comparison"]["productionAlias"], "text-cheap")
        self.assertEqual(data_ok["comparison"]["candidateAlias"], "vision-expensive")
        self.assertTrue(data_ok["comparison"]["candidateEligible"])
        self.assertAlmostEqual(data_ok["comparison"]["productionEstimatedCostUsd"], 0.14, places=6)
        self.assertAlmostEqual(data_ok["comparison"]["candidateEstimatedCostUsd"], 0.70, places=6)
        self.assertAlmostEqual(data_ok["comparison"]["costDeltaUsd"], 0.56, places=6)
        self.assertAlmostEqual(data_ok["comparison"]["costRatio"], 5.0, places=4)
        self.assertEqual(data_ok["comparison"]["pricingBasis"], "100k_in_10k_out_0_cache")

        # Ineligible candidate (`text-cheap` under `--image` constraint)
        res_rej = self.cli(
            "route",
            "explain",
            "--class",
            "hard",
            "--image",
            "--candidate",
            "text-cheap",
            "--json",
            human=True,
        )
        self.assertEqual(res_rej.returncode, 0, res_rej.stderr)
        data_rej = json.loads(res_rej.stdout)
        self.assertTrue(data_rej["production"]["eligible"])
        self.assertFalse(data_rej["candidate"]["eligible"])
        self.assertFalse(data_rej["comparison"]["candidateEligible"])
        self.assertEqual(
            data_rej["candidate"]["evaluations"][0]["rejections"][0]["code"],
            "missing_modality",
        )

        # Text output shows unknown pricing clearly when candidate has no price
        res_txt = self.cli(
            "route",
            "explain",
            "--class",
            "design",
            "--candidate",
            "no-price-model",
            human=True,
        )
        self.assertEqual(res_txt.returncode, 0, res_txt.stderr)
        self.assertIn("路由决策", res_txt.stdout)
        self.assertIn("候选对比（--candidate no-price-model）", res_txt.stdout)
        self.assertIn("100k_in_10k_out_0_cache", res_txt.stdout)
        self.assertIn("unknown", res_txt.stdout)

    def test_design_paths_inference_routes_through_role_resolver(self):
        subprocess.run(["git", "init", "-q"], cwd=self.work, check=True)
        self._write_user_config(self._route_config())
        (self.work / "ui").mkdir(parents=True, exist_ok=True)
        (self.work / "ui" / "app.tsx").write_text("export const App = () => null;\n")
        (self.work / ".delegate.json").write_text(json.dumps({"designPaths": ["ui/"]}))
        self.fake_pi([fixtures.answer("design done"), fixtures.SETTLED])

        state = self.outcome(
            self.cli("run", "--read-only", "--name", "design-infer", "review ui/app.tsx layout")
        )
        meta = json.loads((Path(state["dir"]) / "meta.json").read_text())
        self.assertEqual(meta["class"], "design")
        # `design-vision` requires modality=image -> skips `text-cheap` and selects `vision-cheap`
        self.assertEqual(meta["modelName"], "vision-cheap")
        self.assertEqual(meta["model"], "p/review-m")
        self.assertEqual(meta["thinking"], "high")
        self.assertEqual(meta["routeDecision"]["matchedRole"], "design-vision")
        self.assertEqual(meta["routeDecision"]["matchedPolicy"], "class:design -> role:design-vision")

    def test_route_explain_tier_matches_real_tier_launch_including_config_digest(self):
        self._write_user_config(self._route_config())
        self.fake_pi([fixtures.answer("tier ok"), fixtures.SETTLED])

        exp = self.cli("route", "explain", "--tier", "review", "--json", human=True)
        self.assertEqual(exp.returncode, 0, exp.stderr)
        exp_data = json.loads(exp.stdout)
        self.assertTrue(exp_data["ok"])
        self.assertEqual(exp_data["alias"], "vision-cheap")
        self.assertEqual(exp_data["modelId"], "p/review-m")
        self.assertEqual(exp_data["matchedPolicy"], "tier:review")

        state = self.outcome(
            self.cli("run", "--read-only", "--tier", "review", "--name", "tier-check", "inspect")
        )
        meta = json.loads((Path(state["dir"]) / "meta.json").read_text())
        self.assertEqual(meta["modelName"], exp_data["alias"])
        self.assertEqual(meta["model"], exp_data["modelId"])
        self.assertEqual(meta["thinking"], exp_data["thinking"])
        self.assertEqual(meta["routeDecision"]["alias"], exp_data["alias"])
        self.assertEqual(meta["routeDecision"]["modelId"], exp_data["modelId"])
        self.assertEqual(meta["routeDecision"]["matchedPolicy"], exp_data["matchedPolicy"])
        self.assertEqual(meta["routeDecision"]["configDigest"], exp_data["configDigest"])

    def test_route_explain_tier_uses_machine_slot_concurrency_and_ignores_waiting(self):
        cfg = self._route_config()
        cfg["tiers"]["review"] = [
            {"model": "vision-expensive", "maxActive": 1, "overflow": "next"},
            "vision-cheap",
        ]
        self._write_user_config(cfg)

        # Create a live active run from ANOTHER repo registered in machine-wide state_dir `.slot`.
        other_run = self.work / "other-repo" / ".local" / "run" / "delegate" / "20261215-150000-other"
        other_run.mkdir(parents=True, exist_ok=True)
        (other_run / "meta.json").write_text(
            json.dumps({"run": "20261215-150000-other", "model": "p/write-m", "mode": "read-only"})
        )
        # Use current test process PID so `agent_alive` / `state` sees it as active.
        (other_run / "supervisor.pid").write_text(str(os.getpid()))
        slots_dir = Path(self.env["XDG_STATE_HOME"]) / "delegate"
        slots_dir.mkdir(parents=True, exist_ok=True)
        (slots_dir / "other-run.slot").write_text(str(other_run))

        # 1. Cross-repo active slot fills maxActive=1 -> `route explain` overflows to `vision-cheap`.
        exp_full = self.cli("route", "explain", "--tier", "review", "--json", human=True)
        self.assertEqual(exp_full.returncode, 0, exp_full.stderr)
        data_full = json.loads(exp_full.stdout)
        self.assertEqual(data_full["alias"], "vision-cheap")
        self.assertEqual(data_full["modelId"], "p/review-m")
        self.assertEqual(
            data_full["evaluations"][0]["rejections"][0]["code"], "capacity_full"
        )

        # 2. Marking that run as `.waiting` excludes it from active machine concurrency.
        (other_run / ".waiting").write_text("")
        exp_wait = self.cli("route", "explain", "--tier", "review", "--json", human=True)
        self.assertEqual(exp_wait.returncode, 0, exp_wait.stderr)
        data_wait = json.loads(exp_wait.stdout)
        self.assertEqual(data_wait["alias"], "vision-expensive")
        self.assertEqual(data_wait["modelId"], "p/write-m")

        # 3. Replacing `.waiting` with `.scouting` also excludes it from active concurrency.
        (other_run / ".waiting").unlink()
        (other_run / ".scouting").write_text("")
        exp_scout = self.cli("route", "explain", "--tier", "review", "--json", human=True)
        self.assertEqual(exp_scout.returncode, 0, exp_scout.stderr)
        data_scout = json.loads(exp_scout.stdout)
        self.assertEqual(data_scout["alias"], "vision-expensive")
        self.assertEqual(data_scout["modelId"], "p/write-m")


if __name__ == "__main__":
    unittest.main()
