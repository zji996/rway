"""Integration tests for W535 Phase 1: `rway gpu` table, PCI verification, single-card lanes,
localhost direct execution, remote slice/MemoryMax/CPUQuota fail-closed isolation, dynamic
same-host fallback, and legacy `remote.host` backwards compatibility."""
import json
import os
import shlex
import shutil
import subprocess
import sys
import time
import unittest
from pathlib import Path

import test_delegate as fixtures

FIXTURE_DIR = Path(__file__).resolve().parent / "fixtures" / "nvidia-smi-615.71.09"


def _stop_proc(proc, release_path=None):
    if release_path is not None:
        release_path.touch()
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


class DelegateGpuTests(unittest.TestCase):
    fake_pi = fixtures.DelegateTests.fake_pi
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome
    repo = fixtures.DelegateTests.repo
    user_config = fixtures.DelegateTests.user_config

    def setUp(self):
        fixtures.DelegateTests.setUp(self)
        self.gpu_status_file = self.work / "gpu-status.json"
        self.env["DELEGATE_GPU_STATUS_FILE"] = str(self.gpu_status_file)
        self.remote = self.work / "remote-home"
        self.remote.mkdir()
        (self.remote / "bin").mkdir()
        self.local_calls = self.work / "local-python-calls.jsonl"
        self.remote_calls = self.work / "remote-python-calls.jsonl"
        self.ssh_calls = self.work / "ssh-calls.log"
        self.systemd_calls = self.work / "systemd-calls.jsonl"

    def _install_fake_nvidia_smi(self, target_dir: Path, gpu_csv: str, apps_csv: str = ""):
        smi = target_dir / "nvidia-smi"
        smi.write_text(
            f"#!{sys.executable}\n"
            f"import sys\n"
            f"args = ' '.join(sys.argv[1:])\n"
            f"gpu_csv = {gpu_csv!r}\n"
            f"apps_csv = {apps_csv!r}\n"
            f"if '--query-compute-apps=' in args:\n"
            f"    sys.stdout.write(apps_csv)\n"
            f"elif '--query-gpu=index,pci.bus_id' in args and 'memory.total' not in args:\n"
            f"    for line in gpu_csv.splitlines():\n"
            f"        cols = [c.strip() for c in line.split(',')]\n"
            f"        if len(cols) >= 2:\n"
            f"            print(f'{{cols[0]}}, {{cols[1]}}')\n"
            f"elif '--query-gpu=' in args:\n"
            f"    sys.stdout.write(gpu_csv)\n"
            f"else:\n"
            f"    sys.exit(2)\n"
        )
        smi.chmod(0o755)
        return smi

    def _install_fake_local_python(self):
        py = self.bin / "python"
        py.write_text(
            f"#!{sys.executable}\n"
            f"import json, os, sys, time\n"
            f"from pathlib import Path\n"
            f"with open({str(self.local_calls)!r}, 'a') as f:\n"
            f"    f.write(json.dumps({{'argv': sys.argv[1:], 'cwd': os.getcwd(), "
            f"'CUDA_DEVICE_ORDER': os.environ.get('CUDA_DEVICE_ORDER'), "
            f"'CUDA_VISIBLE_DEVICES': os.environ.get('CUDA_VISIBLE_DEVICES'), "
            f"'DELEGATE_GPU_NODE': os.environ.get('DELEGATE_GPU_NODE'), "
            f"'VIRTUAL_ENV': os.environ.get('VIRTUAL_ENV'), "
            f"'HF_TOKEN': os.environ.get('HF_TOKEN'), "
            f"'META_CUSTOM': os.environ.get('META_CUSTOM')}}) + '\\n')\n"
            f"if sys.argv[1:2] == ['--version']:\n"
            f"    print('Python 3.12 fake')\n"
            f"    sys.exit(0)\n"
            f"print('local-python-ok:' + ' '.join(sys.argv[1:]))\n"
        )
        py.chmod(0o755)

    def _install_fake_ssh_and_rsync(self, allowed_hosts=("gpu-box", "ci"), fail_if_called=False):
        ssh = self.bin / "ssh"
        if fail_if_called:
            ssh.write_text(
                f"#!{sys.executable}\n"
                f"import sys\n"
                f"with open({str(self.ssh_calls)!r}, 'a') as f: f.write(repr(sys.argv[1:]) + '\\n')\n"
                f"print('ssh should not be called for localhost GPU', file=sys.stderr)\n"
                f"sys.exit(99)\n"
            )
            ssh.chmod(0o755)
            return

        ssh.write_text(
            f"#!{sys.executable}\n"
            f"import os, sys\n"
            f"with open({str(self.ssh_calls)!r}, 'a') as f: f.write(repr(sys.argv[1:]) + '\\n')\n"
            f"assert sys.argv[-2] in {tuple(allowed_hosts)!r}, sys.argv\n"
            f"os.environ['HOME'] = {str(self.remote)!r}\n"
            f"os.environ['PATH'] = {str(self.remote / 'bin')!r} + ':/usr/bin:/bin'\n"
            f"os.execv('/bin/sh', ['sh', '-c', sys.argv[-1]])\n"
        )
        ssh.chmod(0o755)

        real_rsync = shutil.which("rsync")
        if not real_rsync:
            self.skipTest("rsync required")
        rsync = self.bin / "rsync"
        prefixes = "".join(f".removeprefix({(h + ':')!r})" for h in allowed_hosts)
        rsync.write_text(
            f"#!{sys.executable}\n"
            f"import os, sys\n"
            f"a = sys.argv[1:]\n"
            f"if '-e' in a:\n"
            f"    i = a.index('-e')\n"
            f"    del a[i:i+2]\n"
            f"a = [s{prefixes} for s in a]\n"
            f"os.execv({real_rsync!r}, ['rsync', *a])\n"
        )
        rsync.chmod(0o755)

    def _install_fake_systemd_run(self, target_dir: Path, fail_flag: Path = None, use_env_override: bool = False):
        sd = target_dir / "systemd-run"
        base_path = "/usr/bin:/bin" if use_env_override else f"{str(self.remote / 'bin')}:/usr/bin:/bin"
        sd.write_text(
            f"#!{sys.executable}\n"
            f"import json, os, sys\n"
            f"from pathlib import Path\n"
            f"with open({str(self.systemd_calls)!r}, 'a') as f:\n"
            f"    f.write(json.dumps(sys.argv[1:]) + '\\n')\n"
            f"flag = {str(fail_flag)!r} if {fail_flag is not None!r} else None\n"
            f"if flag and Path(flag).exists():\n"
            f"    print('Failed to connect to bus: No medium found', file=sys.stderr)\n"
            f"    sys.exit(1)\n"
            f"a = sys.argv[1:]\n"
            f"is_scope = False\n"
            f"explicit_env = {{}}\n"
            f"while a and a[0].startswith('-'):\n"
            f"    key = a.pop(0)\n"
            f"    if key == '--':\n"
            f"        break\n"
            f"    if key == '--scope':\n"
            f"        is_scope = True\n"
            f"    elif key == '-E':\n"
            f"        k, v = a.pop(0).split('=', 1)\n"
            f"        explicit_env[k] = v\n"
            f"    elif key.startswith('--working-directory='):\n"
            f"        os.chdir(key.split('=', 1)[1])\n"
            f"if not is_scope:\n"
            f"    # Simulate real systemd-run --user transient service: does NOT inherit caller env.\n"
            f"    orig_home = os.environ.get('HOME', '')\n"
            f"    os.environ.clear()\n"
            f"    os.environ['PATH'] = {base_path!r}\n"
            f"    if orig_home:\n"
            f"        os.environ['HOME'] = orig_home\n"
            f"os.environ.update(explicit_env)\n"
            f"os.execvp(a[0], a)\n"
        )
        sd.chmod(0o755)
        if use_env_override:
            self.env["DELEGATE_GPU_SYSTEMD_RUN_BIN"] = str(sd)
        else:
            ctl = target_dir / "systemctl"
            ctl.write_text("#!/bin/sh\nexit 0\n")
            ctl.chmod(0o755)

    def _install_fake_remote_python(self, hold_started: Path = None, hold_release: Path = None):
        py = self.remote / "bin/python"
        py.write_text(
            f"#!{sys.executable}\n"
            f"import json, os, sys, time\n"
            f"from pathlib import Path\n"
            f"with open({str(self.remote_calls)!r}, 'a') as f:\n"
            f"    f.write(json.dumps({{'argv': sys.argv[1:], 'cwd': os.getcwd(), "
            f"'CUDA_DEVICE_ORDER': os.environ.get('CUDA_DEVICE_ORDER'), "
            f"'CUDA_VISIBLE_DEVICES': os.environ.get('CUDA_VISIBLE_DEVICES'), "
            f"'DELEGATE_GPU_NODE': os.environ.get('DELEGATE_GPU_NODE')}}) + '\\n')\n"
            f"if 'hold-slot' in sys.argv[1:]:\n"
            f"    Path({str(hold_started)!r}).write_text(str(os.getpid()))\n"
            f"    while not Path({str(hold_release)!r}).exists():\n"
            f"        time.sleep(0.02)\n"
            f"    print('hold-done')\n"
            f"    sys.exit(0)\n"
            f"print('remote-python-ok:' + ' '.join(sys.argv[1:]))\n"
        )
        py.chmod(0o755)

    # ------------------------------------------------------------------
    # Test 1: Repository `.delegate.json` declaring `gpus` exits 2
    # ------------------------------------------------------------------
    def test_repo_config_gpus_rejected_exit_2_and_repo_gpu_prefs_allowed(self):
        repo = self.repo({"a.txt": "ok\n"})
        (repo / ".delegate.json").write_text(json.dumps({
            "gpus": [{"id": "bad-repo-gpu", "host": "localhost", "gpuIndex": 0}]
        }))
        res = self.cli("config", cwd=repo)
        self.assertEqual(res.returncode, 2, res.stdout + res.stderr)
        self.assertIn("gpus is forbidden in repository config", res.stderr)

        # Repository `gpu` preferences (no hosts/PCI) are valid
        (repo / ".delegate.json").write_text(json.dumps({
            "gpu": {
                "default": "off",
                "minVramGb": 20,
                "requireTags": ["bf16"],
                "preferTags": ["40gb"],
                "programs": ["python"],
                "light": ["python cpu_test.py"],
                "maxLight": 4,
            }
        }))
        ok = self.cli("config", cwd=repo)
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)
        parsed = json.loads(ok.stdout)
        self.assertEqual(parsed["gpu"]["minVramGb"], 20)

    # ------------------------------------------------------------------
    # Test 2: Unlisted `localhost:0` never appears in list/pick/status cache
    # ------------------------------------------------------------------
    def test_unlisted_local_gpu_never_exposed_or_picked(self):
        gpu_csv = (FIXTURE_DIR / "query-gpu.csv").read_text()
        # Make GPU 1 idle for picking while GPU 0 stays unlisted with RTX 3080
        idle_gpu1_csv = "\n".join([
            gpu_csv.splitlines()[0],
            "1, 00000000:C4:00.0, GPU-34c9e7bf-d69d-2fc3-5cdc-1e0cdf216ac1, NVIDIA CMP 170HX, 40960, 128, 0, 42, 30.00, 230.00",
        ]) + "\n"
        self._install_fake_nvidia_smi(self.bin, idle_gpu1_csv)
        self._install_fake_ssh_and_rsync(fail_if_called=True)
        self.user_config({
            "models": fixtures.REGISTERED_MODELS,
            "env": {"CUDA_DEVICE_ORDER": "PCI_BUS_ID", "CUDA_VISIBLE_DEVICES": ""},
            "gpus": [{
                "id": "local-170hx",
                "host": "localhost",
                "gpuIndex": 1,
                "pciBusId": "0000:c4:00.0",
                "name": "CMP 170HX",
                "vramGb": 40,
                "tags": ["bf16", "40gb", "local"],
            }],
        })
        repo = self.repo({"a.txt": "ok\n"})
        st = self.cli("gpu", "status", "--json", cwd=repo)
        self.assertEqual(st.returncode, 0, st.stdout + st.stderr)
        data = json.loads(st.stdout)
        self.assertEqual(data["total"], 1)
        self.assertEqual(data["gpus"][0]["id"], "local-170hx")
        self.assertEqual(data["gpus"][0]["actualPciBusId"], "0000:c4:00.0")
        self.assertFalse(data["gpus"][0]["pciMismatch"])
        self.assertNotIn("0000:81:00.0", st.stdout)
        self.assertNotIn("RTX 3080", st.stdout)
        self.assertFalse(self.ssh_calls.exists(), "localhost probe must never invoke ssh")

        # Cache file written cleanly as v2 and readable via --cached
        self.assertTrue(self.gpu_status_file.is_file())
        cached_doc = json.loads(self.gpu_status_file.read_text())
        self.assertEqual(cached_doc["schemaVersion"], 2)
        self.assertEqual(len(cached_doc["gpus"]), 1)

        st_cached = self.cli("gpu", "list", "--cached", cwd=repo, human=True)
        self.assertEqual(st_cached.returncode, 0, st_cached.stdout + st_cached.stderr)
        self.assertIn("local-170hx", st_cached.stdout)
        self.assertIn("缓存只读", st_cached.stdout)

        # Pick returns only local-170hx with CUDA_DEVICE_ORDER=PCI_BUS_ID & CUDA_VISIBLE_DEVICES=1
        pick = self.cli("gpu", "pick", cwd=repo, human=True)
        self.assertEqual(pick.returncode, 0, pick.stdout + pick.stderr)
        self.assertIn("ID=local-170hx", pick.stdout)
        self.assertIn("CUDA_DEVICE_ORDER=PCI_BUS_ID", pick.stdout)
        self.assertIn("CUDA_VISIBLE_DEVICES=1", pick.stdout)

        # L2 show card prints PCI check & L3 pointers
        show = self.cli("gpu", "show", "local-170hx", "--cached", cwd=repo, human=True)
        self.assertEqual(show.returncode, 0, show.stdout + show.stderr)
        self.assertIn("0000:c4:00.0（已核验一致）", show.stdout)
        self.assertIn("原文：", show.stdout)

    # ------------------------------------------------------------------
    # Test 3: Wrong PCI Bus ID fails closed (exit 75) in `gpu check` and `_gpu`
    # ------------------------------------------------------------------
    def test_pci_mismatch_fails_closed_exit_75_in_check_and_exec(self):
        gpu_csv = (FIXTURE_DIR / "query-gpu.csv").read_text()
        self._install_fake_nvidia_smi(self.bin, gpu_csv)
        self._install_fake_local_python()
        self.user_config({
            "models": fixtures.REGISTERED_MODELS,
            "gpus": [{
                "id": "local-170hx",
                "host": "localhost",
                "gpuIndex": 1,
                "pciBusId": "0000:99:00.0",
                "vramGb": 40,
                "programs": ["python"],
            }],
        })
        repo = self.repo({"a.txt": "ok\n"})
        chk = self.cli("gpu", "check", "--json", cwd=repo)
        self.assertEqual(chk.returncode, 75, chk.stdout + chk.stderr)
        parsed = json.loads(chk.stdout)
        self.assertFalse(parsed["ok"])
        self.assertFalse(parsed["checks"][0]["pciOk"])

        # Direct `_gpu` execution with mismatched PCI must also fail closed with exit 75
        fake_run = self.work / "fake-gpu-run"
        fake_run.mkdir()
        (fake_run / "meta.json").write_text(json.dumps({
            "run": "fake-gpu-run",
            "workdir": str(repo),
            "env": {"PATH": self.env["PATH"]},
            "gpu": {
                "id": "local-170hx",
                "host": "localhost",
                "local": True,
                "gpuIndex": 1,
                "pciBusId": "0000:99:00.0",
                "maxConcurrent": 1,
                "programs": ["python"],
                "light": [],
            },
        }))
        exec_res = self.cli("_gpu", str(fake_run), "python", "train.py", cwd=repo)
        self.assertEqual(exec_res.returncode, 75, exec_res.stdout + exec_res.stderr)
        self.assertIn("PCI Bus ID mismatch", exec_res.stderr)
        self.assertFalse(self.local_calls.exists(), "python must NOT execute on PCI mismatch")

    # ------------------------------------------------------------------
    # Test 4: drain / disable / --until expiry & external VRAM avoidance + colab hint
    # ------------------------------------------------------------------
    def test_admin_drain_disable_until_expiry_and_external_vram_avoidance(self):
        gpu_csv = (FIXTURE_DIR / "query-gpu.csv").read_text()
        apps_csv = (FIXTURE_DIR / "query-compute-apps.csv").read_text()
        # GPU 1 has 24918 / 40960 MiB used by external process -> external occupancy
        self._install_fake_nvidia_smi(self.bin, gpu_csv, apps_csv)
        self.user_config({
            "models": fixtures.REGISTERED_MODELS,
            "gpus": [{
                "id": "local-170hx",
                "host": "localhost",
                "gpuIndex": 1,
                "pciBusId": "0000:c4:00.0",
                "vramGb": 40,
                "tags": ["bf16", "40gb"],
            }],
        })
        repo = self.repo({"a.txt": "ok\n"})

        # External heavy VRAM blocks default pick (exit 1 + colab pick hint), --allow-shared permits
        st = json.loads(self.cli("gpu", "status", "--json", cwd=repo).stdout)
        self.assertEqual(st["gpus"][0]["state"], "external")

        blocked = self.cli("gpu", "pick", cwd=repo, human=True)
        self.assertEqual(blocked.returncode, 1, blocked.stdout + blocked.stderr)
        self.assertIn("外部进程占用显存", blocked.stderr)
        self.assertIn("colab pick", blocked.stderr)

        shared = self.cli("gpu", "pick", "--allow-shared", "--json", cwd=repo)
        self.assertEqual(shared.returncode, 0, shared.stdout + shared.stderr)
        self.assertEqual(json.loads(shared.stdout)["selected"]["id"], "local-170hx")

        # Now make GPU 1 idle and test drain / disable / enable / --until auto-expiry
        idle_csv = "1, 00000000:C4:00.0, GPU-34c9e7bf-d69d-2fc3-5cdc-1e0cdf216ac1, NVIDIA CMP 170HX, 40960, 128, 0, 42, 30.00, 230.00\n"
        self._install_fake_nvidia_smi(self.bin, idle_csv, "")

        dr = self.cli("gpu", "drain", "local-170hx", "--reason", "维护", "--until", "4h", "--json", cwd=repo)
        self.assertEqual(dr.returncode, 0, dr.stdout + dr.stderr)
        self.assertEqual(json.loads(dr.stdout)["mode"], "draining")

        pick_draining = self.cli("gpu", "pick", cwd=repo, human=True)
        self.assertEqual(pick_draining.returncode, 1)
        self.assertIn("排空中", pick_draining.stderr)

        # Enable restores ready
        en = self.cli("gpu", "enable", "local-170hx", cwd=repo, human=True)
        self.assertEqual(en.returncode, 0, en.stdout + en.stderr)
        self.assertEqual(self.cli("gpu", "pick", cwd=repo).returncode, 0)

        # Disable with an already-expired --until timestamp automatically restores enabled
        dis = self.cli("gpu", "disable", "local-170hx", "--reason", "短停", "--until", "2020-01-01T00:00:00Z", cwd=repo)
        self.assertEqual(dis.returncode, 0, dis.stdout + dis.stderr)
        st_after = json.loads(self.cli("gpu", "status", "--json", cwd=repo).stdout)
        self.assertEqual(st_after["gpus"][0]["state"], "ready")
        self.assertEqual(st_after["gpus"][0]["adminMode"], "enabled")

    # ------------------------------------------------------------------
    # Test 5A: Localhost direct execution (no SSH), systemd limit fail-closed 75,
    #          reply GPU inheritance, scoutFirst exemption
    # ------------------------------------------------------------------
    def test_localhost_gpu_direct_exec_no_ssh_reply_inherit_and_systemd_fail_closed(self):
        idle_csv = (
            "0, 00000000:81:00.0, GPU-0, NVIDIA GeForce RTX 3080, 20480, 12000, 0, 31, 10, 320\n"
            "1, 00000000:C4:00.0, GPU-1, NVIDIA CMP 170HX, 40960, 128, 0, 40, 25, 230\n"
        )
        self._install_fake_nvidia_smi(self.bin, idle_csv)
        self._install_fake_local_python()
        self._install_fake_ssh_and_rsync(fail_if_called=True)
        sd_fail = self.work / "sd-fail"
        sd_dir = self.work / "gpu-sd-bin"
        sd_dir.mkdir()
        self._install_fake_systemd_run(sd_dir, fail_flag=sd_fail, use_env_override=True)

        self.user_config({
            "models": fixtures.REGISTERED_MODELS,
            "env": {
                "CUDA_DEVICE_ORDER": "PCI_BUS_ID",
                "CUDA_VISIBLE_DEVICES": "",
                "META_CUSTOM": "from-meta-env",
            },
            "gpus": [{
                "id": "local-170hx",
                "host": "localhost",
                "gpuIndex": 1,
                "pciBusId": "0000:c4:00.0",
                "name": "CMP 170HX",
                "vramGb": 40,
                "tags": ["bf16", "40gb", "local"],
                "slice": "delegate-gpu.slice",
                "memoryMax": "48G",
                "cpuQuota": "1600%",
                "programs": ["python"],
                "light": ["python cpu_only.py"],
            }],
        })
        repo = self.repo({"a.txt": "old\n"})

        # gpu check passes locally without SSH and verifies systemd-run limits
        chk = self.cli("gpu", "check", cwd=repo, human=True)
        self.assertEqual(chk.returncode, 0, chk.stdout + chk.stderr)
        self.assertIn("systemd-run", chk.stdout)
        self.assertFalse(self.ssh_calls.exists())

        # Run write task bound to local-170hx with inline & caller env vars preserved through systemd-run
        self.env["VIRTUAL_ENV"] = "/tmp/fake-venv"
        self.fake_pi(
            [fixtures.answer("done"), fixtures.SETTLED],
            pre="HF_TOKEN=hf_inline_secret python train.py --step 1 && python cpu_only.py",
        )
        res = self.cli(
            "run", "--worktree", "--no-scout", "--workdir", repo,
            "--gpu", "local-170hx", "--accept", "python eval.py", "train on 170hx",
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        st = self.outcome(res)
        self.assertEqual(st["state"], "delivered", st)
        self.assertEqual(st["gpu"]["id"], "local-170hx")
        self.assertFalse(self.ssh_calls.exists(), "localhost GPU run must never use ssh")

        records = [json.loads(l) for l in self.local_calls.read_text().splitlines()]
        # train.py and eval.py got CUDA_VISIBLE_DEVICES=1 plus preserved caller/meta/inline env under systemd-run
        by_arg = {r["argv"][0]: r for r in records}
        self.assertEqual(by_arg["train.py"]["CUDA_DEVICE_ORDER"], "PCI_BUS_ID")
        self.assertEqual(by_arg["train.py"]["CUDA_VISIBLE_DEVICES"], "1")
        self.assertEqual(by_arg["train.py"]["VIRTUAL_ENV"], "/tmp/fake-venv")
        self.assertEqual(by_arg["train.py"]["HF_TOKEN"], "hf_inline_secret")
        self.assertEqual(by_arg["train.py"]["META_CUSTOM"], "from-meta-env")
        self.assertEqual(by_arg["eval.py"]["CUDA_VISIBLE_DEVICES"], "1")
        self.assertEqual(by_arg["eval.py"]["VIRTUAL_ENV"], "/tmp/fake-venv")
        self.assertEqual(by_arg["eval.py"]["META_CUSTOM"], "from-meta-env")
        self.assertEqual(by_arg["cpu_only.py"]["CUDA_VISIBLE_DEVICES"], "")

        # Reply inherits bound GPU by default
        self.fake_pi([fixtures.answer("continued"), fixtures.SETTLED])
        rep = self.cli("reply", "--wait", st["run"], "next step", cwd=repo)
        self.assertEqual(rep.returncode, 0, rep.stdout + rep.stderr)
        rep_st = self.outcome(rep)
        self.assertEqual(rep_st["gpu"]["id"], "local-170hx")

        # When systemd-run fails on a node with slice/memoryMax/cpuQuota, `_gpu` exits 75 (fail-closed)
        sd_fail.touch()
        before_calls = len(self.local_calls.read_text().splitlines())
        failed = self.cli("_gpu", st["dir"], "python", "train_fail.py", cwd=repo)
        self.assertEqual(failed.returncode, 75, failed.stdout + failed.stderr)
        self.assertIn("systemd-run failed", failed.stderr)
        after_calls = len(self.local_calls.read_text().splitlines())
        self.assertEqual(after_calls, before_calls, "must not fall back when systemd-run fails")

        # scoutFirst read-only scout launched for a --gpu write task must NOT bind GPU
        sd_fail.unlink()
        self.fake_pi([fixtures.answer("scout map: a.txt"), fixtures.SETTLED])
        scout_write = self.cli(
            "run", "--worktree", "--workdir", repo,
            "--gpu", "local-170hx", "--no-accept", "edit a.txt with scoutFirst",
        )
        self.assertEqual(scout_write.returncode, 0, scout_write.stdout + scout_write.stderr)
        sw_st = self.outcome(scout_write)
        self.assertEqual(sw_st["gpu"]["id"], "local-170hx")
        scout_run_id = sw_st.get("scoutRun") or json.loads((Path(sw_st["dir"]) / "meta.json").read_text()).get("scoutRun")
        if scout_run_id:
            scout_meta = json.loads((self.runs / scout_run_id / "meta.json").read_text())
            self.assertEqual(scout_meta.get("gpu"), False)
            self.assertEqual(scout_meta["env"].get("CUDA_VISIBLE_DEVICES"), "")

    # ------------------------------------------------------------------
    # Test 5B: Remote multi-GPU `gpu-box`: CUDA injection, MemoryMax/CPUQuota fail-closed,
    #          `remote.light` CUDA_VISIBLE_DEVICES="", dynamic same-host fallback vs pinned wait,
    #          draining continuation, and all-disabled fail-closed exit 75
    # ------------------------------------------------------------------
    def test_remote_gpu_slice_limits_light_isolation_and_dynamic_same_host_fallback(self):
        remote_gpu_csv = (
            "0, 00000000:01:00.0, GPU-r0, NVIDIA GeForce RTX 3080, 20480, 128, 0, 35, 15, 320\n"
            "1, 00000000:02:00.0, GPU-r1, NVIDIA GeForce RTX 3080, 20480, 128, 0, 36, 15, 320\n"
        )
        self._install_fake_nvidia_smi(self.remote / "bin", remote_gpu_csv)
        self._install_fake_ssh_and_rsync(allowed_hosts=("gpu-box",))
        sd_fail = self.work / "remote-sd-fail"
        self._install_fake_systemd_run(self.remote / "bin", fail_flag=sd_fail)
        hold_started = self.work / "hold-started"
        hold_release = self.work / "hold-release"
        self._install_fake_remote_python(hold_started, hold_release)

        self.user_config({
            "models": fixtures.REGISTERED_MODELS,
            "env": {"CUDA_DEVICE_ORDER": "PCI_BUS_ID", "CUDA_VISIBLE_DEVICES": ""},
            "gpus": [
                {
                    "id": "gpu-box-3080-0",
                    "host": "gpu-box",
                    "gpuIndex": 0,
                    "pciBusId": "0000:01:00.0",
                    "vramGb": 20,
                    "tags": ["bf16", "20gb", "remote"],
                    "slice": "delegate-gpu.slice",
                    "memoryMax": "48G",
                    "cpuQuota": "1600%",
                    "programs": ["python"],
                    "light": ["python cpu_test.py"],
                },
                {
                    "id": "gpu-box-3080-1",
                    "host": "gpu-box",
                    "gpuIndex": 1,
                    "pciBusId": "0000:02:00.0",
                    "vramGb": 20,
                    "tags": ["bf16", "20gb", "remote"],
                    "slice": "delegate-gpu.slice",
                    "memoryMax": "48G",
                    "cpuQuota": "1600%",
                    "programs": ["python"],
                    "light": ["python cpu_test.py"],
                },
            ],
        })
        repo = self.repo({"a.txt": "old\n"})

        # 1) `gpu check` passes and verifies MemoryMax/CPUQuota via systemd-run
        chk = self.cli("gpu", "check", cwd=repo, human=True)
        self.assertEqual(chk.returncode, 0, chk.stdout + chk.stderr)
        sd_log = self.systemd_calls.read_text()
        self.assertIn("--property=MemoryMax=48G", sd_log)
        self.assertIn("--property=MemorySwapMax=0", sd_log)
        self.assertIn("--property=CPUQuota=1600%", sd_log)

        # 2) `--gpu auto` picks gpu-box-3080-0 (first in gpus[]), runs remote heavy + light
        self.fake_pi([fixtures.answer("ok"), fixtures.SETTLED])
        auto_run = self.outcome(self.cli(
            "run", "--worktree", "--no-scout", "--workdir", repo,
            "--gpu", "auto", "--accept", "python train.py && python cpu_test.py", "auto remote",
        ))
        self.assertEqual(auto_run["state"], "delivered", auto_run)
        self.assertEqual(auto_run["gpu"]["id"], "gpu-box-3080-0")
        self.assertFalse(auto_run["gpu"]["pinned"])

        recs = [json.loads(l) for l in self.remote_calls.read_text().splitlines()]
        by_arg = {r["argv"][0]: r for r in recs}
        self.assertEqual(by_arg["train.py"]["CUDA_DEVICE_ORDER"], "PCI_BUS_ID")
        self.assertEqual(by_arg["train.py"]["CUDA_VISIBLE_DEVICES"], "0")
        self.assertEqual(by_arg["cpu_test.py"]["CUDA_VISIBLE_DEVICES"], "")

        # Create a second unpinned `--gpu auto` run (separate worktree) to verify same-host fallback
        self.fake_pi([fixtures.answer("ok2"), fixtures.SETTLED])
        auto_run_2 = self.outcome(self.cli(
            "run", "--worktree", "--no-scout", "--workdir", repo,
            "--gpu", "auto", "--no-accept", "auto remote 2",
        ))
        self.assertEqual(auto_run_2["gpu"]["id"], "gpu-box-3080-0")
        self.assertFalse(auto_run_2["gpu"]["pinned"])

        # 3) Hold gpu-box-3080-0 busy; second unpinned `--gpu auto` run dynamically falls back in-place to gpu-box-3080-1!
        holder = subprocess.Popen(
            [str(fixtures.DELEGATE), "_remote", auto_run["dir"], "python", "hold-slot"],
            cwd=auto_run["worktree"], env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        self.addCleanup(_stop_proc, holder, hold_release)
        fixtures.wait_until(lambda: hold_started.exists(), "gpu-box-3080-0 holder started", interval=0.02)

        # Unpinned run executes immediately on sibling gpu-box-3080-1 (CUDA_VISIBLE_DEVICES=1)
        dyn = self.cli("_remote", auto_run_2["dir"], "python", "dynamic_job.py", cwd=auto_run_2["worktree"])
        self.assertEqual(dyn.returncode, 0, dyn.stdout + dyn.stderr)
        self.assertIn("同机改用空闲槽 gpu-box-3080-1", dyn.stderr)
        recs = [json.loads(l) for l in self.remote_calls.read_text().splitlines()]
        dyn_rec = [r for r in recs if r["argv"] == ["dynamic_job.py"]][0]
        self.assertEqual(dyn_rec["CUDA_VISIBLE_DEVICES"], "1")
        self.assertEqual(dyn_rec["DELEGATE_GPU_NODE"], "gpu-box-3080-1")

        # Hard-pinned run targeting gpu-box-3080-0 MUST wait for gpu-box-3080-0 (never steals gpu-box-3080-1)
        self.fake_pi([fixtures.answer("pin"), fixtures.SETTLED])
        pin_run = self.outcome(self.cli(
            "run", "--worktree", "--no-scout", "--workdir", repo,
            "--gpu", "gpu-box-3080-0", "--no-accept", "pinned job",
        ))
        self.assertTrue(pin_run["gpu"]["pinned"])
        pinned_proc = subprocess.Popen(
            [str(fixtures.DELEGATE), "_remote", pin_run["dir"], "python", "pinned_job.py"],
            cwd=pin_run["worktree"], env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        self.addCleanup(_stop_proc, pinned_proc)
        fixtures.wait_until(
            lambda: any(Path(pin_run["dir"]).glob("lane-waiting-*")),
            "hard-pinned run queued on gpu-box-3080-0",
            interval=0.02,
        )
        self.assertIsNone(pinned_proc.poll(), "hard-pinned run must wait while gpu-box-3080-0 is held")
        hold_release.touch()
        out_p, err_p = pinned_proc.communicate(timeout=15)
        self.assertEqual(pinned_proc.returncode, 0, out_p + err_p)
        holder.communicate(timeout=10)
        recs = [json.loads(l) for l in self.remote_calls.read_text().splitlines()]
        pin_rec = [r for r in recs if r["argv"] == ["pinned_job.py"]][0]
        self.assertEqual(pin_rec["CUDA_VISIBLE_DEVICES"], "0")
        self.assertEqual(pin_rec["DELEGATE_GPU_NODE"], "gpu-box-3080-0")

        # 4) Draining allows already-bound dynamic run to finish on primary (never hangs);
        #    all candidates disabled fails closed immediately with exit 75 and no leftover marker.
        self.assertEqual(
            self.cli("gpu", "drain", "gpu-box-3080-0", "--reason", "maint", cwd=repo).returncode,
            0,
        )
        self.assertEqual(
            self.cli("gpu", "drain", "gpu-box-3080-1", "--reason", "maint", cwd=repo).returncode,
            0,
        )
        drain_run = self.cli(
            "_remote", auto_run_2["dir"], "python", "finish_during_drain.py",
            cwd=auto_run_2["worktree"],
        )
        self.assertEqual(drain_run.returncode, 0, drain_run.stdout + drain_run.stderr)

        self.assertEqual(
            self.cli("gpu", "disable", "gpu-box-3080-0", "--reason", "offline", cwd=repo).returncode,
            0,
        )
        self.assertEqual(
            self.cli("gpu", "disable", "gpu-box-3080-1", "--reason", "offline", cwd=repo).returncode,
            0,
        )
        dis_status_file = self.work / "disabled-shell-status.json"
        self.env["DELEGATE_SHELL_STATUS"] = str(dis_status_file)
        dis_run = self.cli(
            "_remote", auto_run_2["dir"], "python", "must_fail_disabled.py",
            cwd=auto_run_2["worktree"],
        )
        self.assertEqual(dis_run.returncode, 75, dis_run.stdout + dis_run.stderr)
        self.assertFalse(list(Path(auto_run_2["dir"]).glob("lane-waiting-*")))
        dis_status = json.loads(dis_status_file.read_text())
        self.assertEqual(dis_status["stage"], "infrastructure")
        self.assertFalse(dis_status["executed"])

        # Re-enable before testing remote systemd-run failure
        self.assertEqual(self.cli("gpu", "enable", "gpu-box-3080-0", cwd=repo).returncode, 0)
        self.assertEqual(self.cli("gpu", "enable", "gpu-box-3080-1", cwd=repo).returncode, 0)

        # 5) Remote systemd-run failure fails closed with exit 75 AND records executed=false
        sd_status_file = self.work / "sd-fail-shell-status.json"
        self.env["DELEGATE_SHELL_STATUS"] = str(sd_status_file)
        sd_fail.touch()
        before_n = len(self.remote_calls.read_text().splitlines())
        sd_err = self.cli("_remote", pin_run["dir"], "python", "should_not_run.py", cwd=pin_run["worktree"])
        self.assertEqual(sd_err.returncode, 75, sd_err.stdout + sd_err.stderr)
        self.assertIn("systemd-run failed", sd_err.stderr)
        after_n = len(self.remote_calls.read_text().splitlines())
        self.assertEqual(after_n, before_n)
        sd_status = json.loads(sd_status_file.read_text())
        self.assertEqual(sd_status["stage"], "infrastructure")
        self.assertFalse(sd_status["executed"])

    # ------------------------------------------------------------------
    # Test 5C: Legacy single-host `remote.host` & `--no-remote` 100% compatibility
    # ------------------------------------------------------------------
    def test_legacy_remote_host_and_no_remote_regression(self):
        self._install_fake_ssh_and_rsync(allowed_hosts=("ci",))
        cargo = self.remote / "bin/cargo"
        cargo.write_text("#!/bin/sh\necho legacy-remote-cargo:$*\n")
        cargo.chmod(0o755)
        local_cargo = self.bin / "cargo"
        local_cargo.write_text("#!/bin/sh\necho local-cargo:$*\n")
        local_cargo.chmod(0o755)
        self.user_config({
            "models": fixtures.REGISTERED_MODELS,
            "remote": {"host": "ci", "root": "build", "maxHeavy": 1},
            "gpus": [{
                "id": "local-170hx",
                "host": "localhost",
                "gpuIndex": 1,
                "pciBusId": "0000:c4:00.0",
                "vramGb": 40,
            }],
        })
        repo = self.repo({"a.txt": "old\n"})

        # Without `--gpu`, legacy remote.host executes normally
        self.fake_pi([fixtures.answer("ok"), fixtures.SETTLED])
        r1 = self.outcome(self.cli(
            "run", "--worktree", "--no-scout", "--workdir", repo, "--accept", "cargo check", "legacy remote",
        ))
        self.assertEqual(r1["state"], "delivered", r1)
        self.assertIn("legacy-remote-cargo:check", (Path(r1["dir"]) / "accept.log").read_text())

        # `--no-remote` disables remote as before
        self.fake_pi([fixtures.answer("ok"), fixtures.SETTLED])
        r2 = self.outcome(self.cli(
            "run", "--worktree", "--no-scout", "--workdir", repo, "--no-remote", "--accept", "cargo check", "no remote",
        ))
        self.assertEqual(r2["state"], "delivered", r2)
        self.assertTrue(r2["remoteOff"])
        self.assertIn("local-cargo:check", (Path(r2["dir"]) / "accept.log").read_text())

    # ------------------------------------------------------------------
    # Test 6 (W536 Phase 2): `rway gpu exec` local & remote isolation + fail-closed
    # ------------------------------------------------------------------
    def test_gpu_exec_local_and_remote_isolation_and_fail_closed(self):
        # 1) Local GPU exec with PCI verification, CUDA env injection, systemd-run slice, and zero SSH
        gpu_csv = (
            "0, 00000000:81:00.0, GPU-3080-0, NVIDIA GeForce RTX 3080, 20480, 12241, 0, 31, 10.0, 320.0\n"
            "1, 00000000:C4:00.0, GPU-170HX-1, NVIDIA CMP 170HX, 40960, 256, 2, 36, 20.0, 230.0\n"
        )
        local_smi = self._install_fake_nvidia_smi(self.bin, gpu_csv)
        self.env["DELEGATE_GPU_NVIDIA_SMI_BIN"] = str(local_smi)
        self._install_fake_local_python()
        self._install_fake_ssh_and_rsync(fail_if_called=True)
        sd_fail = self.work / "local-sd-fail"
        self._install_fake_systemd_run(self.bin, fail_flag=sd_fail, use_env_override=True)

        self.user_config({
            "models": fixtures.REGISTERED_MODELS,
            "env": {"CUDA_DEVICE_ORDER": "PCI_BUS_ID", "CUDA_VISIBLE_DEVICES": ""},
            "gpus": [{
                "id": "local-170hx",
                "host": "localhost",
                "gpuIndex": 1,
                "pciBusId": "0000:c4:00.0",
                "name": "CMP 170HX",
                "vramGb": 40,
                "tags": ["bf16", "40gb", "local"],
                "slice": "delegate-gpu.slice",
                "memoryMax": "48G",
                "cpuQuota": "1600%",
            }],
        })
        repo = self.repo({"a.txt": "hello\n"})

        res = self.cli("gpu", "exec", "--gpu", "local-170hx", "--", "python", "exp.py", "--lr", "1e-4", cwd=repo)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("local-python-ok:exp.py --lr 1e-4", res.stdout)
        self.assertFalse(self.ssh_calls.exists(), "localhost gpu exec must not invoke ssh")

        calls = [json.loads(l) for l in self.local_calls.read_text().splitlines()]
        self.assertEqual(calls[-1]["CUDA_DEVICE_ORDER"], "PCI_BUS_ID")
        self.assertEqual(calls[-1]["CUDA_VISIBLE_DEVICES"], "1")
        self.assertEqual(calls[-1]["DELEGATE_GPU_NODE"], "local-170hx")

        sd_recs = [json.loads(l) for l in self.systemd_calls.read_text().splitlines()]
        sd_args = " ".join(sd_recs[-1])
        self.assertIn("--slice=delegate-gpu.slice", sd_args)
        self.assertIn("--property=MemoryMax=48G", sd_args)
        self.assertIn("--property=CPUQuota=1600%", sd_args)

        # Local systemd-run failure -> fail-closed exit 75 (never runs python bare)
        sd_fail.touch()
        before = len(self.local_calls.read_text().splitlines())
        bad_sd = self.cli("gpu", "exec", "--gpu", "local-170hx", "--", "python", "must_not_run.py", cwd=repo)
        self.assertEqual(bad_sd.returncode, 75, bad_sd.stdout + bad_sd.stderr)
        self.assertEqual(len(self.local_calls.read_text().splitlines()), before)
        sd_fail.unlink()

        # Wrong PCI Bus ID -> fail-closed exit 1 (pick rejects mismatch) or exit 75
        self.user_config({
            "models": fixtures.REGISTERED_MODELS,
            "gpus": [{
                "id": "local-170hx",
                "host": "localhost",
                "gpuIndex": 1,
                "pciBusId": "0000:81:00.0",
                "vramGb": 40,
            }],
        })
        bad_pci = self.cli("gpu", "exec", "--gpu", "local-170hx", "--", "python", "must_not_run.py", cwd=repo)
        self.assertNotEqual(bad_pci.returncode, 0)
        self.assertIn("PCI Bus ID", bad_pci.stderr)

        # 2) Remote GPU exec: rsync upload/download, CUDA_VISIBLE_DEVICES, systemd-run limits, and fail-closed
        remote_gpu_csv = (
            "0, 00000000:01:00.0, GPU-R0, NVIDIA GeForce RTX 3080, 20480, 200, 1, 35, 18.0, 320.0\n"
            "1, 00000000:02:00.0, GPU-R1, NVIDIA GeForce RTX 3080, 20480, 200, 1, 36, 18.0, 320.0\n"
        )
        self._install_fake_ssh_and_rsync(allowed_hosts=("gpu-box",))
        self._install_fake_nvidia_smi(self.remote / "bin", remote_gpu_csv)
        self._install_fake_remote_python()
        r_sd_fail = self.work / "remote-sd-fail"
        self._install_fake_systemd_run(self.remote / "bin", fail_flag=r_sd_fail)
        self.env.pop("DELEGATE_GPU_NVIDIA_SMI_BIN", None)
        self.env.pop("DELEGATE_GPU_SYSTEMD_RUN_BIN", None)

        self.user_config({
            "models": fixtures.REGISTERED_MODELS,
            "gpus": [
                {
                    "id": "gpu-box-3080-0",
                    "host": "gpu-box",
                    "gpuIndex": 0,
                    "pciBusId": "0000:01:00.0",
                    "vramGb": 20,
                    "tags": ["bf16", "20gb"],
                    "root": "delegate",
                    "slice": "delegate-gpu.slice",
                    "memoryMax": "48G",
                    "cpuQuota": "1600%",
                },
                {
                    "id": "gpu-box-3080-1",
                    "host": "gpu-box",
                    "gpuIndex": 1,
                    "pciBusId": "0000:02:00.0",
                    "vramGb": 20,
                    "tags": ["bf16", "20gb"],
                    "root": "delegate",
                    "slice": "delegate-gpu.slice",
                    "memoryMax": "48G",
                    "cpuQuota": "1600%",
                },
            ],
        })
        r_ok = self.cli("gpu", "exec", "--gpu", "gpu-box-3080-0", "--", "python", "remote_exp.py", cwd=repo)
        self.assertEqual(r_ok.returncode, 0, r_ok.stdout + r_ok.stderr)
        r_calls = [json.loads(l) for l in self.remote_calls.read_text().splitlines()]
        self.assertEqual(r_calls[-1]["CUDA_DEVICE_ORDER"], "PCI_BUS_ID")
        self.assertEqual(r_calls[-1]["CUDA_VISIBLE_DEVICES"], "0")
        self.assertEqual(r_calls[-1]["DELEGATE_GPU_NODE"], "gpu-box-3080-0")

        # Remote systemd-run failure -> exit 75 fail-closed
        r_sd_fail.touch()
        r_before = len(self.remote_calls.read_text().splitlines())
        r_bad = self.cli("gpu", "exec", "--gpu", "gpu-box-3080-0", "--", "python", "blocked.py", cwd=repo)
        self.assertEqual(r_bad.returncode, 75, r_bad.stdout + r_bad.stderr)
        self.assertIn("systemd-run failed", r_bad.stderr)
        self.assertEqual(len(self.remote_calls.read_text().splitlines()), r_before)

    # ------------------------------------------------------------------
    # Test 7 (W536 Phase 2): Zero-lock zero-subprocess summaries in snapshot, status, board --resume
    # ------------------------------------------------------------------
    def test_gpu_readonly_summaries_in_snapshot_status_and_board_resume(self):
        repo = self.repo({"a.txt": "x\n"})

        # 1) Unconfigured gpus[] -> zero placeholder everywhere (P7)
        self.user_config({"models": fixtures.REGISTERED_MODELS})
        snap0 = json.loads(self.cli("snapshot", "--json", cwd=repo).stdout)
        self.assertNotIn("gpus", snap0)
        res0 = self.cli("board", "--resume", cwd=repo)
        self.assertEqual(res0.returncode, 0, res0.stderr)
        self.assertNotIn("GPU：", res0.stdout)
        st0_json = json.loads(self.cli("status", cwd=repo).stdout)
        self.assertNotIn("gpus", st0_json["statusSummary"])
        st0_human = self.cli("status", cwd=repo, human=True)
        self.assertEqual(st0_human.returncode, 0, st0_human.stderr)
        self.assertNotIn("GPU：", st0_human.stdout)

        # 2) Configured gpus[] + cached gpu-status.json -> zero subprocesses (fail-if-called nvidia-smi/ssh!)
        self._install_fake_ssh_and_rsync(fail_if_called=True)
        bad_smi = self.bin / "nvidia-smi-fail"
        bad_smi.write_text("#!/bin/sh\necho 'must not spawn nvidia-smi' >&2\nexit 99\n")
        bad_smi.chmod(0o755)
        self.env["DELEGATE_GPU_NVIDIA_SMI_BIN"] = str(bad_smi)

        self.user_config({
            "models": fixtures.REGISTERED_MODELS,
            "gpus": [
                {"id": "gpu-box-3080-0", "host": "gpu-box", "gpuIndex": 0, "vramGb": 20},
                {"id": "gpu-box-3080-1", "host": "gpu-box", "gpuIndex": 1, "vramGb": 20},
                {"id": "local-170hx", "host": "localhost", "gpuIndex": 1, "vramGb": 40},
            ],
        })
        self.gpu_status_file.write_text(json.dumps({
            "schemaVersion": 2,
            "updatedAt": "2026-12-04T01:00:00Z",
            "stale": False,
            "gpus": [
                {"id": "gpu-box-3080-0", "online": True, "memUsedMiB": 256, "memTotalMiB": 20480, "utilPct": 0, "tempC": 32},
                {"id": "gpu-box-3080-1", "online": True, "memUsedMiB": 256, "memTotalMiB": 20480, "utilPct": 0, "tempC": 33},
                {"id": "local-170hx", "online": True, "memUsedMiB": 24576, "memTotalMiB": 40960, "utilPct": 99, "tempC": 70,
                 "processes": [{"pid": 777, "name": "python3", "usedMiB": 24500}]},
            ],
        }))

        snap1 = json.loads(self.cli("snapshot", "--json", cwd=repo).stdout)
        self.assertTrue(snap1["gpus"]["configured"])
        self.assertEqual(snap1["gpus"]["counts"]["ready"], 2)
        self.assertEqual(snap1["gpus"]["counts"]["external"], 1)

        res1 = self.cli("board", "--resume", cwd=repo)
        self.assertEqual(res1.returncode, 0, res1.stderr)
        self.assertIn("GPU：空闲 2/3（外占 1）", res1.stdout)
        self.assertIn("## GPU 节点", res1.stdout)

        # Idle/external without active/attention/draining -> human `status` prints zero idle noise
        st1 = self.cli("status", cwd=repo, human=True)
        self.assertEqual(st1.returncode, 0, st1.stderr)
        self.assertNotIn("GPU：", st1.stdout)

        # Drain one card -> human `status` prints 1-line GPU summary and JSON exports `statusSummary.gpus`
        self.assertEqual(
            self.cli("gpu", "drain", "gpu-box-3080-1", "--reason", "maint", cwd=repo).returncode,
            0,
        )
        st2_human = self.cli("status", cwd=repo, human=True)
        self.assertEqual(st2_human.returncode, 0, st2_human.stderr)
        self.assertIn("GPU：", st2_human.stdout)
        self.assertIn("排空 1", st2_human.stdout)
        st2_json = json.loads(self.cli("status", cwd=repo).stdout)
        self.assertEqual(st2_json["statusSummary"]["gpus"]["counts"]["draining"], 1)
        self.assertFalse(self.ssh_calls.exists(), "readonly summaries must never spawn ssh")

    # ------------------------------------------------------------------
    # Test 8 (W841): Localhost `_gpu` shim same-run sibling concurrency on maxConcurrent=1
    #          (background server + foreground probe in `accept` and direct `_gpu`)
    #          without self-deadlock, while strictly serializing different runs.
    # ------------------------------------------------------------------
    def test_local_gpu_same_run_sibling_concurrency_no_deadlock_and_cross_run_exclusion(self):
        idle_csv = (
            "0, 00000000:81:00.0, GPU-0, NVIDIA GeForce RTX 3080, 20480, 128, 0, 31, 10, 320\n"
            "1, 00000000:C4:00.0, GPU-1, NVIDIA CMP 170HX, 40960, 128, 0, 40, 25, 230\n"
        )
        self._install_fake_nvidia_smi(self.bin, idle_csv)
        self._install_fake_ssh_and_rsync(fail_if_called=True)

        # Install a fake local `python` that supports `hold <started_file> <release_file>`
        # (simulating a background stub server) and normal quick probes.
        py = self.bin / "python"
        py.write_text(
            f"#!{sys.executable}\n"
            f"import json, os, sys, time\n"
            f"from pathlib import Path\n"
            f"with open({str(self.local_calls)!r}, 'a') as f:\n"
            f"    f.write(json.dumps({{'argv': sys.argv[1:], "
            f"'CUDA_DEVICE_ORDER': os.environ.get('CUDA_DEVICE_ORDER'), "
            f"'CUDA_VISIBLE_DEVICES': os.environ.get('CUDA_VISIBLE_DEVICES'), "
            f"'DELEGATE_GPU_NODE': os.environ.get('DELEGATE_GPU_NODE')}}) + '\\n')\n"
            f"if len(sys.argv) >= 4 and sys.argv[1] == 'hold':\n"
            f"    started, release = Path(sys.argv[2]), Path(sys.argv[3])\n"
            f"    started.write_text('started')\n"
            f"    deadline = time.time() + 15\n"
            f"    while not release.exists() and time.time() < deadline:\n"
            f"        time.sleep(0.02)\n"
            f"    sys.exit(0)\n"
            f"print('ok:' + ' '.join(sys.argv[1:]))\n"
        )
        py.chmod(0o755)

        self.user_config({
            "models": fixtures.REGISTERED_MODELS,
            "env": {"CUDA_DEVICE_ORDER": "PCI_BUS_ID", "CUDA_VISIBLE_DEVICES": ""},
            "gpus": [{
                "id": "local-170hx",
                "host": "localhost",
                "gpuIndex": 1,
                "pciBusId": "0000:c4:00.0",
                "name": "CMP 170HX",
                "vramGb": 40,
                "maxConcurrent": 1,
                "programs": ["python"],
            }],
        })
        repo = self.repo({"a.txt": "old\n"})

        # 1) End-to-end `accept` spawning a background `python` server + foreground sibling `python` probe
        #    on maxConcurrent=1 must complete quickly without self-deadlock, both getting CUDA_VISIBLE_DEVICES=1.
        srv_started = self.work / "accept-srv-started"
        srv_release = self.work / "accept-srv-release"
        accept_cmd = (
            f"python hold {srv_started} {srv_release} & "
            f"SRV_PID=$!; "
            f"while [ ! -f {srv_started} ]; do sleep 0.02; done; "
            f"python probe_health.py; "
            f"RC=$?; "
            f"touch {srv_release}; "
            f"wait $SRV_PID; "
            f"exit $RC"
        )
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED])
        res_a = self.cli(
            "run", "--worktree", "--no-scout", "--workdir", repo,
            "--gpu", "local-170hx", "--accept", accept_cmd, "run A with concurrent accept",
        )
        self.assertEqual(res_a.returncode, 0, res_a.stdout + res_a.stderr)
        run_a = self.outcome(res_a)
        self.assertEqual(run_a["state"], "delivered", run_a)

        recs = [json.loads(l) for l in self.local_calls.read_text().splitlines()]
        probe_recs = [r for r in recs if r["argv"] == ["probe_health.py"]]
        self.assertEqual(len(probe_recs), 1, recs)
        self.assertEqual(probe_recs[0]["CUDA_VISIBLE_DEVICES"], "1")
        self.assertEqual(probe_recs[0]["CUDA_DEVICE_ORDER"], "PCI_BUS_ID")

        # 2) Direct `_gpu`: run_A holds slot via background server; sibling `_gpu` in run_A completes
        #    immediately while `gpu-active.json` stays present, and a different run (run_B) strictly waits.
        self.fake_pi([fixtures.answer("done b"), fixtures.SETTLED])
        run_b = self.outcome(self.cli(
            "run", "--worktree", "--no-scout", "--workdir", repo,
            "--gpu", "local-170hx", "--no-accept", "run B",
        ))
        self.assertIn(run_b["state"], ("delivered", "answered"), run_b)

        hold_started = self.work / "direct-hold-started"
        hold_release = self.work / "direct-hold-release"
        holder_a = subprocess.Popen(
            [str(fixtures.DELEGATE), "_gpu", run_a["dir"], "python", "hold", str(hold_started), str(hold_release)],
            cwd=run_a["worktree"], env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        self.addCleanup(_stop_proc, holder_a, hold_release)
        fixtures.wait_until(lambda: hold_started.exists(), "run_A holder started", interval=0.02)

        # Sibling in run_A completes immediately (no deadlock) and does NOT delete gpu-active.json.
        sibling_a = self.cli(
            "_gpu", run_a["dir"], "python", "sibling_probe.py",
            cwd=run_a["worktree"], timeout=10,
        )
        self.assertEqual(sibling_a.returncode, 0, sibling_a.stdout + sibling_a.stderr)
        self.assertTrue(
            (Path(run_a["dir"]) / "gpu-active.json").exists(),
            "gpu-active.json must remain while sibling holder_a is still running",
        )

        # Different run (run_B) must strictly wait while run_A holds local-170hx (maxConcurrent=1).
        proc_b = subprocess.Popen(
            [str(fixtures.DELEGATE), "_gpu", run_b["dir"], "python", "run_b_job.py"],
            cwd=run_b["worktree"], env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        self.addCleanup(_stop_proc, proc_b)
        fixtures.wait_until(
            lambda: any(Path(run_b["dir"]).glob("lane-waiting-*")),
            "run_B queued behind run_A on local-170hx",
            interval=0.02,
        )
        self.assertIsNone(proc_b.poll(), "run_B must stay blocked while run_A holds local-170hx")

        # Release run_A holder -> run_B acquires, completes, and all tickets/markers/gpu-active.json clean up.
        hold_release.touch()
        out_a, err_a = holder_a.communicate(timeout=10)
        self.assertEqual(holder_a.returncode, 0, out_a + err_a)
        out_b, err_b = proc_b.communicate(timeout=10)
        self.assertEqual(proc_b.returncode, 0, out_b + err_b)

        self.assertFalse((Path(run_a["dir"]) / "gpu-active.json").exists())
        self.assertFalse((Path(run_b["dir"]) / "gpu-active.json").exists())
        self.assertEqual(list(Path(run_a["dir"]).glob("lane-waiting-*")), [])
        self.assertEqual(list(Path(run_b["dir"]).glob("lane-waiting-*")), [])
        lane_dir = self.work / "state" / "delegate" / "gpu" / "lanes" / "local-170hx"
        self.assertTrue(lane_dir.is_dir(), "gpu lane dir should exist")
        self.assertEqual(list(lane_dir.glob("*.ticket")), [])


if __name__ == "__main__":
    unittest.main()
