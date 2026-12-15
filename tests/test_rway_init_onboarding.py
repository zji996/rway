"""Clean-HOME end-to-end onboarding & privacy regression tests for W534 (`rway init` & agy UX).

Covers all 6 Python blind-test & regression gates from the W534 specification:
  1. Host `~/.gemini` disk credentials (top-level `id_token_email` + JWT-only `token.id_token`)
     and `~/.local/bin/agy` discovery when `~/.local/bin` is absent from PATH.
  2. Desktop Keyring/SecretService `mode="host"` passthrough + `account add` D-Bus strip &
     unconditional keyring-marker seeding.
  3. First-account auto-activation on `agy account add`/`import` + interactive TTY `agy account use`.
  4. Recommended strategy preset (`rway init --preset agy`), `rway tiers` zero hints,
     object `--alias` syntax, and strict privacy blacklist scan.
  5. Pure `agy` environment with no `pi`/`rpi` (no `~/.rpi` created, `rway tiers` clean,
     `rway protocol` reports `agy` available, full scout+write+auto-review delivery).
  6. Regression gate: existing user `config.json`, `fit.json`, and `accounts.json` are never overwritten.
"""

from __future__ import annotations

import base64
import json
import os
import pty
import re
import select
import shutil
import stat
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

try:
    from test_delegate import RWAY_BIN_PATH, settle_supervisors
except ImportError:
    from tests.test_delegate import RWAY_BIN_PATH, settle_supervisors


ROOT = Path(__file__).resolve().parents[1]
INSTALL_SH = ROOT / "scripts" / "install.sh"

PRIVACY_BLACKLIST_STRICT = (
    "/mnt/optane",
    "lan-8-18",
    "norvane",
    "aiatech",
    "lan-agent-sync",
    "ya29.",
    "1//",
    "eyJ",
    "sk-",
)

PRIVACY_BLACKLIST_CRATES = (
    "/mnt/optane",
    "lan-8-18",
    "aiatech",
    "lan-agent-sync",
)
API_KEY_RE = re.compile(r"\b(?:sk-|ya29\.)[A-Za-z0-9_-]{20,}")


def _b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).decode("ascii").rstrip("=")


def _make_fake_jwt(email: str) -> str:
    hdr = _b64url(json.dumps({"alg": "RS256", "typ": "JWT"}).encode("utf-8"))
    pay = _b64url(json.dumps({"sub": "12345", "email": email}).encode("utf-8"))
    sig = _b64url(b"fakesig")
    return f"{hdr}.{pay}.{sig}"


def _write_fake_agy(
    path: Path,
    *,
    require_dbus_for_models: bool = False,
    require_no_dbus_for_login: bool = False,
    login_email: str = "work@example.test",
    write_file_on_write: bool = False,
) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    script = f"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

argv = sys.argv[1:]
if "--version" in argv:
    print("1.6.0")
    sys.exit(0)

if argv == ["models"]:
    if {require_dbus_for_models!r} and not os.environ.get("DBUS_SESSION_BUS_ADDRESS"):
        sys.stderr.write("not signed in (no desktop keyring)\\n")
        sys.exit(1)
    print("gemini-4-neon-high\\tGemini 4 Neon (High)")
    print("gemini-4-neon-medium\\tGemini 4 Neon (Medium)")
    print("gemini-4-carbon-medium\\tGemini 4 Carbon (Medium)")
    print("gemini-4-hydrogen-high\\tGemini 4 Hydrogen (High)")
    print("claude-sonnet-5-5-high\\tClaude Sonnet 5.5 (High)")
    print("claude-opus-5-5-high\\tClaude Opus 5.5 (High)")
    sys.exit(0)

# Interactive OAuth login mode (`agy account add` invokes `agy` with no `-p` / `--input-format`)
if "-p" not in argv and "--input-format" not in argv:
    h = Path(os.environ["HOME"])
    if {require_no_dbus_for_login!r}:
        assert "DBUS_SESSION_BUS_ADDRESS" not in os.environ, "DBUS_SESSION_BUS_ADDRESS must be stripped during isolated login"
        marker = h / ".gemini/antigravity-cli/cache/antigravity-keyring-unavailable"
        assert marker.is_file(), f"missing keyring marker: {{marker}}"
    tok_dir = h / ".gemini/antigravity-cli"
    tok_dir.mkdir(parents=True, exist_ok=True)
    tok = {{
        "auth_method": "consumer",
        "id_token_email": {login_email!r},
        "token": {{
            "access_token": "FAKE-ACCESS-TOKEN-XYZ",
            "refresh_token": "FAKE-REFRESH-TOKEN-XYZ",
            "expiry": "2099-01-01T00:00:00Z",
            "token_type": "Bearer",
        }},
    }}
    (tok_dir / "antigravity-oauth-token").write_text(json.dumps(tok), encoding="utf-8")
    sys.exit(0)

# Non-interactive stream-json mode (`probe` / `start`)
raw = sys.stdin.readline().strip()
content = ""
if raw:
    try:
        msg = json.loads(raw)
        content = msg.get("message", {{}}).get("content", "")
    except Exception:
        content = raw

if "reply with ok" in content.lower() or content.strip().lower() == "ok":
    reply = "ok"
elif "review" in content.lower() or "审查" in content or "verdict" in content.lower():
    reply = "VERDICT: PASS\\nAll checks look good."
else:
    if {write_file_on_write!r} and "只读" not in content and "scout" not in content.lower() and "探路" not in content:
        (Path.cwd() / "delivered.txt").write_text("ok\\n", encoding="utf-8")
    reply = "ok: completed task"

