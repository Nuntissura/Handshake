"""Measure the two R172-19 LaneCreate catalogs through the one enrolled lib case."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

ENTRYPOINT = Path(__file__).resolve()
PACKET = ENTRYPOINT.parent
KERNEL = PACKET.parents[2]
ARTIFACTS = Path(os.environ.get("HANDSHAKE_ARTIFACTS_ROOT", KERNEL.parent / "Handshake_Artifacts"))
WP = (ARTIFACTS / "WP-KERNEL-012").resolve(strict=True)
REF = "refs/heads/gov_kernel"
CONFIG = PACKET / "MT-172.json"
KEY = "r172_19_lanecreate_catalog_calibration_admission_20261129"
RETRY_KEY = "r172_19_lanecreate_catalog_calibration_less_debug_admission_20261129"
RETRY = "--retry-no-handshake-core-debuginfo"
READBACK = "--readback-only"


def git(*args):
    return subprocess.check_output(["git", "--no-optional-locks", "-C", str(KERNEL), *args], timeout=20)


def need(condition, message):
    if not condition:
        raise RuntimeError(message)


def main():
    args = sys.argv[1:]
    need(os.name == "nt" and args in ([], [READBACK], [RETRY], [RETRY, READBACK]) and Path.cwd().resolve() == PACKET,
         "Use the enrolled command from the canonical Windows packet directory")
    tip = git("rev-parse", "HEAD").decode().strip()
    need(git("symbolic-ref", "HEAD").decode().strip() == REF
         and git("ls-remote", "--exit-code", "origin", REF).decode().split() == [tip, REF],
         "The governance kernel differs from its published tip")
    for path in (CONFIG, ENTRYPOINT):
        local = path.read_bytes().replace(b"\r\n", b"\n")
        need(local == git("show", f"{tip}:{path.relative_to(KERNEL).as_posix()}"),
             f"Unpublished catalog measurement input: {path.name}")
    key = RETRY_KEY if RETRY in args else KEY
    script_sha = hashlib.sha256(ENTRYPOINT.read_bytes().replace(b"\r\n", b"\n")).hexdigest()
    if key == KEY:
        # Read the historical command from the exact published original source.
        original_tip = "7541f2d49ab16e539d9b54b16829e418f3929e06"
        script_sha = hashlib.sha256(git("show", f"{original_tip}:{ENTRYPOINT.relative_to(KERNEL).as_posix()}")).hexdigest()
    record = json.loads(CONFIG.read_bytes())[key]
    command = f"python -I -B {ENTRYPOINT.name}"
    if key == RETRY_KEY:
        command += f" {RETRY}"
    need(record["test_entrypoint"] == {
        "command": command, "config_files": [CONFIG.name]
    } and record["entrypoint_sha256"] == script_sha,
         "The typed calibration admission differs")
    for relative, expected in record["artifact_sha256"].items():
        path = (WP / relative).resolve(strict=True)
        need(path.is_file() and path.is_relative_to(WP) and hashlib.sha256(path.read_bytes()).hexdigest() == expected,
             f"Invalid calibration runner input: {relative}")
    runner = (WP / record["runner"]).resolve(strict=True)
    need(record["runner"] in record["artifact_sha256"] and not (runner.parent / "result.json").exists()
         and not (runner.parent / "stage-inputs-before.json").exists(),
         "The catalog phase was already used or its runner is unpinned")
    argv = [sys.executable, "-I", "-B", str(runner), record["candidate"], record["tree"]]
    if READBACK in args:
        argv.append("--readback")
    return subprocess.run(argv, cwd=runner.parent, stdin=subprocess.DEVNULL).returncode


if __name__ == "__main__":
    sys.exit(main())
