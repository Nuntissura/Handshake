"""Run MT-092 PT-012-C on one retained native test binary.

The union entrypoint builds and may provision a backend. This packet-private
entrypoint only runs the committed one-case selection on a Windows private
desktop. The MT admission, compiler receipts and owned-process helpers are
digest-bound. Its receipt is targeted evidence, never an MT verdict.
"""

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import xml.etree.ElementTree as ET

PACKET = Path(__file__).resolve().parent
GOV = PACKET.parents[2]
PROJECT = GOV.parent
PRODUCT = PROJECT / "wtc-WP-KERNEL-012"
ARTIFACTS = Path(os.environ.get("HANDSHAKE_ARTIFACTS_ROOT", PROJECT / "Handshake_Artifacts")).resolve()
WP = ARTIFACTS / "WP-KERNEL-012"
PHASE = WP / "MT-092/pt012c-client-selftest-20261129"
SLOT = WP / ".build-slot"
OWNER = WP / "MT-215/eval-agent"
EXPORT = OWNER / "export-current"
TARGET = OWNER / "target"
NATIVE = EXPORT / "src/frontend/handshake_native"
RECOVERY = WP / "MT-175/diag-three-metadata-recovery-20261129"
COMPILE = WP / "MT-175/diag-three-compile-20261129"
NEXT = PROJECT / "gov-runtime/tools/cargo-nextest/0.9.146/cargo-nextest.exe"
CONFIG = PACKET / "WPV-nextest-native.toml"
NEXT_SHA = "124cf1963c7c4c43cfc698e17daf441eb8ab8e160c053d83ebe2d40e82834f4c"
CONFIG_SHA = "790f1077eaba5580d2ba8732e0d2ffed8ea1b5dd4badefc2b8da07c6fb0da91f"
CANDIDATE = "7ce0891ad40bada686763e2777c5cbfe10b211cf"
TREE = "e2f54a566767c0cc1cf2c8672c78dc47fb37cc25"
SOURCE = "6439be9d7b71f341049f00a10f341f45ede9924e"
SOURCE_TREE = "8f867032dae86d26cf77208859d0f284f632c957"
SCOPE = b"src/frontend/handshake_app_state/"
ADMISSION = "retained_headless_client_proof_admission_20261129"
ACTOR = "/root/mt092_scoped_iv"
BINARY_ID = "handshake-native::test_crash_client_install"
CASE = "crash_client_install_signals_minidumper_and_dumps_out_of_process"
FILTER = f"binary_id(={BINARY_ID}) & test(={CASE})"
TEST = TARGET / "debug/deps/test_crash_client_install-bd73be43094c7644.exe"
CHILD = TARGET / "debug/handshake-native.exe"
PE_PINS = {
    TEST: "94035d2d4a8713764a526efc8f7f7e152cfc916b51f3ffebada48e5ec9690793",
    CHILD: "a7324d5970cf5ab5b8644e59110670f12f534660ca935c4f106ba3a431980665",
}
BINARY_META_SHA = "f9c0dc22407bc4949c5a31e2b06e9c010e49a91418478137d35584f0323707ff"
CARGO_META_SHA = "39baafaf7fe311d0487ea1b2f84ca90aa27fd14faf4a655857981de1f392815c"
HELPER_PINS = {
    "MT-218/gui-baseline-long-path-prep-20261129/export-current.py":
        "d4c5e1b05edc2556472b5ab6361c440383eb0ea51068d226399ac1e2566779c0",
    "MT-218/gui-baseline-long-path-prep-20261129/measure-warm-baseline.py":
        "94c96d3aff821f7df23ceb7b382bb9a3406254fb347dfc02045e3a40ef4311ef",
    "MT-218/private-runtime-post-prime-prep-20261129/run-current-private-native.py":
        "e7f76b8fd64e2d7bbd5b1856a118be29f0f54e963d33c3dd77121787990de43a",
    "MT-218/private-runtime-quiet-reuse-prep-20261129/run-quiet-reuse-private-native.py":
        "857ea78f8b70552d33e85dd6313605c7436cf58230e0a1760d9bb295dbf794a3",
    "MT-218/private-runtime-adapter-prep-20261129/run-private-native-nextest.py":
        "adf007794801a2e43323bdb7dfda7466dd6ac52d1c6cb80c453bde1afc7d19c4",
    "MT-213/s3-winsta-retained-job-eval-20261129/run-s3-winsta-retained-job.py":
        "42b9fb29c1351901aa4f72c15becedb87e595ff1043aa30c52169b6f98675802",
}


