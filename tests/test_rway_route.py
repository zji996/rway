import json
import os
import subprocess
import sys
import time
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
            ("route", "promote", "--help"),
            ("route", "rollback", "--help"),
            ("help", "route"),
        ):
            res = self.cli(*args, human=True)
            self.assertEqual(res.returncode, 0, f"{args}: {res.stderr}")
            self.assertIn("explain", res.stdout)
            self.assertIn("promote", res.stdout)
            self.assertIn("rollback", res.stdout)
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

    def _promote_config(self) -> dict:
        return {
            "thinking": "medium",
            "models": {
                "m-primary": {
                    "model": "p/scout-m",
                    "cost": "main",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "contextTokens": 200000,
                    "price": {"input": 3.0, "output": 12.0},
                    "autoEscalate": True,
                },
                "m-next": {
                    "model": "p/write-m",
                    "cost": "main",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "contextTokens": 256000,
                    "price": {"input": 2.5, "output": 10.0},
                    "autoEscalate": True,
                },
                "m-new": {
                    "model": "p/review-m",
                    "cost": "low",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "contextTokens": 256000,
                    "price": {"input": 1.5, "output": 6.0},
                    "autoEscalate": True,
                },
                "m-no-deep": {
                    "model": "p/m-nodeep",
                    "cost": "low",
                    "capabilities": ["code"],
                    "modalities": ["text", "image"],
                    "contextTokens": 200000,
                    "price": {"input": 1.0, "output": 4.0},
                    "autoEscalate": True,
                },
                "m-expensive": {
                    "model": "p/m-exp",
                    "cost": "high",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "contextTokens": 200000,
                    "price": {"input": 25.0, "output": 100.0},
                    "autoEscalate": True,
                },
                "m-no-escalate": {
                    "model": "p/m-noesc",
                    "cost": "main",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "contextTokens": 200000,
                    "price": {"input": 2.0, "output": 8.0},
                    "autoEscalate": False,
                },
            },
            "roles": {
                "deep-work": {
                    "candidates": ["m-primary", "m-next"],
                    "require": ["deep"],
                    "modalities": ["image"],
                    "minContextTokens": 128000,
                    "maxCost": "main",
                    "prefer": "ordered",
                },
                "high-risk-audit": {
                    "candidates": ["m-primary"],
                    "require": ["deep"],
                    "maxCost": "main",
                    "prefer": "ordered",
                },
                "rework-role": {
                    "candidates": ["m-primary"],
                    "require": ["deep"],
                    "maxCost": "main",
                    "prefer": "ordered",
                },
            },
            "tiers": {
                "scout": "m-primary",
                "review": "m-primary",
                "write": "m-primary",
            },
            "classModels": {
                "hard": {"role": "deep-work"},
            },
            "review": {
                "enabled": True,
                "highRiskModel": {"role": "high-risk-audit"},
                "reworkModel": {"role": "rework-role"},
            },
        }

    def test_route_promote_dry_run_idempotent_and_rollback(self):
        cfg_path = self.work / "isolated-config" / "config.json"
        cfg_path.parent.mkdir(parents=True, exist_ok=True)
        raw_before = json.dumps(self._promote_config(), indent=2) + "\n"
        cfg_path.write_text(raw_before)
        snap_path = cfg_path.parent / "route-rollback.json"

        # 1. `--dry-run` is strictly read-only and creates no snapshot.
        dry = self.cli(
            "route", "promote", "deep-work", "m-new",
            "--config", str(cfg_path), "--dry-run", "--json",
            human=True,
        )
        self.assertEqual(dry.returncode, 0, dry.stderr)
        dry_data = json.loads(dry.stdout)
        self.assertTrue(dry_data["ok"])
        self.assertEqual(dry_data["mode"], "dry-run")
        self.assertFalse(dry_data["changed"])
        self.assertFalse(dry_data["snapshotWritten"])
        self.assertEqual(dry_data["afterCandidates"], ["m-new", "m-primary", "m-next"])
        self.assertEqual(cfg_path.read_text(), raw_before)
        self.assertFalse(snap_path.exists())

        # 2. Real promote inserts `m-new` at index 0 and writes single rollback snapshot.
        prom = self.cli(
            "route", "promote", "deep-work", "m-new",
            "--config", str(cfg_path), "--json",
            human=True,
        )
        self.assertEqual(prom.returncode, 0, prom.stderr)
        prom_data = json.loads(prom.stdout)
        self.assertTrue(prom_data["ok"])
        self.assertTrue(prom_data["changed"])
        self.assertTrue(prom_data["snapshotWritten"])
        self.assertFalse(prom_data["alreadyPrimary"])
        self.assertEqual(prom_data["beforeCandidates"], ["m-primary", "m-next"])
        self.assertEqual(prom_data["afterCandidates"], ["m-new", "m-primary", "m-next"])
        self.assertNotEqual(prom_data["beforeDigest"], prom_data["afterDigest"])

        after_cfg = json.loads(cfg_path.read_text())
        self.assertEqual(after_cfg["roles"]["deep-work"]["candidates"], ["m-new", "m-primary", "m-next"])
        self.assertTrue(snap_path.exists())
        snap_raw_first = snap_path.read_text()

        # 3. Re-promoting `m-new` is idempotent: reports alreadyPrimary and does NOT overwrite snapshot.
        idem = self.cli(
            "route", "promote", "deep-work", "m-new",
            "--config", str(cfg_path), "--json",
            human=True,
        )
        self.assertEqual(idem.returncode, 0, idem.stderr)
        idem_data = json.loads(idem.stdout)
        self.assertTrue(idem_data["ok"])
        self.assertTrue(idem_data["alreadyPrimary"])
        self.assertFalse(idem_data["changed"])
        self.assertFalse(idem_data["snapshotWritten"])
        self.assertEqual(snap_path.read_text(), snap_raw_first)

        # 4. Rollback `--dry-run` validates digest without mutating config or snapshot.
        rb_dry = self.cli(
            "route", "rollback", "--config", str(cfg_path), "--dry-run", "--json", human=True
        )
        self.assertEqual(rb_dry.returncode, 0, rb_dry.stderr)
        rb_dry_data = json.loads(rb_dry.stdout)
        self.assertTrue(rb_dry_data["ok"])
        self.assertEqual(rb_dry_data["mode"], "dry-run")
        self.assertFalse(rb_dry_data["restored"])
        self.assertTrue(snap_path.exists())

        # 5. Real rollback restores exact original bytes and consumes snapshot.
        rb = self.cli("route", "rollback", "--config", str(cfg_path), "--json", human=True)
        self.assertEqual(rb.returncode, 0, rb.stderr)
        rb_data = json.loads(rb.stdout)
        self.assertTrue(rb_data["ok"])
        self.assertTrue(rb_data["restored"])
        self.assertTrue(rb_data["snapshotConsumed"])
        self.assertEqual(rb_data["restoredDigest"], prom_data["beforeDigest"])
        self.assertEqual(cfg_path.read_text(), raw_before)
        self.assertFalse(snap_path.exists())

        # 6. Second rollback fails closed (snapshot already consumed).
        rb2 = self.cli("route", "rollback", "--config", str(cfg_path), "--json", human=True)
        self.assertEqual(rb2.returncode, 1, rb2.stdout + rb2.stderr)
        rb2_data = json.loads(rb2.stdout)
        self.assertFalse(rb2_data["ok"])
        self.assertEqual(rb2_data["code"], "snapshot_missing")

    def test_route_promote_fail_closed_on_ineligible_candidates(self):
        cfg_path = self.work / "fail-closed-config" / "config.json"
        cfg_path.parent.mkdir(parents=True, exist_ok=True)
        raw_before = json.dumps(self._promote_config(), indent=2) + "\n"
        cfg_path.write_text(raw_before)
        snap_path = cfg_path.parent / "route-rollback.json"

        cases = [
            ("deep-work", "m-no-deep", "no_eligible_candidate", "missing_capability"),
            ("deep-work", "m-expensive", "no_eligible_candidate", "exceeds_max_cost"),
            ("high-risk-audit", "m-no-escalate", "auto_escalate_denied", "auto_escalate_not_allowed"),
            ("rework-role", "m-no-escalate", "auto_escalate_denied", "auto_escalate_not_allowed"),
        ]
        for role, alias, expected_code, expected_rej in cases:
            res = self.cli(
                "route", "promote", role, alias,
                "--config", str(cfg_path), "--json",
                human=True,
            )
            self.assertEqual(res.returncode, 1, f"{role}/{alias}: {res.stdout} {res.stderr}")
            data = json.loads(res.stdout)
            self.assertFalse(data["ok"])
            self.assertEqual(data["code"], expected_code)
            self.assertEqual(data["evaluations"][0]["rejections"][0]["code"], expected_rej)
            # Config bytes untouched and no snapshot written
            self.assertEqual(cfg_path.read_text(), raw_before)
            self.assertFalse(snap_path.exists())

    def test_route_rollback_refuses_overwrite_on_concurrent_edit(self):
        cfg_path = self.work / "concurrent-config" / "config.json"
        cfg_path.parent.mkdir(parents=True, exist_ok=True)
        cfg_path.write_text(json.dumps(self._promote_config(), indent=2) + "\n")

        prom = self.cli(
            "route", "promote", "deep-work", "m-next",
            "--config", str(cfg_path), "--json",
            human=True,
        )
        self.assertEqual(prom.returncode, 0, prom.stderr)

        # External manual edit after promote
        edited = json.loads(cfg_path.read_text())
        edited["thinking"] = "high"
        edited_raw = json.dumps(edited, indent=2) + "\n"
        cfg_path.write_text(edited_raw)

        # Rollback MUST refuse to overwrite and report digest drift
        rb = self.cli("route", "rollback", "--config", str(cfg_path), "--json", human=True)
        self.assertEqual(rb.returncode, 1, rb.stdout + rb.stderr)
        rb_data = json.loads(rb.stdout)
        self.assertFalse(rb_data["ok"])
        self.assertEqual(rb_data["code"], "config_digest_mismatch")
        self.assertNotEqual(rb_data["expectedDigest"], rb_data["currentDigest"])
        # External edit preserved intact
        self.assertEqual(cfg_path.read_text(), edited_raw)
        self.assertTrue((cfg_path.parent / "route-rollback.json").exists())

    def test_route_promote_and_rollback_isolate_inflight_runs(self):
        self._write_user_config(self._promote_config())
        self.fake_pi([fixtures.answer("first run"), fixtures.SETTLED])

        # 1. Launch run #1 before promote -> selects `m-primary` (p/scout-m)
        state1 = self.outcome(
            self.cli("run", "--read-only", "--class", "hard", "--name", "inflight-1", "task 1")
        )
        meta1_path = Path(state1["dir"]) / "meta.json"
        meta1_before = meta1_path.read_text()
        meta1_json = json.loads(meta1_before)
        self.assertEqual(meta1_json["modelName"], "m-primary")
        self.assertEqual(meta1_json["model"], "p/scout-m")
        digest_before = meta1_json["routeDecision"]["configDigest"]

        # 2. Promote `m-next` (p/write-m) on user default config
        prom = self.cli("route", "promote", "deep-work", "m-next", "--json", human=True)
        self.assertEqual(prom.returncode, 0, prom.stderr)
        self.assertTrue(json.loads(prom.stdout)["changed"])

        # Run #1's persisted meta.json is completely unchanged
        self.assertEqual(meta1_path.read_text(), meta1_before)

        # 3. New run #2 immediately uses promoted `m-next` (p/write-m)
        self.fake_pi([fixtures.answer("second run"), fixtures.SETTLED])
        state2 = self.outcome(
            self.cli("run", "--read-only", "--class", "hard", "--name", "after-promote", "task 2")
        )
        meta2_path = Path(state2["dir"]) / "meta.json"
        meta2_before = meta2_path.read_text()
        meta2_json = json.loads(meta2_before)
        self.assertEqual(meta2_json["modelName"], "m-next")
        self.assertEqual(meta2_json["model"], "p/write-m")
        self.assertNotEqual(meta2_json["routeDecision"]["configDigest"], digest_before)

        # 4. Rollback -> run #1 and run #2 meta.json both remain untouched; new run #3 reverts to `m-primary`
        rb = self.cli("route", "rollback", "--json", human=True)
        self.assertEqual(rb.returncode, 0, rb.stderr)
        self.assertTrue(json.loads(rb.stdout)["restored"])
        self.assertEqual(meta1_path.read_text(), meta1_before)
        self.assertEqual(meta2_path.read_text(), meta2_before)

        self.fake_pi([fixtures.answer("third run"), fixtures.SETTLED])
        state3 = self.outcome(
            self.cli("run", "--read-only", "--class", "hard", "--name", "after-rollback", "task 3")
        )
        meta3_json = json.loads((Path(state3["dir"]) / "meta.json").read_text())
        self.assertEqual(meta3_json["modelName"], "m-primary")
        self.assertEqual(meta3_json["model"], "p/scout-m")
        self.assertEqual(meta3_json["routeDecision"]["configDigest"], digest_before)

    def test_model_cooldown_failover_fail_closed_expiry_and_isolation(self):
        self._write_user_config(self._route_config())
        now = int(time.time())
        isolated_state = self.work / "isolated-state"
        isolated_state.mkdir(parents=True, exist_ok=True)
        cd_file = isolated_state / "model-cooldowns.json"

        # 1. Active cooldown on `p/scout-m` (text-cheap) -> `route explain --state-dir` skips it
        #    and selects next cheapest eligible candidate (`vision-cheap` = p/review-m).
        cd_file.write_text(
            json.dumps(
                {
                    "version": 1,
                    "entries": [
                        {
                            "backend": "pi",
                            "account": "default",
                            "scope": "model",
                            "target": "p/scout-m",
                            "untilEpoch": now + 90,
                            "recordedAtEpoch": now,
                            "retryAfterSeconds": 90,
                            "reason": "HTTP 429 Too Many Requests",
                        }
                    ],
                }
            )
        )
        exp = self.cli(
            "route",
            "explain",
            "--state-dir",
            str(isolated_state),
            "--role",
            "deep-cheapest",
            "--json",
            human=True,
        )
        self.assertEqual(exp.returncode, 0, exp.stdout + exp.stderr)
        data = json.loads(exp.stdout)
        self.assertTrue(data["ok"])
        self.assertEqual(data["alias"], "vision-cheap")
        self.assertEqual(data["modelId"], "p/review-m")
        eval0 = data["evaluations"][0]
        self.assertEqual(eval0["alias"], "text-cheap")
        self.assertEqual(eval0["outcome"], "rejected")
        self.assertEqual(eval0["rejections"][0]["code"], "cooldown_active")
        self.assertGreater(eval0["cooldownRemainingSeconds"], 0)

        # 2. All 3 candidates in `deep-cheapest` cooled down -> fail-closed with earliest recovery
        cd_file.write_text(
            json.dumps(
                {
                    "version": 1,
                    "entries": [
                        {
                            "backend": "pi",
                            "account": "default",
                            "scope": "model",
                            "target": "p/scout-m",
                            "untilEpoch": now + 120,
                            "recordedAtEpoch": now,
                            "retryAfterSeconds": 120,
                            "reason": "HTTP 429",
                        },
                        {
                            "backend": "pi",
                            "account": "default",
                            "scope": "model",
                            "target": "p/write-m",
                            "untilEpoch": now + 60,
                            "recordedAtEpoch": now,
                            "retryAfterSeconds": 60,
                            "reason": "HTTP 429",
                        },
                        {
                            "backend": "pi",
                            "account": "default",
                            "scope": "model",
                            "target": "p/review-m",
                            "untilEpoch": now + 95,
                            "recordedAtEpoch": now,
                            "retryAfterSeconds": 95,
                            "reason": "HTTP 429",
                        },
                    ],
                }
            )
        )
        exp_all = self.cli(
            "route",
            "explain",
            "--state-dir",
            str(isolated_state),
            "--role",
            "deep-cheapest",
            "--json",
            human=True,
        )
        self.assertEqual(exp_all.returncode, 1, exp_all.stdout + exp_all.stderr)
        all_data = json.loads(exp_all.stdout)
        self.assertFalse(all_data["ok"])
        self.assertEqual(all_data["error"]["code"], "all_candidates_in_cooldown")
        self.assertGreater(all_data["error"]["earliestRecoverySeconds"], 0)
        self.assertLessEqual(all_data["error"]["earliestRecoverySeconds"], 60)

        # 3. Expired cooldown -> automatically recovers and picks `text-cheap` again
        cd_file.write_text(
            json.dumps(
                {
                    "version": 1,
                    "entries": [
                        {
                            "backend": "pi",
                            "account": "default",
                            "scope": "model",
                            "target": "p/scout-m",
                            "untilEpoch": now - 5,
                            "recordedAtEpoch": now - 95,
                            "retryAfterSeconds": 90,
                            "reason": "HTTP 429 expired",
                        }
                    ],
                }
            )
        )
        exp_rec = self.cli(
            "route",
            "explain",
            "--state-dir",
            str(isolated_state),
            "--role",
            "deep-cheapest",
            "--json",
            human=True,
        )
        self.assertEqual(exp_rec.returncode, 0, exp_rec.stdout + exp_rec.stderr)
        self.assertEqual(json.loads(exp_rec.stdout)["alias"], "text-cheap")

        # 4. Cross-backend / cross-account cooldowns never collateral-damage healthy `pi` candidates
        cd_file.write_text(
            json.dumps(
                {
                    "version": 1,
                    "entries": [
                        {
                            "backend": "codex",
                            "account": "default",
                            "scope": "model",
                            "target": "p/scout-m",
                            "untilEpoch": now + 180,
                            "recordedAtEpoch": now,
                            "retryAfterSeconds": 180,
                            "reason": "wrong backend",
                        },
                        {
                            "backend": "pi",
                            "account": "other-acct",
                            "scope": "model",
                            "target": "p/scout-m",
                            "untilEpoch": now + 180,
                            "recordedAtEpoch": now,
                            "retryAfterSeconds": 180,
                            "reason": "wrong account",
                        },
                    ],
                }
            )
        )
        exp_iso = self.cli(
            "route",
            "explain",
            "--state-dir",
            str(isolated_state),
            "--role",
            "deep-cheapest",
            "--json",
            human=True,
        )
        self.assertEqual(exp_iso.returncode, 0, exp_iso.stdout + exp_iso.stderr)
        self.assertEqual(json.loads(exp_iso.stdout)["alias"], "text-cheap")

    def test_supervise_records_429_cooldown_and_ignores_500(self):
        self._write_user_config(self._promote_config())
        self.env["DELEGATE_RESUME_BACKOFF"] = "0"
        state_dir = Path(self.env["XDG_STATE_HOME"]) / "delegate"
        cd_path = state_dir / "model-cooldowns.json"

        # 1. HTTP 500 failure must NEVER write a model cooldown
        self.fake_pi(
            [],
            pre='printf "HTTP 500 Internal Server Error\\n" >&2; exit 1',
        )
        res_500 = self.cli("run", "--read-only", "--class", "hard", "--name", "err-500", "task 500")
        self.assertNotEqual(res_500.returncode, 0)
        self.assertFalse(cd_path.exists(), "500 error must not create model-cooldowns.json")

        # 2. HTTP 429 + Retry-After: 90 failure MUST record scoped cooldown for `p/scout-m`
        self.fake_pi(
            [],
            pre='printf "HTTP 429 Too Many Requests\\nRetry-After: 90\\n" >&2; exit 1',
        )
        res_429 = self.cli("run", "--read-only", "--class", "hard", "--name", "err-429", "task 429")
        self.assertNotEqual(res_429.returncode, 0)
        self.assertTrue(cd_path.exists(), "429 error must persist model-cooldowns.json")
        cd_doc = json.loads(cd_path.read_text())
        self.assertEqual(len(cd_doc["entries"]), 1)
        entry = cd_doc["entries"][0]
        self.assertEqual(entry["backend"], "pi")
        self.assertEqual(entry["account"], "default")
        self.assertEqual(entry["scope"], "model")
        self.assertEqual(entry["target"], "p/scout-m")
        self.assertEqual(entry["retryAfterSeconds"], 90)

        # 3. Next launch on the same role automatically skips cooled `m-primary` and runs `m-next`
        self.fake_pi([fixtures.answer("recovered on fallback"), fixtures.SETTLED])
        state_next = self.outcome(
            self.cli("run", "--read-only", "--class", "hard", "--name", "after-429", "task ok")
        )
        meta_next = json.loads((Path(state_next["dir"]) / "meta.json").read_text())
        self.assertEqual(meta_next["modelName"], "m-next")
        self.assertEqual(meta_next["model"], "p/write-m")
        self.assertEqual(meta_next["routeDecision"]["alias"], "m-next")


if __name__ == "__main__":
    unittest.main()
