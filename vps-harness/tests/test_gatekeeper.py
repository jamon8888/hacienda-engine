"""Gatekeeper discovery and diff targeting stay safe for new source files."""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from agent_harness.gatekeeper import _changed_files, _patch_for, _plan, run


class GatekeeperTests(unittest.TestCase):
    def test_run_executes_checks_and_targets_mutation_to_changed_files(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir) / "repo"
            tools = Path(temp_dir) / "bin"
            root.mkdir()
            tools.mkdir()
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            subprocess.run(
                ["git", "-C", str(root), "config", "user.email", "test@example.com"], check=True
            )
            subprocess.run(["git", "-C", str(root), "config", "user.name", "Test"], check=True)
            (root / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
            (root / "package.json").write_text("{}\n", encoding="utf-8")
            (root / "tsconfig.json").write_text("{}\n", encoding="utf-8")
            (root / "src").mkdir()
            rust_file = root / "src" / "lib.rs"
            ts_file = root / "src" / "app.ts"
            rust_file.write_text("pub fn before() {}\n", encoding="utf-8")
            ts_file.write_text("export const before = true;\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(root), "add", "."], check=True)
            subprocess.run(["git", "-C", str(root), "commit", "-qm", "baseline"], check=True)
            rust_file.write_text("pub fn after() {}\n", encoding="utf-8")
            ts_file.write_text("export const after = true;\n", encoding="utf-8")

            log = Path(temp_dir) / "commands.log"
            for name in ("cargo", "pnpm"):
                tool = tools / name
                tool.write_text(
                    '#!/bin/sh\nprintf "%s\\n" "$*" >> "$GATEKEEPER_LOG"\n',
                    encoding="utf-8",
                )
                tool.chmod(0o755)
            env = {"GATEKEEPER_LOG": str(log), "PATH": f"{tools}:{os.environ['PATH']}"}
            with patch.dict(os.environ, env):
                payload, code = run(root)

            commands = log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(code, 0)
            self.assertEqual(payload["EXIT_CODE"], 0)
            self.assertEqual(len(commands), 8)
            self.assertIn("mutants --in-diff", commands[3])
            self.assertIn("stryker run --mutate src/app.ts", commands[7])

    def test_untracked_rust_file_is_in_the_mutation_diff(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            subprocess.run(["git", "-C", str(root), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(root), "config", "user.name", "Test"], check=True)
            subprocess.run(["git", "-C", str(root), "commit", "--allow-empty", "-qm", "baseline"], check=True)
            (root / "Cargo.toml").write_text("[package]\nname='demo'\nversion='0.1.0'\n", encoding="utf-8")
            source = root / "src.rs"
            source.write_text("fn main() {}\n", encoding="utf-8")

            changed = _changed_files(root)
            patch = _patch_for(root, ["src.rs"])
            stages = _plan(root, changed)

            self.assertIn("src.rs", changed)
            self.assertIn(b"fn main() {}", patch)
            self.assertIn("mutation-rust", {stage["name"] for stage in stages})


if __name__ == "__main__":
    unittest.main()