def need(condition, message):
    if not condition:
        raise RuntimeError(message)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def load_helpers():
    def source(name, expected):
        path = WP / name
        need(path == path.resolve(strict=True)
             and not path.lstat().st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT,
             f"Unbound helper path: {name}")
        data = path.read_bytes()
        need(digest(data) == expected, f"Helper pin differs: {name}")
        scope = {"__file__": str(path), "__name__": "mt092_pinned_helper"}
        exec(compile(data, str(path), "exec"), scope)
        return scope

    exporter, measure, adapter, quiet = (
        source(name, HELPER_PINS[name]) for name in (
            "MT-218/gui-baseline-long-path-prep-20261129/export-current.py",
            "MT-218/gui-baseline-long-path-prep-20261129/measure-warm-baseline.py",
            "MT-218/private-runtime-post-prime-prep-20261129/run-current-private-native.py",
            "MT-218/private-runtime-quiet-reuse-prep-20261129/run-quiet-reuse-private-native.py",
        )
    )
    # load_base, bind_base and install_audit each check their transitive source pins.
    need(adapter["BASE_SHA"] == HELPER_PINS[adapter["BASE"].relative_to(WP).as_posix()]
         and adapter["HANDLES_SHA"] == HELPER_PINS[adapter["HANDLES"].relative_to(WP).as_posix()],
         "Transitive private helper pins differ")
    base = adapter["load_base"]()
    need((base.WP, base.EXPORT, base.TARGET, base.CWD, exporter["PRODUCT"])
         == (WP, EXPORT, TARGET, NATIVE, PRODUCT), "Retained native coordinates differ")
    return exporter, measure, adapter, quiet, base


def git(root, *args):
    return subprocess.check_output(
        ["git", "--no-optional-locks", "-C", str(root), *args],
        stdin=subprocess.DEVNULL, creationflags=subprocess.CREATE_NO_WINDOW, timeout=30,
    )


def published_head(root, branch):
    local = git(root, "rev-parse", "HEAD").decode("ascii").strip()
    need(git(root, "symbolic-ref", "HEAD").decode("ascii").strip() == branch
         and git(root, "ls-remote", "--exit-code", "origin", branch).decode("ascii").split()
         == [local, branch], f"Published branch does not match current checkout: {branch}")
    return local


def admission():
    path = PACKET / "MT-092.json"
    data = path.read_bytes()
    record = json.loads(data)[ADMISSION]
    need(
        (record["candidate"], record["tree"], record["source_pe_commit"], record["actor"])
        == (CANDIDATE, TREE, SOURCE, ACTOR)
        and record["test_entrypoint"] == {
            "command": "python -I -B WPV-retained-native-proof.py",
            "config_files": ["MT-092.json", "WPV-nextest-native.toml"],
        }
        and digest(Path(__file__).read_bytes().replace(b"\r\n", b"\n")) == record["entrypoint_sha256"],
        "The typed MT-092 proof admission differs",
    )
    return digest(data.replace(b"\r\n", b"\n"))