cid = "conv-w534-1"
print(json.dumps({{"event": "init", "conversation_id": cid}}), flush=True)
print(json.dumps({{"event": "step_update", "step_update": {{"step_index": 1, "step_type": "agent_response", "state": "DONE", "text_delta": reply}}}}), flush=True)
print(json.dumps({{"event": "result", "result": {{"conversation_id": cid, "status": "SUCCESS", "response": reply, "usage": {{"input_tokens": 50, "output_tokens": 10, "cache_read_tokens": 0}}}}}}), flush=True)
"""
    path.write_text(script, encoding="utf-8")
    path.chmod(0o755)
    return path


class RwayInitOnboardingTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="rway-w534-")
        self.tmp = Path(self._tmp.name)
        self.home = self.tmp / "home"
        self.home.mkdir(parents=True)
        self.config_home = self.home / ".config"
        self.state_home = self.home / ".local" / "state"
        self.cache_home = self.home / ".cache"

    def tearDown(self):
        settle_supervisors(self.state_home / "delegate")
        self._tmp.cleanup()

    def _clean_env(self, *, path_dirs: list[str] | None = None, extra: dict[str, str] | None = None) -> dict[str, str]:
        base_path = ":".join(path_dirs) if path_dirs is not None else "/usr/bin:/bin"
        env = {
            "HOME": str(self.home),
            "XDG_CONFIG_HOME": str(self.config_home),
            "XDG_STATE_HOME": str(self.state_home),
            "XDG_CACHE_HOME": str(self.cache_home),
            "PATH": base_path,
            "LANG": "C.UTF-8",
            "RWAY_CLI_NAME": "rway",
            "RWAY_BIN": str(RWAY_BIN_PATH),
            "RWAY_SKIP_BINARIES": "1",
        }
        if extra:
            env.update(extra)
        return env

    def _run_rway(
        self,
        *args: str,
        env: dict[str, str],
        cwd: Path | None = None,
        timeout: int = 30,
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(RWAY_BIN_PATH), *args],
            env=env,
            cwd=str(cwd or self.tmp),
            capture_output=True,
            text=True,
            timeout=timeout,
        )

    def _init_git_repo(self, name: str = "demo-repo") -> Path:
        repo = self.tmp / name
        repo.mkdir(parents=True, exist_ok=True)
        git_env = {**os.environ, "HOME": str(self.home)}
        subprocess.run(["git", "init", "-q"], cwd=repo, env=git_env, check=True)
        subprocess.run(["git", "config", "user.name", "Test User"], cwd=repo, env=git_env, check=True)
        subprocess.run(["git", "config", "user.email", "test@example.test"], cwd=repo, env=git_env, check=True)
        (repo / "README.md").write_text("# demo\n", encoding="utf-8")
        subprocess.run(["git", "add", "README.md"], cwd=repo, env=git_env, check=True)
        subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=repo, env=git_env, check=True)
        return repo

    def test_blind_1_host_disk_creds_jwt_and_local_bin_agy_discovery(self):
        # 1a: standard id_token_email + fake agy ONLY at ~/.local/bin/agy (NOT on PATH!)
        local_agy = _write_fake_agy(self.home / ".local/bin/agy")
        tok_path = self.home / ".gemini/antigravity-cli/antigravity-oauth-token"
        tok_path.parent.mkdir(parents=True, exist_ok=True)
        tok_path.write_text(
            json.dumps(
                {
                    "auth_method": "consumer",
                    "id_token_email": "alice@example.test",
                    "token": {
                        "access_token": "FAKE-ACC-1A",
                        "refresh_token": "FAKE-REF-1A",
                        "expiry": "2099-01-01T00:00:00Z",
                        "token_type": "Bearer",
                    },
                }
            ),
            encoding="utf-8",
        )
        env = self._clean_env(path_dirs=["/usr/bin", "/bin"])

        # Before init: empty pool `agy account list` must STILL show host live email (not swallow it)
        lst_before = self._run_rway("agy", "account", "list", env=env)
        self.assertEqual(lst_before.returncode, 0, lst_before.stderr)
        self.assertIn("al***@example.test", lst_before.stdout)
        self.assertIn("agy account import --use", lst_before.stdout)

        # Run install.sh (which invokes `rway init --auto`)
        inst = subprocess.run(
            ["bash", str(INSTALL_SH)],
            env=env,
            cwd=str(ROOT),
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(inst.returncode, 0, inst.stdout + inst.stderr)

        # Verify slot created with 0700/0600 permissions, active non-empty, and probe passes!
        store = self.config_home / "delegate/agy-accounts"
        state = json.loads((store / "accounts.json").read_text(encoding="utf-8"))
        self.assertEqual(state["active"], "alice")
        self.assertEqual(stat.S_IMODE(store.stat().st_mode), 0o700)
        slot_dir = store / "alice"
        self.assertEqual(stat.S_IMODE(slot_dir.stat().st_mode), 0o700)
        self.assertEqual(stat.S_IMODE((slot_dir / "antigravity-cli-oauth-token").stat().st_mode), 0o600)

        # Verify `rway probe --tier write` finds ~/.local/bin/agy even though it's not on PATH
        probe = self._run_rway("probe", "--tier", "write", env=env)
        self.assertEqual(probe.returncode, 0, probe.stdout + probe.stderr)
        self.assertIn("ok", probe.stdout.lower())

        # Also verify DELEGATE_AGY_BIN override works for `rway protocol`
        custom_agy = _write_fake_agy(self.tmp / "custom-dir/agy")
        proto = self._run_rway("protocol", env=self._clean_env(extra={"DELEGATE_AGY_BIN": str(custom_agy)}))
        self.assertEqual(proto.returncode, 0, proto.stderr)
        agy_entry = next(a for a in json.loads(proto.stdout)["agents"] if a["name"] == "agy")
        self.assertTrue(agy_entry["available"])
        self.assertEqual(Path(agy_entry["bin"]).resolve(), custom_agy.resolve())
        self.assertTrue(local_agy.is_file())

        # 1b: JWT-only token.id_token (no top-level id_token_email, no google_accounts.json)
        home2 = self.tmp / "home-jwt"
        home2.mkdir()
        tok2 = home2 / ".gemini/antigravity-cli/antigravity-oauth-token"
        tok2.parent.mkdir(parents=True)
        tok2.write_text(
            json.dumps(
                {
                    "auth_method": "consumer",
                    "token": {
                        "access_token": "FAKE-ACC-JWT",
                        "refresh_token": "FAKE-REF-JWT",
                        "id_token": _make_fake_jwt("jwtuser@example.test"),
                        "expiry": "2099-01-01T00:00:00Z",
                    },
                }
            ),
            encoding="utf-8",
        )
        env2 = {
            **self._clean_env(),
            "HOME": str(home2),
            "XDG_CONFIG_HOME": str(home2 / ".config"),
            "XDG_STATE_HOME": str(home2 / ".local/state"),
            "XDG_CACHE_HOME": str(home2 / ".cache"),
        }
        imp = self._run_rway("agy", "account", "import", "--use", "--json", env=env2)
        self.assertEqual(imp.returncode, 0, imp.stderr)
        doc = json.loads(imp.stdout)
        self.assertEqual(doc["id"], "jwtuser")
        self.assertEqual(doc["email"], "jwtuser@example.test")
        self.assertEqual(doc["active"], "jwtuser")

    def test_blind_2_desktop_keyring_host_mode_and_add_strips_dbus_with_marker(self):
        # 2a: No ~/.gemini/*oauth-token on disk, DBUS_SESSION_BUS_ADDRESS present -> mode="host"
        fake_agy = _write_fake_agy(
            self.tmp / "bin-dbus/agy",
            require_dbus_for_models=True,
            require_no_dbus_for_login=True,
            login_email="desktop@example.test",
        )
        env = self._clean_env(
            path_dirs=[str(fake_agy.parent), "/usr/bin", "/bin"],
            extra={"DBUS_SESSION_BUS_ADDRESS": "unix:path=/tmp/fake-bus"},
        )
        init_res = self._run_rway("init", "--auto", "--json", env=env)
        self.assertEqual(init_res.returncode, 0, init_res.stdout + init_res.stderr)
        init_doc = json.loads(init_res.stdout)
        self.assertEqual(init_doc["account"]["status"], "host_mode")
        self.assertEqual(init_doc["account"]["selected"], "host")

        acct_state = json.loads((self.config_home / "delegate/agy-accounts/accounts.json").read_text(encoding="utf-8"))
        self.assertEqual(acct_state["mode"], "host")

        # Probe and read-only run work directly in mode="host"
        probe = self._run_rway("probe", "--tier", "write", env=env)
        self.assertEqual(probe.returncode, 0, probe.stdout + probe.stderr)

        repo = self._init_git_repo("host-mode-repo")
        run_res = self._run_rway("run", "--read-only", "--workdir", str(repo), "check host mode", env=env)
        self.assertEqual(run_res.returncode, 0, run_res.stdout + run_res.stderr)

        # 2b: Same DBUS env and NO host keyring marker -> `agy account add work` strips DBUS,
        # seeds keyring marker, saves slot, and auto-activates first slot!
        home2 = self.tmp / "home-add"
        home2.mkdir()
        env2 = {
            **env,
            "HOME": str(home2),
            "XDG_CONFIG_HOME": str(home2 / ".config"),
            "XDG_STATE_HOME": str(home2 / ".local/state"),
            "XDG_CACHE_HOME": str(home2 / ".cache"),
        }
        add_res = self._run_rway("agy", "account", "add", "work", "--agy-bin", str(fake_agy), env=env2)
        self.assertEqual(add_res.returncode, 0, add_res.stdout + add_res.stderr)
        self.assertNotIn("lan-agent-sync", add_res.stdout + add_res.stderr)
        self.assertNotIn("FAKE-ACCESS-TOKEN-XYZ", add_res.stdout + add_res.stderr)
        state2 = json.loads((home2 / ".config/delegate/agy-accounts/accounts.json").read_text(encoding="utf-8"))
        self.assertEqual(state2["active"], "work")
        self.assertEqual(state2["mode"], "fixed")

    def test_blind_3_first_add_activates_and_tty_interactive_use_switches(self):
        agy1 = _write_fake_agy(self.tmp / "bin-a1/agy", login_email="one@example.test")
        agy2 = _write_fake_agy(self.tmp / "bin-a2/agy", login_email="two@example.test")
        env = self._clean_env()

        # First add auto-activates `one`
        r1 = self._run_rway("agy", "account", "add", "one", "--agy-bin", str(agy1), "--json", env=env)
        self.assertEqual(r1.returncode, 0, r1.stderr)
        d1 = json.loads(r1.stdout)
        self.assertEqual(d1["active"], "one")
        self.assertTrue(d1["activated"])

        # Second add keeps `one` active
        r2 = self._run_rway("agy", "account", "add", "two", "--agy-bin", str(agy2), "--json", env=env)
        self.assertEqual(r2.returncode, 0, r2.stderr)
        d2 = json.loads(r2.stdout)
        self.assertEqual(d2["active"], "one")
        self.assertFalse(d2["activated"])

        # Non-TTY no-arg `use` returns exit 2
        non_tty = self._run_rway("agy", "account", "use", env=env)
        self.assertEqual(non_tty.returncode, 2)

        # Real PTY no-arg `use` renders numbered menu and selects option 2 (`two`)
        master_fd, slave_fd = pty.openpty()
        try:
            proc = subprocess.Popen(
                [str(RWAY_BIN_PATH), "agy", "account", "use"],
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                env=env,
                close_fds=True,
            )
            os.close(slave_fd)
            slave_fd = -1
            buf = b""
            sent = False
            deadline = time.time() + 10
            while time.time() < deadline:  # poll-ok: pty select loop reading interactive menu output
                rlist, _, _ = select.select([master_fd], [], [], 0.2)
                if rlist:
                    try:
                        chunk = os.read(master_fd, 4096)
                    except OSError:
                        break
                    if not chunk:
                        break
                    buf += chunk
                    if not sent and b"1)" in buf and b"2)" in buf:
                        os.write(master_fd, b"2\n")
                        sent = True
                if proc.poll() is not None:
                    # drain remaining
                    while True:
                        rlist, _, _ = select.select([master_fd], [], [], 0.05)
                        if not rlist:
                            break
                        try:
                            chunk = os.read(master_fd, 4096)
                            if not chunk:
                                break
                            buf += chunk
                        except OSError:
                            break
                    break
            rc = proc.wait(timeout=5)
            out_txt = buf.decode("utf-8", errors="replace")
            self.assertEqual(rc, 0, out_txt)
            self.assertIn("one", out_txt)
            self.assertIn("two", out_txt)
        finally:
            if slave_fd >= 0:
                os.close(slave_fd)
            os.close(master_fd)

        state = json.loads((self.config_home / "delegate/agy-accounts/accounts.json").read_text(encoding="utf-8"))
        self.assertEqual(state["active"], "two")

    def test_blind_4_recommended_preset_zero_hints_and_privacy_blacklist(self):
        env = self._clean_env()
        res = self._run_rway("init", "--preset", "agy", "--no-probe", env=env)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)

        cfg_path = self.config_home / "delegate/config.json"
        fit_path = self.config_home / "delegate/fit.json"
        self.assertTrue(cfg_path.is_file())
        self.assertTrue(fit_path.is_file())
        cfg_raw = cfg_path.read_text(encoding="utf-8")
        fit_raw = fit_path.read_text(encoding="utf-8")
        cfg = json.loads(cfg_raw)

        self.assertEqual(cfg["tiers"]["write"], "neon-med")
        self.assertEqual(cfg["tiers"]["scout"], "neon-med")
        self.assertEqual(cfg["tiers"]["review"], "neon-med")
        self.assertTrue(cfg["review"]["enabled"])
        self.assertEqual(cfg["review"]["model"], "neon-med")
        self.assertEqual(cfg["review"]["thinking"], "medium")
        self.assertEqual(cfg["classModels"]["build"], "neon-med")
        self.assertEqual(cfg["classModels"]["hard"], "neon")
        self.assertEqual(cfg["classModels"]["review"], "neon-med")
        self.assertEqual(cfg["classModels"]["design"], "carbon")
        self.assertTrue(cfg["defaults"]["worktree"])
        self.assertEqual(cfg["checkIn"], "30m")

        # Verify `rway init --export-preset` uses strict field whitelist and never leaks private fields
        dirty_cfg = json.loads(cfg_raw)
        dirty_cfg["maxActive"] = 9
        dirty_cfg["remote"] = {"host": "alice@10.0.0.9"}
        dirty_cfg["models"]["private_alias"] = {"model": "agy/gemini-4-neon", "thinking": "high"}
        dirty_cfg["review"]["rubric"] = "/home/alice/secret-rubric.md"
        dirty_cfg["defaults"]["workdir"] = "/home/alice/secret-repo"
        cfg_path.write_text(json.dumps(dirty_cfg), encoding="utf-8")
        exp_res = self._run_rway("init", "--export-preset", env=env)
        self.assertEqual(exp_res.returncode, 0, exp_res.stderr)
        exported = json.loads(exp_res.stdout)
        self.assertNotIn("maxActive", exported)
        self.assertNotIn("remote", exported)
        self.assertNotIn("private_alias", exported.get("models", {}))
        self.assertNotIn("rubric", exported.get("review", {}))
        self.assertNotIn("workdir", exported.get("defaults", {}))
        self.assertEqual(exported["tiers"]["write"], "neon-med")
        self.assertEqual(exported["review"]["model"], "neon-med")
        for leak in ("private_alias", "alice@10.0.0.9", "/home/alice", "maxActive"):
            self.assertNotIn(leak, exp_res.stdout)
        # Restore clean preset config for subsequent validation assertions
        cfg_path.write_text(cfg_raw, encoding="utf-8")

        # Validate through `rway config`, `rway tiers --json` (zero hints!), and `rway fit --json`
        self.assertEqual(self._run_rway("config", env=env).returncode, 0)
        tiers_res = self._run_rway("tiers", "--json", env=env)
        self.assertEqual(tiers_res.returncode, 0, tiers_res.stderr)
        tiers_doc = json.loads(tiers_res.stdout)
        self.assertEqual(tiers_doc["hints"], [], f"expected zero tiers hints, got: {tiers_doc['hints']}")
        fit_res = self._run_rway("fit", "--json", env=env)
        self.assertEqual(fit_res.returncode, 0, fit_res.stderr)

        # Also verify `--alias name=provider/id,cost=...,thinking=...` syntax works cleanly
        alias_res = self._run_rway(
            "tiers", "--alias", "fast=agy/gemini-4-hydrogen,cost=low,thinking=low", "--json", env=env
        )
        self.assertEqual(alias_res.returncode, 0, alias_res.stderr)
        cfg_after = json.loads(cfg_path.read_text(encoding="utf-8"))
        self.assertEqual(
            cfg_after["models"]["fast"],
            {"model": "agy/gemini-4-hydrogen", "thinking": "low", "cost": "low"},
        )

        # Privacy red-line static scan on generated files & CLI outputs
        combined_out = "\n".join([cfg_raw, fit_raw, res.stdout, res.stderr, tiers_res.stdout, tiers_res.stderr])
        for forbidden in PRIVACY_BLACKLIST_STRICT:
            self.assertNotIn(forbidden, combined_out, f"privacy leak {forbidden!r} in generated onboarding output")

        # Privacy scan across all Rust sources under crates/
        for rs_file in (ROOT / "crates").rglob("*.rs"):
            text = rs_file.read_text(encoding="utf-8", errors="ignore")
            for forbidden in PRIVACY_BLACKLIST_CRATES:
                self.assertNotIn(
                    forbidden,
                    text,
                    f"privacy leak {forbidden!r} in {rs_file.relative_to(ROOT)}",
                )
            self.assertIsNone(
                API_KEY_RE.search(text),
                f"possible API key prefix in {rs_file.relative_to(ROOT)}",
            )
        init_src = (ROOT / "crates/rway/src/init.rs").read_text(encoding="utf-8")
        for forbidden in PRIVACY_BLACKLIST_STRICT:
            self.assertNotIn(forbidden, init_src, f"privacy leak {forbidden!r} in init.rs")

    def test_blind_5_pure_agy_without_pi_or_rpi_end_to_end(self):
        # Controlled PATH with git/sh/python3/coreutils + fake agy, guaranteed NO pi and NO rpi!
        ctrl_bin = self.tmp / "pure-bin"
        ctrl_bin.mkdir()
        for tool in (
            "git", "sh", "bash", "python3", "env", "mkdir", "rm", "cp", "mv", "cat", "ln",
            "readlink", "basename", "dirname", "true", "false", "chmod", "touch", "head",
            "tail", "tr", "sed", "grep", "awk", "sort", "uniq", "wc", "find", "xargs",
            "mktemp", "uname", "id", "cut", "date", "comm", "diff", "printf", "test", "sleep",
            "echo", "which", "dirname", "realpath",
        ):
            found = shutil.which(tool)
            if found:
                dst = ctrl_bin / tool
                if not dst.exists():
                    dst.symlink_to(found)
        _write_fake_agy(ctrl_bin / "agy", write_file_on_write=True)
        # Seed host ~/.gemini login
        tok = self.home / ".gemini/antigravity-cli/antigravity-oauth-token"
        tok.parent.mkdir(parents=True)
        tok.write_text(
            json.dumps(
                {
                    "auth_method": "consumer",
                    "id_token_email": "pure@example.test",
                    "token": {
                        "access_token": "FAKE-PURE-ACC",
                        "refresh_token": "FAKE-PURE-REF",
                        "expiry": "2099-01-01T00:00:00Z",
                    },
                }
            ),
            encoding="utf-8",
        )
        env = self._clean_env(path_dirs=[str(ctrl_bin)])
        self.assertIsNone(shutil.which("pi", path=env["PATH"]))
        self.assertIsNone(shutil.which("rpi", path=env["PATH"]))

        # Run install.sh in pure agy HOME
        inst = subprocess.run(
            ["bash", str(INSTALL_SH)],
            env=env,
            cwd=str(ROOT),
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(inst.returncode, 0, inst.stdout + inst.stderr)

        # 1) ~/.rpi must NOT be created
        self.assertFalse((self.home / ".rpi").exists(), "clean pure-agy install must not create ~/.rpi")

        # 2) `rway tiers` must NOT print `Pi 里还有` and must NOT show `unknown` for agy aliases
        tiers = self._run_rway("tiers", env=env)
        self.assertEqual(tiers.returncode, 0, tiers.stderr)
        self.assertNotIn("Pi 里还有", tiers.stdout)
        self.assertNotIn("unknown", tiers.stdout)

        # 3) `rway protocol` reports agy available: true
        proto = self._run_rway("protocol", env=env)
        self.assertEqual(proto.returncode, 0, proto.stderr)
        agy_info = next(a for a in json.loads(proto.stdout)["agents"] if a["name"] == "agy")
        self.assertTrue(agy_info["available"])

        # 4) Full end-to-end start (scout + write + hydrogen auto-review) -> delivered!
        repo = self._init_git_repo("pure-agy-repo")
        start = self._run_rway(
            "start",
            "--accept",
            "true",
            "--workdir",
            str(repo),
            "--json",
            "端到端写入验收",
            env=env,
        )
        self.assertEqual(start.returncode, 0, start.stdout + start.stderr)
        run_id = json.loads(start.stdout)["run"]
        wait = self._run_rway("wait", run_id, env=env, cwd=repo, timeout=60)
        self.assertEqual(wait.returncode, 0, wait.stdout + wait.stderr)
        st = self._run_rway("status", run_id, "--json", env=env, cwd=repo)
        self.assertEqual(st.returncode, 0, st.stdout + st.stderr)
        st_doc = json.loads(st.stdout)
        self.assertEqual(st_doc["state"], "delivered", st_doc)

    def test_gate_6_existing_user_config_and_accounts_never_overwritten(self):
        cfg_dir = self.config_home / "delegate"
        cfg_dir.mkdir(parents=True)
        cfg_path = cfg_dir / "config.json"
        fit_path = cfg_dir / "fit.json"
        acct_dir = cfg_dir / "agy-accounts"
        acct_dir.mkdir(parents=True)
        acct_path = acct_dir / "accounts.json"

        custom_cfg = '{\n  "models": {"custom": "agy/gemini-4-neon"},\n  "tiers": {"scout": "custom", "review": "custom", "write": "custom"}\n}\n'
        custom_fit = '{"build": {"custom": {"verdict": "first", "note": "keep-me", "date": "2026-01-01"}}}\n'
        custom_acct = '{"schemaVersion": 1, "mode": "fixed", "active": "mine", "accounts": {"mine": {"id": "mine", "email": "mine@example.test"}}}\n'
        cfg_path.write_text(custom_cfg, encoding="utf-8")
        fit_path.write_text(custom_fit, encoding="utf-8")
        acct_path.write_text(custom_acct, encoding="utf-8")

        _write_fake_agy(self.home / ".local/bin/agy")
        env = self._clean_env()

        # Re-run both install.sh and `rway init --auto`
        inst = subprocess.run(
            ["bash", str(INSTALL_SH)],
            env=env,
            cwd=str(ROOT),
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(inst.returncode, 0, inst.stdout + inst.stderr)
        init_res = self._run_rway("init", "--auto", env=env)
        self.assertEqual(init_res.returncode, 0, init_res.stdout + init_res.stderr)

        # Must remain byte-for-byte identical
        self.assertEqual(cfg_path.read_text(encoding="utf-8"), custom_cfg)
        self.assertEqual(fit_path.read_text(encoding="utf-8"), custom_fit)
        self.assertEqual(acct_path.read_text(encoding="utf-8"), custom_acct)

    def test_empty_accounts_json_falls_through_to_host_probe_and_needs_login(self):
        # Case A: empty accounts.json + keyring-authed agy -> probes host auth and enables mode="host"
        acct_dir = self.config_home / "delegate/agy-accounts"
        acct_dir.mkdir(parents=True)
        (acct_dir / "accounts.json").write_text(
            '{"schemaVersion": 1, "mode": "fixed", "active": null, "accounts": {}}\n',
            encoding="utf-8",
        )
        fake_agy = _write_fake_agy(self.tmp / "bin-empty-acct/agy", require_dbus_for_models=True)
        env_authed = self._clean_env(
            path_dirs=[str(fake_agy.parent), "/usr/bin", "/bin"],
            extra={"DBUS_SESSION_BUS_ADDRESS": "unix:path=/tmp/fake-bus"},
        )
        res_a = self._run_rway("init", "--auto", "--json", env=env_authed)
        self.assertEqual(res_a.returncode, 0, res_a.stdout + res_a.stderr)
        doc_a = json.loads(res_a.stdout)
        self.assertEqual(doc_a["account"]["status"], "host_mode")
        self.assertEqual(doc_a["account"]["selected"], "host")

        # Case B: empty accounts.json + unauthenticated agy -> reports needs_login (never false "就绪")
        home_b = self.tmp / "home-empty-unauthed"
        (home_b / ".config/delegate/agy-accounts").mkdir(parents=True)
        (home_b / ".config/delegate/agy-accounts/accounts.json").write_text(
            '{"schemaVersion": 1, "mode": "fixed", "active": null, "accounts": {}}\n',
            encoding="utf-8",
        )
        env_unauthed = {
            **self._clean_env(path_dirs=[str(fake_agy.parent), "/usr/bin", "/bin"]),
            "HOME": str(home_b),
            "XDG_CONFIG_HOME": str(home_b / ".config"),
            "XDG_STATE_HOME": str(home_b / ".local/state"),
            "XDG_CACHE_HOME": str(home_b / ".cache"),
        }
        res_b = self._run_rway("init", "--auto", env=env_unauthed)
        self.assertEqual(res_b.returncode, 0, res_b.stdout + res_b.stderr)
        self.assertIn("下一步：运行 `rway init` 完成首次 agy 登录", res_b.stdout)
        self.assertNotIn("就绪：", res_b.stdout)

    def test_w537_blank_machine_init_hosts_tiers_broken_pipe_and_host_pick(self):
        # 1. Blank machine with only install.sh-created skills/ dirs: no false hosts, no false "就绪"
        env_blank = self._clean_env(path_dirs=["/usr/bin", "/bin"])
        inst = subprocess.run(
            ["bash", str(INSTALL_SH)],
            env=env_blank,
            cwd=str(ROOT),
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(inst.returncode, 0, inst.stdout + inst.stderr)
        self.assertIn("宿主环境：未检测到宿主目录", inst.stdout)
        self.assertNotIn("就绪：", inst.stdout)
        self.assertIn("下一步：安装 `agy` 后运行 `rway init`", inst.stdout)

        # 2. `rway hosts`, `rway tiers`, and `rway init --auto --json` on blank machine (clear guidance, no Python errors)
        hosts_res = self._run_rway("hosts", env=env_blank)
        self.assertEqual(hosts_res.returncode, 0, hosts_res.stderr)
        self.assertIn("Antigravity CLI (agy)", hosts_res.stdout)
        tiers_res = self._run_rway("tiers", env=env_blank)
        self.assertEqual(tiers_res.returncode, 1)
        self.assertIn("tiers --preset agy", tiers_res.stdout + tiers_res.stderr)
        self.assertNotIn("Traceback", tiers_res.stdout + tiers_res.stderr)
        init_json = self._run_rway("init", "--auto", "--json", env=env_blank)
        self.assertEqual(init_json.returncode, 0, init_json.stderr)
        ij = json.loads(init_json.stdout)
        self.assertTrue(ij["ok"])
        self.assertEqual(ij["hosts"], [])
        self.assertEqual(ij["account"]["status"], "no_backend")

        # 3. `rway --help` piped to early-closing consumer must NOT panic with BrokenPipe
        p = subprocess.Popen(
            [str(RWAY_BIN_PATH), "--help"],
            env=env_blank,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        assert p.stdout is not None and p.stderr is not None
        first_line = p.stdout.readline()
        self.assertIn(b"Usage: rway", first_line)
        p.stdout.close()
        err_bytes = p.stderr.read()
        p.wait(timeout=10)
        self.assertEqual(err_bytes, b"", f"unexpected stderr on BrokenPipe: {err_bytes!r}")

        # 4. Multi-slot unactivated `rway init --auto` prints needs_select next step (not "就绪")
        home_multi = self.tmp / "home-multi-unactive"
        for slot in ("a1", "a2"):
            sdir = home_multi / f".config/delegate/agy-accounts/{slot}"
            sdir.mkdir(parents=True)
            (sdir / "antigravity-oauth-token").write_text(
                json.dumps({"id_token_email": f"{slot}@example.test", "token": {"access_token": "A", "refresh_token": "R"}}),
                encoding="utf-8",
            )
        (home_multi / ".config/delegate/agy-accounts/accounts.json").write_text(
            json.dumps({"schemaVersion": 1, "mode": "fixed", "active": None, "accounts": {"a1": {"id": "a1"}, "a2": {"id": "a2"}}}),
            encoding="utf-8",
        )
        fake_agy = _write_fake_agy(self.tmp / "bin-w537/agy")
        env_multi = {
            **self._clean_env(path_dirs=[str(fake_agy.parent), "/usr/bin", "/bin"]),
            "HOME": str(home_multi),
            "XDG_CONFIG_HOME": str(home_multi / ".config"),
            "XDG_STATE_HOME": str(home_multi / ".local/state"),
            "XDG_CACHE_HOME": str(home_multi / ".cache"),
        }
        res_multi = self._run_rway("init", "--auto", env=env_multi)
        self.assertEqual(res_multi.returncode, 0, res_multi.stderr)
        self.assertIn("下一步：运行 `rway agy account use` 选中要启用的 agy 账号", res_multi.stdout)
        self.assertNotIn("就绪：", res_multi.stdout)

        # 5. `mode="host"` -> `rway agy account pick` reports host mode (not `固定号（none）`)
        home_host = self.tmp / "home-host-pick"
        home_host.mkdir()
        env_host = {
            **self._clean_env(path_dirs=[str(fake_agy.parent), "/usr/bin", "/bin"]),
            "HOME": str(home_host),
            "XDG_CONFIG_HOME": str(home_host / ".config"),
            "XDG_STATE_HOME": str(home_host / ".local/state"),
            "XDG_CACHE_HOME": str(home_host / ".cache"),
        }
        self.assertEqual(self._run_rway("init", "--auto", env=env_host).returncode, 0)
        pick_res = self._run_rway("agy", "account", "pick", env=env_host)
        self.assertEqual(pick_res.returncode, 0, pick_res.stderr)
        self.assertIn("模式：host（本机默认凭据直通", pick_res.stdout)
        self.assertIn("新会话选号 [Gemini]：host", pick_res.stdout)
        self.assertNotIn("固定号（none", pick_res.stdout)

    def test_init_codex_only_machine_reports_codex_fallback_instead_of_no_backend(self):
        fake_codex = self.tmp / "codex-only-bin" / "codex"
        fake_codex.parent.mkdir(parents=True, exist_ok=True)
        fake_codex.write_text(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'codex-cli 0.177.3'; exit 0; fi\nexit 0\n",
            encoding="utf-8",
        )
        fake_codex.chmod(0o755)
        env_codex = self._clean_env(
            path_dirs=["/usr/bin", "/bin"],
            extra={"DELEGATE_CODEX_BIN": str(fake_codex)},
        )
        res = self._run_rway("init", "--auto", "--json", env=env_codex)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        doc = json.loads(res.stdout)
        self.assertTrue(doc["ok"])
        self.assertFalse(doc["agyAvailable"])
        self.assertEqual(doc["account"]["status"], "codex_fallback")
        self.assertIn("tiers --alias main=codex/<model>", doc["account"]["detail"])

        # Text mode (`rway init --auto`) must show actionable next step instead of false "就绪："
        res_txt = self._run_rway("init", "--auto", env=env_codex)
        self.assertEqual(res_txt.returncode, 0, res_txt.stdout + res_txt.stderr)
        self.assertNotIn("就绪：", res_txt.stdout)
        self.assertIn("下一步：", res_txt.stdout)
        self.assertIn("tiers --alias main=codex/<model>", res_txt.stdout)

    def test_init_without_agy_prefers_codex_fallback_over_pi(self):
        pi_dir = self.tmp / "pi-only-bin"
        pi_dir.mkdir(parents=True, exist_ok=True)
        fake_pi = pi_dir / "pi"
        fake_pi.write_text(
            "#!/bin/sh\n"
            "if [ \"$1\" = \"--offline\" ] && [ \"$2\" = \"--list-models\" ]; then\n"
            "  printf 'provider model context max-out thinking images\\nprovider gpt-sol 1M 32k yes yes\\n'\n"
            "  exit 0\n"
            "fi\n"
            "exit 0\n",
            encoding="utf-8",
        )
        fake_pi.chmod(0o755)

        # Confirm fake pi alone yields pi_fallback.
        env_pi_only = self._clean_env(path_dirs=[str(pi_dir), "/usr/bin", "/bin"])
        res_pi = self._run_rway("init", "--auto", "--json", env=env_pi_only)
        self.assertEqual(res_pi.returncode, 0, res_pi.stdout + res_pi.stderr)
        doc_pi = json.loads(res_pi.stdout)
        self.assertFalse(doc_pi["agyAvailable"])
        self.assertEqual(doc_pi["account"]["status"], "pi_fallback")

        # When both codex and configured pi exist without agy, prefer codex_fallback.
        fake_codex = pi_dir / "codex"
        fake_codex.write_text(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'codex-cli 0.177.3'; exit 0; fi\nexit 0\n",
            encoding="utf-8",
        )
        fake_codex.chmod(0o755)
        env_both = self._clean_env(
            path_dirs=[str(pi_dir), "/usr/bin", "/bin"],
            extra={"DELEGATE_CODEX_BIN": str(fake_codex)},
        )
        res_both = self._run_rway("init", "--auto", "--json", env=env_both)
        self.assertEqual(res_both.returncode, 0, res_both.stdout + res_both.stderr)
        doc_both = json.loads(res_both.stdout)
        self.assertTrue(doc_both["ok"])
        self.assertFalse(doc_both["agyAvailable"])
        self.assertEqual(doc_both["account"]["status"], "codex_fallback")
        self.assertIn("tiers --alias main=codex/<model>", doc_both["account"]["detail"])

    def test_init_agy_codex_adaptive_preset_explicit_flag_export_and_privacy(self):
        fake_agy = _write_fake_agy(self.tmp / "bin-dual/agy")
        fake_codex = self.tmp / "bin-dual/codex"
        fake_codex.write_text(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'codex-cli 0.177.3'; exit 0; fi\nexit 0\n",
            encoding="utf-8",
        )
        fake_codex.chmod(0o755)

        def _make_home_env(name: str, *, with_codex: bool = False) -> tuple[Path, dict[str, str]]:
            h = self.tmp / name
            h.mkdir(parents=True, exist_ok=True)
            extra = {"DELEGATE_AGY_BIN": str(fake_agy)}
            if with_codex:
                extra["DELEGATE_CODEX_BIN"] = str(fake_codex)
            env = {
                **self._clean_env(path_dirs=["/usr/bin", "/bin"], extra=extra),
                "HOME": str(h),
                "XDG_CONFIG_HOME": str(h / ".config"),
                "XDG_STATE_HOME": str(h / ".local/state"),
                "XDG_CACHE_HOME": str(h / ".cache"),
            }
            return h, env

        # 1a) Pure agy (no codex) -> recommended-agy.json (hard=neon, design=carbon) + upgrade hint
        h_pure, env_pure = _make_home_env("home-pure-agy", with_codex=False)
        res_pure = self._run_rway("init", "--auto", env=env_pure)
        self.assertEqual(res_pure.returncode, 0, res_pure.stdout + res_pure.stderr)
        cfg_pure = json.loads((h_pure / ".config/delegate/config.json").read_text(encoding="utf-8"))
        self.assertEqual(cfg_pure["classModels"]["hard"], "neon")
        self.assertEqual(cfg_pure["classModels"]["design"], "carbon")
        self.assertNotIn("astra", cfg_pure["models"])
        self.assertIn("可选升级", res_pure.stdout)
        self.assertIn("--preset agy-codex", res_pure.stdout)

        # 1b) agy + codex installed WITHOUT ~/.codex/config.toml or auth.json -> still pure agy preset
        h_unauth, env_unauth = _make_home_env("home-codex-unauth", with_codex=True)
        (h_unauth / ".codex/skills/rway").mkdir(parents=True, exist_ok=True)
        res_unauth = self._run_rway("init", "--auto", env=env_unauth)
        self.assertEqual(res_unauth.returncode, 0, res_unauth.stdout + res_unauth.stderr)
        cfg_unauth = json.loads((h_unauth / ".config/delegate/config.json").read_text(encoding="utf-8"))
        self.assertEqual(cfg_unauth["classModels"]["hard"], "neon")
        self.assertEqual(cfg_unauth["classModels"]["design"], "carbon")
        self.assertNotIn("astra", cfg_unauth["models"])
        self.assertIn("可选升级", res_unauth.stdout)

        # 2a) agy + configured codex (~/.codex/config.toml) -> auto-selects agy-codex + fit.json
        h_dual, env_dual = _make_home_env("home-dual-config", with_codex=True)
        (h_dual / ".codex").mkdir(parents=True, exist_ok=True)
        (h_dual / ".codex/config.toml").write_text('model = "gpt-6.3-astra"\n', encoding="utf-8")
        res_dual = self._run_rway("init", "--auto", "--json", env=env_dual)
        self.assertEqual(res_dual.returncode, 0, res_dual.stdout + res_dual.stderr)
        doc_dual = json.loads(res_dual.stdout)
        self.assertEqual(doc_dual["preset"]["name"], "agy-codex")

        cfg_dual = json.loads((h_dual / ".config/delegate/config.json").read_text(encoding="utf-8"))
        fit_dual = json.loads((h_dual / ".config/delegate/fit.json").read_text(encoding="utf-8"))
        self.assertEqual(cfg_dual["models"]["astra"]["model"], "codex/gpt-6.3-astra")
        self.assertEqual(cfg_dual["models"]["astra"]["thinking"], "high")
        self.assertEqual(cfg_dual["models"]["astra"]["cost"], "high")
        self.assertEqual(cfg_dual["models"]["astra"]["autoEscalate"], False)
        self.assertIn("reasoning", cfg_dual["models"]["astra"]["capabilities"])
        self.assertIn("roles", cfg_dual)
        self.assertEqual(cfg_dual["models"]["neon-med"]["quotaPool"], "gemini")
        self.assertEqual(cfg_dual["tiers"]["scout"], "neon-med")
        self.assertEqual(cfg_dual["tiers"]["review"], "neon-med")
        self.assertEqual(cfg_dual["tiers"]["write"], "neon-med")
        self.assertEqual(cfg_dual["classModels"]["build"], "neon-med")
        self.assertEqual(cfg_dual["classModels"]["hard"], "astra")
        self.assertEqual(cfg_dual["classModels"]["design"], "astra")
        self.assertEqual(cfg_dual["classModels"]["review"], "neon-med")
        self.assertEqual(fit_dual["build"]["neon-med"]["verdict"], "first")
        self.assertEqual(fit_dual["build"]["neon"]["verdict"], "ok")
        self.assertEqual(fit_dual["build"]["astra"]["verdict"], "ok")
        self.assertEqual(fit_dual["hard"]["astra"]["verdict"], "first")
        self.assertEqual(fit_dual["hard"]["neon"]["verdict"], "ok")
        self.assertEqual(fit_dual["design"]["astra"]["verdict"], "first")
        self.assertEqual(fit_dual["design"]["carbon"]["verdict"], "ok")
        self.assertEqual(fit_dual["review"]["neon-med"]["verdict"], "first")
        self.assertEqual(fit_dual["review"]["hydrogen"]["verdict"], "ok")
        self.assertEqual(fit_dual["review"]["astra"]["verdict"], "ok")

        # 2b) agy + configured codex (~/.codex/auth.json) -> also auto-selects agy-codex
        h_auth, env_auth = _make_home_env("home-dual-auth", with_codex=True)
        (h_auth / ".codex").mkdir(parents=True, exist_ok=True)
        (h_auth / ".codex/auth.json").write_text('{"tokens": {}}\n', encoding="utf-8")
        res_auth = self._run_rway("init", "--auto", "--json", env=env_auth)
        self.assertEqual(res_auth.returncode, 0, res_auth.stdout + res_auth.stderr)
        self.assertEqual(json.loads(res_auth.stdout)["preset"]["name"], "agy-codex")

        # 3) Explicit `--preset agy-codex` works even without codex installed; `tiers --json` has zero hints
        h_exp, env_exp = _make_home_env("home-explicit-dual", with_codex=False)
        res_exp = self._run_rway("init", "--preset", "agy-codex", "--no-probe", env=env_exp)
        self.assertEqual(res_exp.returncode, 0, res_exp.stdout + res_exp.stderr)
        self.assertIn("hard=astra / design=astra", res_exp.stdout)
        cfg_exp_path = h_exp / ".config/delegate/config.json"
        cfg_exp = json.loads(cfg_exp_path.read_text(encoding="utf-8"))
        self.assertEqual(cfg_exp["classModels"]["hard"], "astra")
        self.assertEqual(cfg_exp["classModels"]["design"], "astra")
        self.assertEqual(self._run_rway("config", env=env_exp).returncode, 0)
        tiers_exp = self._run_rway("tiers", "--json", env=env_exp)
        self.assertEqual(tiers_exp.returncode, 0, tiers_exp.stderr)
        self.assertEqual(json.loads(tiers_exp.stdout)["hints"], [])

        # 4) `--export-preset` whitelist allows `astra` and blocks private fields / paths / IPs
        dirty = json.loads(cfg_exp_path.read_text(encoding="utf-8"))
        dirty["maxActive"] = 12
        dirty["gpus"] = [{"id": "gpu0", "host": "10.0.0.9"}]
        dirty["remote"] = {"host": "dev@192.168.1.50"}
        dirty["models"]["private_internal"] = {"model": "codex/internal-only", "thinking": "high"}
        dirty["models"]["astra"]["apiKey"] = "sk-secret-key-should-never-export"
        dirty["review"]["rubric"] = "/home/dev/private-rubric.md"
        dirty["defaults"]["workdir"] = "/mnt/optane/private-repo"
        cfg_exp_path.write_text(json.dumps(dirty), encoding="utf-8")

        exported_res = self._run_rway("init", "--export-preset", env=env_exp)
        self.assertEqual(exported_res.returncode, 0, exported_res.stderr)
        exported = json.loads(exported_res.stdout)
        self.assertEqual(exported["models"]["astra"]["model"], "codex/gpt-6.3-astra")
        self.assertEqual(exported["models"]["astra"]["thinking"], "high")
        self.assertEqual(exported["models"]["astra"]["cost"], "high")
        self.assertEqual(exported["models"]["astra"]["autoEscalate"], False)
        self.assertNotIn("apiKey", exported["models"]["astra"])
        self.assertEqual(exported["classModels"]["hard"], "astra")
        self.assertEqual(exported["classModels"]["design"], "astra")
        self.assertNotIn("private_internal", exported["models"])
        for leak in (
            "maxActive",
            "gpus",
            "remote",
            "10.0.0.9",
            "192.168.1.50",
            "private_internal",
            "sk-secret-key",
            "/home/dev",
            "/mnt/optane",
        ):
            self.assertNotIn(leak, exported_res.stdout)

        # 5) Static privacy gate on presets/recommended-agy-codex.json
        preset_file = ROOT / "presets" / "recommended-agy-codex.json"
        preset_raw = preset_file.read_text(encoding="utf-8")
        preset_doc = json.loads(preset_raw)
        self.assertEqual(preset_doc["models"]["astra"]["model"], "codex/gpt-6.3-astra")
        self.assertIsNone(
            re.search(r"\b(?:\d{1,3}\.){3}\d{1,3}\b", preset_raw),
            f"unexpected IPv4 address in {preset_file}",
        )
        self.assertIsNone(API_KEY_RE.search(preset_raw), f"possible API key in {preset_file}")
        for forbidden in (*PRIVACY_BLACKLIST_STRICT, "/home/", "/Users/", "/mnt/", "~/", "@", "://"):
            self.assertNotIn(forbidden, preset_raw, f"privacy leak {forbidden!r} in {preset_file}")


if __name__ == "__main__":
    unittest.main()
