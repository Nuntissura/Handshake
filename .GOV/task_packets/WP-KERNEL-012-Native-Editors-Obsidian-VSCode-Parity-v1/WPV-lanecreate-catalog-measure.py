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


def git(*args):
    return subprocess.check_output(["git", "--no-optional-locks", "-C", str(KERNEL), *args], timeout=20)


def need(condition, message):
    if not condition:
        raise RuntimeError(message)


def main():
    need(os.name == "nt" and sys.argv[1:] in ([], ["--readback-only"]) and Path.cwd().resolve() == PACKET,
         "Use the enrolled command from the canonical Windows packet directory")
    tip = git("rev-parse", "HEAD").decode().strip()
    need(git("symbolic-ref", "HEAD").decode().strip() == REF
         and git("ls-remote", "--exit-code", "origin", REF).decode().split() == [tip, REF],
         "The governance kernel differs from its published tip")
    for path in (CONFIG, ENTRYPOINT):
        local = path.read_bytes().replace(b"\r\n", b"\n")
        need(local == git("show", f"{tip}:{path.relative_to(KERNEL).as_posix()}"),
             f"Unpublished catalog measurement input: {path.name}")
    record = json.loads(CONFIG.read_bytes())[KEY]
    need(record["test_entrypoint"] == {
        "command": f"python -I -B {ENTRYPOINT.name}", "config_files": [CONFIG.name]
    } and record["entrypoint_sha256"] == hashlib.sha256(ENTRYPOINT.read_bytes().replace(b"\r\n", b"\n")).hexdigest(),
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
    if sys.argv[1:]:
        argv.append("--readback")
    return subprocess.run(argv, cwd=runner.parent, stdin=subprocess.DEVNULL).returncode


if __name__ == "__main__":
    sys.exit(main())