def verify_inputs(base, exporter):
    gov_head = published_head(GOV, "refs/heads/gov_kernel")
    for path in (Path(__file__).resolve(), PACKET / "MT-092.json", CONFIG):
        blob = git(GOV, "show", f"{gov_head}:{path.relative_to(GOV).as_posix()}")
        need(path.read_bytes().replace(b"\r\n", b"\n") == blob,
             f"Entrypoint or config is not the published file: {path.name}")
    need(published_head(PRODUCT, "refs/heads/feat/WP-KERNEL-012") == CANDIDATE
         and git(PRODUCT, "rev-list", "--parents", "-n", "1", CANDIDATE).decode().split()
         == [CANDIDATE, SOURCE]
         and git(PRODUCT, "rev-parse", f"{CANDIDATE}^{{tree}}").decode().strip() == TREE
         and git(PRODUCT, "status", "--porcelain=v1", "-z") == b"?? .gameplan-active\0",
         "Product identity differs from the admitted candidate")
    diff = git(PRODUCT, "diff", "--name-status", "--no-renames", "-z", SOURCE, CANDIDATE, "--").split(b"\0")
    need(diff[-1] == b"" and diff[:-1:2] == [b"A"] * 4
         and set(diff[1:-1:2]) == {SCOPE + name for name in (
             b"Cargo.toml", b"Cargo.lock", b"motion/Cargo.toml", b"motion/src/lib.rs",
         )}, "Candidate changes intersect or exceed the admitted motion-only scope")
    result = base.read_json(RECOVERY / "metadata-recovery-result.json",
                            "550b3b2f411b7b8d3a729d5208a474da7980b670465a6346b5c032dccdef0030", WP)
    release = base.read_json(RECOVERY / "slot-release-by-owner.json",
                             "63e1ce65894f4d31b3d32c4c6670c8fd43f7668c0a01e8d790899c456ba430f2", WP)
    need((result["commit"], result["tree"], result["status"]) == (SOURCE, SOURCE_TREE, "METADATA_RECOVERED")
         and result["metadata_natural_drain"] and result["tests_executed"] == result["new_compiles"] == 0
         and release["owner"] == result["owner"] and release["exit_code"] == 0 and release["slot_absent"]
         and release["empty_census"] == [] and result["binary_sha256"][str(TEST)] == PE_PINS[TEST],
         "Retained compile metadata or slot receipt does not cover the test executable")
    identity = base.read_json(OWNER / "export-current.identity", result["identity_sha256"], OWNER)
    need(identity == result["identity"]
         == exporter["checked_identity"](SOURCE, SOURCE_TREE, exporter["tree_entries"](SOURCE))
         and base.cargo_config_snapshot() == result["config_snapshot"], "Retained source or Cargo config changed")
    compile_command = base.read_json(COMPILE / "compile-list-command.json",
                                    "6a196620d522fdf5a14f9b6c6b703ee96ddbec6023061d0feae7ae7e1a5d32f4", WP)
    need(compile_command["exit_code"] == 0, "Original compile command did not exit successfully")
    for path, sha in PE_PINS.items():
        with base.checked_file(path, sha, TARGET).open("rb") as stream:
            base.pe_machine(stream)
        need(compile_command["started_unix_ns"] <= path.stat().st_mtime_ns
             <= compile_command["completed_unix_ns"], f"Retained executable is outside original compile time: {path.name}")
    need(str(CHILD).encode("utf-8").lower() in TEST.read_bytes().lower(),
         "Test PE does not embed the admitted CARGO_BIN_EXE")
    base.checked_file(NEXT, NEXT_SHA)
    base.checked_file(CONFIG, CONFIG_SHA)
    retained_metadata(base)
    return {"governance_commit": gov_head, "mt_admission_sha256": admission(), "commit": CANDIDATE,
            "tree": TREE, "binary_source_commit": SOURCE, "export_identity": identity,
            "binary_sha256": {str(path): sha for path, sha in PE_PINS.items()},
            "native_manifest_sha256": base.digest(NATIVE / "Cargo.toml")}


