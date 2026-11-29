"""Run the single published MT-197 private HTML keyboard confirmation."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

ENTRYPOINT = Path(__file__).resolve()
PACKET = ENTRYPOINT.parent
KERNEL = PACKET.parents[2]
REF = "refs/heads/gov_kernel"
CONFIG = PACKET / "MT-197.json"
ADMISSION = "ac197_3_exact_handle_prototype_admission_20261129"
ARTIFACTS = Path(os.environ.get("HANDSHAKE_ARTIFACTS_ROOT", KERNEL.parent / "Handshake_Artifacts"))
WP = (ARTIFACTS / "WP-KERNEL-012").resolve(strict=True)


def require(ok, reason):
    if not ok:
        raise RuntimeError(reason)


def sha(raw):
    return hashlib.sha256(raw).hexdigest()


def git(*args):
    return subprocess.check_output(["git", "--no-optional-locks", "-C", str(KERNEL), *args], timeout=20)


def published_config():
    branch = git("symbolic-ref", "HEAD").decode().strip()
    local = git("rev-parse", "HEAD").decode().strip()
    remote = git("ls-remote", "--exit-code", "origin", REF).decode().split()
    require(branch == REF and remote == [local, REF], "Kernel branch differs from its published tip")
    files = (ENTRYPOINT, CONFIG)
    raw = [file.read_bytes().replace(b"\r\n", b"\n") for file in files]
    for file, data in zip(files, raw, strict=True):
        require(git("show", f"{local}:{file.relative_to(KERNEL).as_posix()}") == data,
                f"Unpublished entrypoint or config: {file.name}")
    record = json.loads(raw[1])[ADMISSION]
    require(record["entrypoint_sha256"] == sha(raw[0])
            and record["test_entrypoint"] == {
                "command": f"python -I -B {ENTRYPOINT.name}", "config_files": [CONFIG.name]},
            "Typed entrypoint binding differs")
    return record


def checked_path(relative):
    path = (WP / relative).resolve(strict=True)
    require(path.is_file() and path.is_relative_to(WP), f"Invalid artifact path: {relative}")
    return path


def verify_inputs(record):
    for relative, expected in record["artifact_sha256"].items():
        require(sha(checked_path(relative).read_bytes()) == expected, f"Artifact pin differs: {relative}")
    probe = json.loads(checked_path(record["inert_proof"]).read_bytes())
    initial = probe["initial_live_attestation"]
    negative = probe["injected_live_image_denial"]
    retired = probe["exact_retirement"]
    require(negative == {"pid": initial["pid"], "wait": 258, "still_unresolved": True}
            and retired["pid"] == initial["pid"] and retired["retained_creation_time"] == initial["creation_time"]
            and retired["retained_wait"] == 0 and retired["state"] == "exact_previously_attested_object_signaled"
            and probe["natural_drain"] == {"active": 0, "pids": []},
            "Controlled observer cases do not establish live rejection and exact retirement")


def main():
    require(os.name == "nt" and Path.cwd().resolve() == PACKET, "Run from the canonical packet directory on Windows")
    args = sys.argv[1:]
    require(not args or args == ["--readback-only"], "Use the exact command, optionally with --readback-only")
    record = published_config()
    require(record["attempts_authorized"] == 1 and record["scope"] == "isolated static Handpick prototype"
            and record["status"] == "ADMITTED", "The one private prototype attempt is not admitted")
    verify_inputs(record)
    controller = checked_path(record["controller"])
    run = controller.parent / "run-01"
    require(not os.path.lexists(run), "The private prototype run was already started")
    if args:
        print(json.dumps({"actor": record["actor"], "run": str(run), "inputs_verified": True}))
        return 0
    attempt = subprocess.run([sys.executable, "-E", "-s", "-B", str(controller)], cwd=controller.parent,
                             stdin=subprocess.DEVNULL, creationflags=subprocess.CREATE_NO_WINDOW)
    verify_inputs(record)
    require(published_config() == record, "Published proof configuration changed during the run")
    summary_path = run / "private-receipt.json"
    receipt = json.loads(summary_path.read_bytes())
    print(json.dumps({"run": str(run), "controller_exit": attempt.returncode,
                      "receipt_sha256": sha(summary_path.read_bytes()), "error": receipt.get("error")}))
    if attempt.returncode:
        return attempt.returncode
    result_path = run / "browser-results.json"
    require(sha(result_path.read_bytes()) == receipt["outputs_sha256"][result_path.name], "Result hash differs")
    result = json.loads(result_path.read_bytes())
    require(receipt.get("natural_drain") is True and receipt["job"]["active"] == 0 and not receipt["job"]["pids"]
            and not receipt.get("forced_owned_cleanup") and receipt["desktop_focus_z_order_clipboard_unchanged"] is True
            and receipt["inputs_unchanged"] is True, "Incomplete private descent or operator proof")
    require(result["passed"] is True and result["exactExpectedOutcomes"] is True
            and result["completeUniqueCaseTable"] is True and len(result["cases"]) == 28
            and result["successorPassed"] == 18 and result["baselineDefectsReproduced"] is True,
            "Exact Handpick behavior result is incomplete")
    print(json.dumps({"browser_result_sha256": sha(result_path.read_bytes()), "scope": record["scope"]}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
