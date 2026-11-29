"""Run the enrolled R172-19 catalog measurement or cached engine diagnostic."""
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
NEXT_CONFIG = PACKET / "WPV-nextest-core.toml"
NEXT_CONFIG_SHA = "522fb158b73b5501edd4e8ac5c4a8a38fedfbaedadf1c1cb7a0518fbb95fc262"
KEY = "r172_19_lanecreate_catalog_calibration_admission_20261129"
RETRY_KEY = "r172_19_lanecreate_catalog_calibration_less_debug_admission_20261129"
RETRY = "--retry-no-handshake-core-debuginfo"
CACHED_KEY = "r172_19_lanecreate_cached_engine_diagnostic_admission_20261129"
CACHED = "--cached-engine-diagnostic"
CACHED_LONG_KEY = "r172_19_lanecreate_cached_engine_long_path_admission_20261129"
CACHED_LONG = "--cached-engine-diagnostic-long-paths"
CACHED_PROBE_RESULT_KEY = "r172_19_lanecreate_cached_engine_probe_result_admission_20261129"
CACHED_PROBE_RESULT = "--cached-engine-diagnostic-probe-result"
LIVE_G02_KEY = "r172_19_lanecreate_ordinary_g02_admission_20261129"
LIVE_G02 = "--lanecreate-g02-live"
CRDT_SCHEMA_G02_KEY = "r172_19_ordinary_g02_crdt_schema_live_admission_20261129"
CRDT_SCHEMA_G02 = "--g02-crdt-schema-live"
CRDT_DOCUMENT_CACHED_KEY = "r172_19_g02_crdt_document_cached_engine_admission_20261129"
CRDT_DOCUMENT_CACHED = "--g02-crdt-document-cached-engine"
CRDT_DOCUMENT_LIVE_KEY = "r172_19_ordinary_g02_crdt_document_live_admission_20261129"
CRDT_DOCUMENT_LIVE = "--g02-crdt-document-live"
CRDT_STACK_PROBE_KEY = "r172_19_g02_crdt_stack_probe_admission_20261129"
CRDT_STACK_PROBE = "--g02-crdt-stack-probe"
CORRECTED_G02_KEY = "r172_19_ordinary_g02_corrected_live_admission_20261129"
CORRECTED_G02 = "--g02-corrected-live"
READBACK = "--readback-only"
SELECTORS = {
    "": (KEY, "7541f2d49ab16e539d9b54b16829e418f3929e06"),
    RETRY: (RETRY_KEY, "c2a6ccd59354ff94d6f4315695e64e010824b1f1"),
    CACHED: (CACHED_KEY, "50eafcaf9a886dfd3fad5a0ad2aab713d012a42e"),
    CACHED_LONG: (CACHED_LONG_KEY, "f1e96c625966b2efec31f5b30c1f994b794b8684"),
    CACHED_PROBE_RESULT: (CACHED_PROBE_RESULT_KEY, "3fc6b30147fa2b02df122968086b00fb7a25c05a"),
    LIVE_G02: (LIVE_G02_KEY, "c4512176a44cdee6cbf13a1ffc0d71b55b7d3e7b"),
    CRDT_SCHEMA_G02: (CRDT_SCHEMA_G02_KEY, "1f187c7dae3e95f2c710da6ac04f3449681f90a4"),
    CRDT_DOCUMENT_CACHED: (CRDT_DOCUMENT_CACHED_KEY, "595ffdd0bb387be2ebbe4343d50ed2c1ef3ef0f7"),
    CRDT_DOCUMENT_LIVE: (CRDT_DOCUMENT_LIVE_KEY, "2e56f6bbbc02c5224eb56c53204b64141fb25b31"),
    CRDT_STACK_PROBE: (CRDT_STACK_PROBE_KEY, "017454fd1ea3cb054e8d4fb55b5c1a725ab73268"),
    CORRECTED_G02: (CORRECTED_G02_KEY, None),
}
ORDINARY_G02 = (LIVE_G02, CRDT_SCHEMA_G02, CRDT_DOCUMENT_LIVE, CORRECTED_G02)


def git(*args):
    return subprocess.check_output(["git", "--no-optional-locks", "-C", str(KERNEL), *args], timeout=20)


def need(condition, message):
    if not condition:
        raise RuntimeError(message)


def main():
    args = sys.argv[1:]
    selector = args[0] if args and args[0] != READBACK else ""
    selected_args = [selector] if selector else []
    need(os.name == "nt" and selector in SELECTORS
         and args in (selected_args, selected_args + [READBACK]) and Path.cwd().resolve() == PACKET,
         "Use the enrolled command from the canonical Windows packet directory")
    tip = git("rev-parse", "HEAD").decode().strip()
    need(git("symbolic-ref", "HEAD").decode().strip() == REF
         and git("ls-remote", "--exit-code", "origin", REF).decode().split() == [tip, REF],
         "The governance kernel differs from its published tip")
    consumed_configs = (CONFIG, NEXT_CONFIG) if selector in ORDINARY_G02 else (CONFIG,)
    for path in (*consumed_configs, ENTRYPOINT):
        local = path.read_bytes().replace(b"\r\n", b"\n")
        need(local == git("show", f"{tip}:{path.relative_to(KERNEL).as_posix()}"),
             f"Unpublished catalog measurement input: {path.name}")
    key, original_tip = SELECTORS[selector]
    script_sha = hashlib.sha256(ENTRYPOINT.read_bytes().replace(b"\r\n", b"\n")).hexdigest()
    if original_tip:
        script_sha = hashlib.sha256(git("show", f"{original_tip}:{ENTRYPOINT.relative_to(KERNEL).as_posix()}")).hexdigest()
    record = json.loads(CONFIG.read_bytes())[key]
    command = f"python -I -B {ENTRYPOINT.name}"
    if selector:
        command += f" {selector}"
    need(record["test_entrypoint"] == {
        "command": command, "config_files": [path.name for path in consumed_configs]
    } and record["entrypoint_sha256"] == script_sha,
         "The typed calibration admission differs")
    if selector in (CACHED, CACHED_LONG, CACHED_PROBE_RESULT, CRDT_DOCUMENT_CACHED):
        need(record["scope"] == "cached_engine_diagnostic_only"
             and record["executor"] == "independent_evaluator", "The cached engine admission scope differs")
    if selector in ORDINARY_G02:
        need(record["scope"] == "ordinary_lanecreate_g02_live"
             and record["executor"] == "independent_evaluator"
             and record["nextest_config_sha256"] == NEXT_CONFIG_SHA
             and hashlib.sha256(NEXT_CONFIG.read_bytes()).hexdigest() == NEXT_CONFIG_SHA,
             "The ordinary G02 admission scope or nextest configuration differs")
    if selector == CRDT_STACK_PROBE:
        need(record["scope"] == "cached_g02_stack_diagnostic_only"
             and record["executor"] == "independent_evaluator", "The stack diagnostic admission differs")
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