def retained_metadata(base):
    cargo = base.read_json(RECOVERY / "cargo-metadata.json", CARGO_META_SHA, WP)
    listed = base.read_json(RECOVERY / "native-binaries.json", BINARY_META_SHA, WP)
    build = listed["rust-build-meta"]
    need(Path(cargo["workspace_root"]) == NATIVE and Path(cargo["target_directory"]) == TARGET
         and Path(build["target-directory"]) == TARGET
         and Path(build.get("build-directory") or build["target-directory"]) == TARGET,
         "Retained Nextest, Cargo and package coordinates differ")
    test = listed["rust-binaries"][BINARY_ID]
    package = next((item for item in cargo["packages"] if item["id"] == test["package-id"]), None)
    need(package is not None and test["package-id"] in cargo["workspace_members"]
         and package["name"] == "handshake-native" and Path(package["manifest_path"]) == NATIVE / "Cargo.toml"
         and (test["binary-id"], test["binary-name"], test["kind"], test["build-platform"], Path(test["binary-path"]))
         == (BINARY_ID, "test_crash_client_install", "test", "target", TEST),
         "Retained named test or native package differs")
    matching = [row for row in build["non-test-binaries"][test["package-id"]] if row["kind"] == "bin-exe"]
    need(len(matching) == 1 and matching[0]["name"] == "handshake-native"
         and matching[0]["build-platform"] == "target" and TARGET / matching[0]["path"] == CHILD,
         "Retained metadata does not expose the exact native child PE")
    listed["rust-binaries"] = {BINARY_ID: test}
    return listed


def runtime_command(phase):
    return [str(NEXT), "nextest", "run", "--config-file", str(phase / "native-nextest.toml"),
            "--profile", "default", "--cargo-metadata", str(phase / "cargo-metadata.json"),
            "--binaries-metadata", str(phase / "native-binaries.json"),
            "--workspace-remap", str(phase / "workspace"), "--no-fail-fast", "-E", FILTER]


def runtime_binding(base, exporter, phase, deep):
    need(phase == PHASE, "Runtime phase differs")
    binding = base.read_json(phase / "runtime-admission.json", boundary=phase)
    marker = base.checked_file(SLOT / "owner.txt", boundary=WP)
    need(marker.read_text(encoding="ascii").strip() == binding["slot_owner"], "Build slot changed owner")
    if deep:
        need(binding["inputs"] == verify_inputs(base, exporter), "Frozen inputs changed")
    for name, sha in binding["file_hashes"].items():
        base.checked_file(phase / name, sha, phase)
    base.checked_file(NEXT, NEXT_SHA)
    return binding, runtime_command(phase)


def bind_runtime(base, exporter, adapter, quiet):
    quiet["bind_base"](base, adapter, None, None)
    base.phase_input = lambda phase, deep: runtime_binding(base, exporter, phase, deep)
    base.test_command = lambda phase, mode, value: [
        str(Path(sys.executable).resolve()), "-I", "-B", str(Path(__file__).resolve()), mode, value,
    ]
    base.FORBIDDEN.add("palmistry.exe")
    allowed = {Path(sys.executable).name.lower(), NEXT.name.lower(), TEST.name.lower(), CHILD.name.lower(), "conhost.exe"}
    observe = base.observe

    def observe_exact(job, stage, stream):
        sample = observe(job, stage, stream)
        names = sample["observed_owned_job_members"].values()
        need(all(name is None or name.lower() in allowed for name in names),
             "An unexpected executable entered the private test job")
        return sample

    base.observe = observe_exact
    adapter["install_audit"](base)


def run_enrolled_child(base, mode, value):
    result = base.checked_file(PHASE / "runtime", boundary=PHASE, directory=True)
    need(base.assigned(base.current_process()), "Private child requires its preassigned job")
    enrollment = base.read_json(result / f"{mode[2:]}-enrolled.json", boundary=result)
    need(enrollment == {"pid": os.getpid(), "value": value,
                        "admission_sha256": base.digest(PHASE / "runtime-admission.json")},
         "Private child lacks its exact suspended enrollment")
    if mode == "--holder":
        need(re.fullmatch(r"hsk-mt218-[a-f0-9]{32}", value), "Private desktop name differs")
        return base.desktop_holder(PHASE, value)
    base.CWD = base.checked_file(PHASE / "workspace", boundary=PHASE, directory=True)
    return base.private_bootstrap(PHASE, value)


