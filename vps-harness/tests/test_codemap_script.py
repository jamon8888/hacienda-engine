"""Focused shell-level checks for the installable codemap scripts."""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]


class CodemapScriptTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.env = {**os.environ, "PATH": f"{self.bin}:/usr/bin:/bin"}

    def tearDown(self):
        self.temp.cleanup()

    def _write_executable(self, path: Path, text: str) -> None:
        path.write_text(text, encoding="utf-8")
        path.chmod(0o755)

    def _git(self, *args: str, cwd: Path) -> None:
        subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True)

    def test_stale_fingerprint_handles_deleted_tracked_file(self):
        repo = self.root / "repo"
        (repo / "docs").mkdir(parents=True)
        (repo / "tracked.txt").write_text("tracked\n", encoding="utf-8")
        self._git("init", cwd=repo)
        self._git("add", "tracked.txt", cwd=repo)
        self._git("-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-m", "init", cwd=repo)
        (repo / "tracked.txt").unlink()
        (repo / "docs" / "CODEMAP.md").write_text("<!-- codemap:fingerprint:0000 -->\n", encoding="utf-8")

        result = subprocess.run(
            ["bash", str(REPO_ROOT / "scripts/codemap.sh"), "stale", "--root", str(repo)],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("sha256sum", result.stderr)

    def test_fleet_stale_reports_target_discovery_failure(self):
        self._write_executable(self.bin / "orca", "#!/bin/sh\nexit 17\n")
        env = {**self.env, "ORCA_CLI_COMMAND": "orca"}
        result = subprocess.run(
            ["bash", str(REPO_ROOT / "scripts/codemap.sh"), "fleet-stale"],
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("could not discover Orca targets", result.stderr)

    def test_installed_setup_uses_sources_from_current_checkout(self):
        repo = self.root / "repo"
        scripts = repo / "scripts"
        scripts.mkdir(parents=True)
        (scripts / "codemap.sh").write_text("repo codemap source\n", encoding="utf-8")
        (scripts / "setup-codemap-user.sh").write_text("repo setup source\n", encoding="utf-8")
        self._git("init", cwd=repo)

        home = self.root / "home"
        installed_bin = home / ".local" / "bin"
        installed_bin.mkdir(parents=True)
        setup_copy = installed_bin / "setup-codemap-user.sh"
        setup_copy.write_text((REPO_ROOT / "scripts/setup-codemap-user.sh").read_text(), encoding="utf-8")
        self._write_executable(
            self.bin / "orca",
            "#!/bin/sh\n"
            "case \"$1:$2\" in\n"
            "  status:*) echo '{}';;\n"
            "  automations:list) echo '{\"result\":{\"automations\":[]}}';;\n"
            "  automations:create) echo '{\"result\":{\"automation\":{\"id\":\"test-id\"}}}';;\n"
            "  *) exit 1;;\n"
            "esac\n",
        )
        self._write_executable(self.bin / "basemind", "#!/bin/sh\nexit 0\n")
        env = {**self.env, "HOME": str(home), "ORCA_CLI_COMMAND": "orca"}
        result = subprocess.run(
            ["bash", str(setup_copy), "--apply"],
            cwd=repo,
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((installed_bin / "codemap").read_text(), "repo codemap source\n")
        self.assertEqual((installed_bin / "setup-codemap").read_text(), "repo setup source\n")

    def test_existing_automation_gets_fleet_stale_precheck(self):
        repo = self.root / "repo"
        scripts = repo / "scripts"
        scripts.mkdir(parents=True)
        (scripts / "codemap.sh").write_text("repo codemap source\n", encoding="utf-8")
        (scripts / "setup-codemap-user.sh").write_text("repo setup source\n", encoding="utf-8")
        self._git("init", cwd=repo)

        home = self.root / "home"
        installed_bin = home / ".local" / "bin"
        installed_bin.mkdir(parents=True)
        setup_copy = installed_bin / "setup-codemap-user.sh"
        setup_copy.write_text((REPO_ROOT / "scripts/setup-codemap-user.sh").read_text(), encoding="utf-8")
        self._write_executable(
            self.bin / "orca",
            "#!/bin/sh\n"
            "case \"$1:$2\" in\n"
            "  status:*) echo '{}';;\n"
            "  automations:list) echo '{\"result\":{\"automations\":[{\"id\":\"old-id\",\"name\":\"Refresh CODEMAP (fleet)\"}]}}';;\n"
            "  automations:edit) printf '%s\\n' \"$@\" > \"$ORCA_CALL_LOG\";;\n"
            "  *) exit 1;;\n"
            "esac\n",
        )
        self._write_executable(self.bin / "basemind", "#!/bin/sh\nexit 0\n")
        env = {
            **self.env,
            "HOME": str(home),
            "ORCA_CLI_COMMAND": "orca",
            "ORCA_CALL_LOG": str(self.root / "orca-args.log"),
        }

        result = subprocess.run(
            ["bash", str(setup_copy), "--apply"],
            cwd=repo,
            env=env,
            capture_output=True,
            text=True,
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        args = (self.root / "orca-args.log").read_text(encoding="utf-8").splitlines()
        self.assertEqual(args[:2], ["automations", "edit"])
        precheck = args.index("--precheck")
        self.assertEqual(args[precheck + 1], "codemap fleet-stale")
        timeout = args.index("--precheck-timeout")
        self.assertEqual(args[timeout + 1], "120")


if __name__ == "__main__":
    unittest.main()
