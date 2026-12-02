"""Execute the generic Rust and TypeScript verification stages."""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import tempfile
from pathlib import Path

from .agentic import TaskSpec, gatekeeper_steps


def _changed_files(root: Path) -> list[str]:
    changed: set[str] = set()
    for command in (
        ["git", "diff", "--name-only", "-z", "HEAD"],
        ["git", "ls-files", "--others", "--exclude-standard", "-z"],
    ):
        result = subprocess.run(command, cwd=root, capture_output=True, check=False)
        if result.returncode:
            raise RuntimeError(result.stderr.decode("utf-8", errors="replace").strip())
        changed.update(path for path in result.stdout.decode().split("\0") if path)
    return sorted(changed)


def _plan(root: Path, changed: list[str]) -> list[dict[str, object]]:
    rust = (root / "Cargo.toml").is_file()
    typescript = (root / "package.json").is_file() and (root / "tsconfig.json").is_file()
    if not rust and not typescript:
        raise RuntimeError(f"no Rust or TypeScript project found under {root}")
    spec = TaskSpec("verify_changes", str(root), rust=rust, typescript=typescript)
    steps = gatekeeper_steps(spec)
    changed_rust = [path for path in changed if path.endswith(".rs")]
    changed_ts = [path for path in changed if path.endswith((".ts", ".tsx", ".js", ".jsx"))]
    plan: list[dict[str, object]] = []
    for step in steps:
        name = step["name"]
        if name == "mutation-rust":
            if changed_rust:
                plan.append(
                    {
                        "name": name,
                        "scope": "diff",
                        "command": ["cargo", "mutants", "--in-diff", "<temporary git diff>"],
                    }
                )
        elif name == "mutation-ts":
            if changed_ts:
                plan.append(
                    {
                        "name": name,
                        "scope": "diff",
                        "command": ["pnpm", "exec", "stryker", "run", "--mutate", ",".join(changed_ts)],
                    }
                )
        else:
            plan.append({"name": name, "scope": step["scope"], "command": step["command"].split()})
    return plan


def _patch_for(root: Path, paths: list[str]) -> bytes:
    tracked = subprocess.run(
        ["git", "diff", "--binary", "HEAD", "--", *paths],
        cwd=root,
        capture_output=True,
        check=False,
    )
    if tracked.returncode:
        raise RuntimeError(tracked.stderr.decode("utf-8", errors="replace").strip())
    patch = bytearray(tracked.stdout)
    for path in paths:
        if (root / path).exists() and subprocess.run(
            ["git", "ls-files", "--error-unmatch", "--", path],
            cwd=root,
            capture_output=True,
            check=False,
        ).returncode:
            untracked = subprocess.run(
                ["git", "diff", "--no-index", "--binary", "--", "/dev/null", path],
                cwd=root,
                capture_output=True,
                check=False,
            )
            if untracked.returncode not in (0, 1):
                raise RuntimeError(untracked.stderr.decode("utf-8", errors="replace").strip())
            patch.extend(untracked.stdout)
    return bytes(patch)


def run(root: Path, *, print_plan: bool = False) -> tuple[dict, int]:
    root = root.resolve()
    changed = _changed_files(root)
    plan = _plan(root, changed)
    if print_plan:
        return {"schema": "agent-harness/gatekeeper/1", "root": str(root), "stages": plan}, 0

    stages: list[dict[str, object]] = []
    with tempfile.TemporaryDirectory(prefix="agent-harness-gatekeeper-") as temp_dir:
        patch_file = Path(temp_dir) / "changes.patch"
        for stage in plan:
            command = list(stage["command"])
            if stage["name"] == "mutation-rust":
                command[-1] = str(patch_file)
                patch_file.write_bytes(_patch_for(root, [path for path in changed if path.endswith(".rs")]))
            try:
                result = subprocess.run(
                    command,
                    cwd=root,
                    capture_output=True,
                    text=True,
                    timeout=1800,
                    check=False,
                )
                code, stdout, stderr = result.returncode, result.stdout, result.stderr
            except FileNotFoundError as exc:
                code, stdout, stderr = 127, "", f"command not found: {exc.filename}"
            except subprocess.TimeoutExpired as exc:
                code, stdout, stderr = 124, str(exc.stdout or ""), f"timeout after {exc.timeout}s"
            stages.append(
                {
                    "name": stage["name"],
                    "exit_code": code,
                    "stdout": stdout[-8000:],
                    "stderr": stderr[-2000:],
                }
            )
            if code:
                break
    exit_code = next((int(stage["exit_code"]) for stage in stages if stage["exit_code"]), 0)
    return {"schema": "agent-harness/gatekeeper/1", "EXIT_CODE": exit_code, "stages": stages}, exit_code


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="gatekeeper")
    parser.add_argument("--root", default=".", help="repository root to verify")
    parser.add_argument("--print-plan", action="store_true", help="show stages without running them")
    args = parser.parse_args(argv)
    try:
        payload, code = run(Path(args.root), print_plan=args.print_plan)
    except (OSError, RuntimeError, ValueError) as exc:
        payload, code = {"schema": "agent-harness/gatekeeper/1", "EXIT_CODE": 2, "error": str(exc)}, 2
    print(json.dumps(payload, indent=2, ensure_ascii=False))
    return code


if __name__ == "__main__":
    sys.exit(main())