def stage_inputs(base, measure, owner, inputs):
    selected = retained_metadata(base)
    (PHASE / "workspace").mkdir()
    for source, target, expected in (
        (NATIVE / "Cargo.toml", "workspace/Cargo.toml", inputs["native_manifest_sha256"]),
        (RECOVERY / "cargo-metadata.json", "cargo-metadata.json", CARGO_META_SHA),
    ):
        data = base.checked_file(source, expected, WP).read_bytes()
        need(digest(data) == expected, f"Retained input changed while copying: {source.name}")
        with (PHASE / target).open("xb") as stream:
            stream.write(data)
    base.write_json(PHASE / "native-binaries.json", selected)
    measure["configuration"](PHASE / "native-nextest.toml", CONFIG, PHASE / "nextest")
    files = ("workspace/Cargo.toml", "cargo-metadata.json", "native-binaries.json", "native-nextest.toml")
    binding = {"commit": CANDIDATE, "tree": TREE, "slot_owner": owner, "inputs": inputs,
               "case": CASE, "file_hashes": {name: base.digest(PHASE / name) for name in files}}
    base.write_json(PHASE / "runtime-admission.json", binding)
    return binding


def retired_runtime(base):
    runtime = PHASE / "runtime"
    audit = base.read_json(runtime / "runtime-result.json", boundary=runtime)
    desktop = base.read_json(runtime / "desktop-retirement.json", boundary=runtime)
    need(not audit["retain_slot"] and audit["job"]["active"] == 0
         and "cleanup_error" not in audit and not {"error", "close_error"} & desktop.keys(),
         "Private job or desktop retirement is uncertain")
    return audit, desktop


def check_output(base, binding, status, audit, desktop):
    runtime = PHASE / "runtime"
    invocation = base.read_json(runtime / "runtime-command.json", boundary=runtime)
    need(audit["admission"] == binding and audit["nextest_exit"] == status
         and audit["final_input_readback"] == "matched"
         and audit["architecture"]["native_host_machine"] == "0xaa64"
         and audit["operator_audit"] == "unchanged observed desktop, clipboard, focus and order"
         and all(audit["valid_focus_samples"].values()) and audit["job"]["terminated"] == 0
         and desktop["present_before_bootstrap"] and desktop["absent_after_drain"]
         and desktop["observation_handle_closed"]
         and invocation["argv"] == runtime_command(PHASE) and Path(invocation["cwd"]) == PHASE / "workspace",
         "Owned private runtime or isolated workspace proof is incomplete")
    for name, sha in audit["sha256"].items():
        base.checked_file((PHASE if name.startswith("nextest/") else runtime) / name, sha, PHASE)
    junit = base.checked_file(PHASE / "nextest/default/junit.xml", boundary=PHASE)
    root = ET.fromstring(junit.read_bytes())
    suites = root.findall("testsuite")
    need(root.tag == "testsuites" and len(suites) == 1 and suites[0].get("name") == BINARY_ID,
         "JUnit selected an unexpected suite")
    cases = suites[0].findall("testcase")
    need(len(cases) == 1 and cases[0].get("name") == CASE and cases[0].get("classname") == BINARY_ID,
         "JUnit selected an unexpected case")
    tags = [child.tag for child in cases[0] if child.tag not in {"system-err", "system-out"}]
    need(tags == ([] if status == 0 else ["failure"]), "JUnit result differs from the exact bounded case exit")

    # The pinned helper records only owned image-name/path identities, never process arguments.
    # The compiled integration test's pinned inputs prove the literal headless argument.
    handles = runtime / "job-retained-handles.jsonl"
    child_image = digest(str(CHILD).casefold().encode("utf-8"))
    rows = [json.loads(line) for line in handles.read_text(encoding="utf-8").splitlines()]
    child_rows = [row for row in rows if row.get("kind") == "bind-live-handle"
                  and row.get("image", "").casefold() == CHILD.name.casefold()]
    need(len(child_rows) <= 1 and all(row["image_sha256"] == child_image
                                     and row["is_process_in_job"] for row in child_rows),
         "Observed native child differs from the owned headless executable")
    return {"case": CASE, "result": "PASS" if status == 0 else "FAIL",
            "owned_child_pid_observed": child_rows[0]["pid"] if child_rows else None,
            "expected_child_image_path_sha256": child_image,
            "junit_sha256": base.digest(junit), "isolated_workspace": str(PHASE / "workspace")}


def run(base, exporter, measure, inputs):
    need(not os.path.lexists(SLOT) and not list(WP.glob(".build-slot-wait-*"))
         and not measure["build_census"](), "Build slot, waiter or compiler is active")
    need(shutil.disk_usage(TARGET).free >= measure["MIN_FREE_AT_START"], "Native admission disk guard failed")
    base.checked_file(PHASE.parent, boundary=WP, directory=True)
    SLOT.mkdir()
    marker = SLOT / "owner.txt"
    owner = f"mt092-pt012c {ACTOR} {base.now()} pid={os.getpid()}"
    with marker.open("x", encoding="ascii") as stream:
        stream.write(owner + "\n")
    PHASE.mkdir()
    record = {"scope": "MT-092 PT-012-C targeted callback evidence only", "owner": owner, "inputs": inputs}
    status, retain, launched, drained = 124, False, False, False
    try:
        binding = stage_inputs(base, measure, owner, inputs)
        base.phase_input(PHASE, True)
        launched = True
        status = base.supervise(PHASE)
        retain = status == 125
        if not retain:
            audit, desktop = retired_runtime(base)
            drained = True
            result = PHASE / "runtime"
            record["runtime_result_sha256"] = base.digest(result / "runtime-result.json")
            record["desktop_retirement_sha256"] = base.digest(result / "desktop-retirement.json")
            if status in (0, 100):
                record["proof"] = check_output(base, binding, status, audit, desktop)
    except Exception as error:
        status = 124
        retain |= launched and not drained
        record["error"] = str(error)
    finally:
        retain |= bool(measure["build_census"]())
        if not retain:
            need(base.checked_file(marker, boundary=WP).read_text(encoding="ascii").strip() == owner
                 and list(SLOT.iterdir()) == [marker], "Slot no longer belongs solely to this proof")
        record.update(status=status, retained_slot=retain, completed_utc=base.now())
        receipt = PHASE / "proof-result.json"
        base.write_json(receipt, record)
        if not retain:
            marker.unlink()
            SLOT.rmdir()
            base.write_json(PHASE / "slot-release-by-owner.json",
                            {"owner": owner, "exit_code": status, "receipt_sha256": base.digest(receipt),
                             "slot_absent": not SLOT.exists(),
                             "empty_census": [], "released_utc": base.now()})
    return 125 if retain else status


def main():
    need(os.name == "nt", "This retained native proof requires Windows")
    args = sys.argv[1:]
    exporter, measure, adapter, quiet, base = load_helpers()
    if len(args) == 2 and args[0] in {"--holder", "--bootstrap"}:
        bind_runtime(base, exporter, adapter, quiet)
        return run_enrolled_child(base, *args)
    need(not args or args == ["--readback-only"], "Exact invocation or read-only preflight required")
    need(not os.path.lexists(PHASE), "The one-case proof phase already exists")
    need(not os.path.lexists(SLOT) and not list(WP.glob(".build-slot-wait-*"))
         and not measure["build_census"](), "Build slot, waiter or compiler is active")
    inputs = verify_inputs(base, exporter)
    if args:
        print(json.dumps(inputs, indent=2))
        return 0
    bind_runtime(base, exporter, adapter, quiet)
    return run(base, exporter, measure, inputs)


if __name__ == "__main__":
    sys.exit(main())
