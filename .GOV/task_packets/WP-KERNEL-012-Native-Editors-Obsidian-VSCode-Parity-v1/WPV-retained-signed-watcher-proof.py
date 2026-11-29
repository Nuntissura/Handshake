"""Run the retained MT-094 signed startup and shutdown case without a build.

Unlike the client-only proof, this admission permits two test-owned Palmistry
children. Their survivor store is isolated before the private job can start.
The result supplies targeted PT-014-A/C evidence without an MT verdict.
"""

import json
import os
from pathlib import Path
import re
import shutil
import sys
import types
import xml.etree.ElementTree as ET

PACKET = Path(__file__).resolve().parent
ENTRY = "WPV-retained-signed-watcher-proof.py"
SHARED = PACKET / "WPV-retained-native-proof.py"
SHARED_SHA = "77f48f423f0db26dc19db062a4ada473aaea81bf0e98e328a9fc282ffe341070"
ADMISSION = "pt014_retained_signed_watcher_proof_admission_20261129"
ACTOR = "/root/mt094_signed_iv"
PHASE_NAME = "MT-094/pt014-signed-watcher-20261129"
FIXTURE_NAME = "handshake-test/wp-kernel-012-mt-094"
BINARY_ID = "handshake-native::test_palmistry_launch"
CASE = "signed_current_owned_launch_binds_actual_child_and_retains_clean_shutdown"
TEST_SHA = "78b5a1196db2efdc1799730ff00ce5f22b2d851361cfaabe1c79e5b58892efd2"
WATCHER_SHA = "6dab79e208b19302247970e39fe4e8598285e3014ab50908abbeb2d0623c0d44"
NATIVE_COMPILE_SHA = "6a196620d522fdf5a14f9b6c6b703ee96ddbec6023061d0feae7ae7e1a5d32f4"
BUILD_SHA = "0f18f45e7b86d19c6c829f7e8adb4f9468232d6e1c3a813609daae0fc6417e2b"
COMMAND_SHA = "41b45ba13364048934b0e210a2a88f9f44219d2465521b36c1fe83f888cc891a"
RELEASE_SHA = "6c44b99beeb36bd1fdb5dda47fbe6a62c86e1f801e53e9fa88e65abc88196180"


def need(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def load_shared():
    import hashlib

    raw = SHARED.read_bytes()
    need(hashlib.sha256(raw.replace(b"\r\n", b"\n")).hexdigest() == SHARED_SHA,
         "The retained native helper changed")
    module = types.ModuleType("mt094_pinned_native_helper")
    module.__file__ = str(SHARED)
    exec(compile(raw, str(SHARED), "exec"), module.__dict__)
    return module


def published_admission(api, gov_head):
    mt = PACKET / "MT-094.json"
    data = mt.read_bytes().replace(b"\r\n", b"\n")
    for path in (mt, Path(__file__).resolve()):
        actual = path.read_bytes().replace(b"\r\n", b"\n")
        expected = api.git(api.GOV, "show", f"{gov_head}:{path.relative_to(api.GOV).as_posix()}")
        need(actual == expected, f"Unpublished signed proof input: {path.name}")
    record = json.loads(data)[ADMISSION]
    need((record["candidate"], record["tree"], record["source_pe_commit"], record["actor"])
         == (api.CANDIDATE, api.TREE, api.SOURCE, ACTOR)
         and record["entrypoint_sha256"] == api.digest(Path(__file__).read_bytes().replace(b"\r\n", b"\n"))
         and record["test_entrypoint"] == {
             "command": f"python -I -B {ENTRY}",
             "config_files": ["MT-094.json", "WPV-nextest-native.toml"],
         }, "The published MT-094 runtime admission differs")
    return api.digest(data)


def retained_watcher_inputs(api, base, source_inputs):
    build_dir = api.WP / "MT-094/pt014-watcher-exe-build-20261129"
    build = base.read_json(build_dir / "build-result.json", BUILD_SHA, build_dir)
    command = base.read_json(build_dir / "palmistry-build-command.json", COMMAND_SHA, build_dir)
    release = base.read_json(build_dir / "slot-reconciled-release-by-owner.json", RELEASE_SHA, build_dir)
    prior = build["inputs_before"]
    need((build["candidate"], build["frozen_source"], build["native_host_machine"])
         == (api.CANDIDATE, api.SOURCE, "0xaa64")
         and prior["export_identity"] == source_inputs["export_identity"]
         and prior["retained_test_binary_sha256"] == TEST_SHA
         and build["status"] == 1 and build["retain_slot"] and "cleanup_error" not in build
         and command["exit_code"] == 0 and release["original_inner_exit"] == 0
         and release["original_result_sha256"] == BUILD_SHA
         and release["owner"] == build["owner"]
         and release["outcome"] == "RECONCILED_OWNED_SLOT_RELEASED"
         and release["process_stops_in_reconciliation"] == 0
         and release["after"]["slot_exists"] is False
         and release["after"]["original_pids_live"] == release["after"]["named_build_images"]
         == release["after"]["waiters"] == [], "Watcher build and reconciled slot evidence differ")
    watcher = api.TARGET / "debug/palmistry.exe"
    test = api.TARGET / "debug/deps/test_palmistry_launch-c5d8797f1fdbc717.exe"
    native = base.read_json(api.COMPILE / "compile-list-command.json", NATIVE_COMPILE_SHA, api.WP)
    for path, digest, receipt in ((watcher, WATCHER_SHA, command), (test, TEST_SHA, native)):
        with base.checked_file(path, digest, api.TARGET).open("rb") as stream:
            base.pe_machine(stream)
        need(receipt["started_unix_ns"] <= path.stat().st_mtime_ns <= receipt["completed_unix_ns"],
             f"Retained PE did not originate in its admitted compile: {path.name}")
    return {
        "watcher_build_result_sha256": BUILD_SHA,
        "watcher_build_command_sha256": COMMAND_SHA,
        "watcher_build_release_sha256": RELEASE_SHA,
        "signed_proof_binaries": {str(watcher): WATCHER_SHA, str(test): TEST_SHA},
    }


def retained_metadata(api, base):
    cargo = base.read_json(api.RECOVERY / "cargo-metadata.json", api.CARGO_META_SHA, api.WP)
    listed = base.read_json(api.RECOVERY / "native-binaries.json", api.BINARY_META_SHA, api.WP)
    test = listed["rust-binaries"][BINARY_ID]
    package = next((item for item in cargo["packages"] if item["id"] == test["package-id"]), None)
    need(package is not None and test["package-id"] in cargo["workspace_members"]
         and package["name"] == "handshake-native"
         and Path(package["manifest_path"]) == api.NATIVE / "Cargo.toml"
         and (test["binary-id"], test["binary-name"], test["kind"], test["build-platform"], Path(test["binary-path"]))
         == (BINARY_ID, "test_palmistry_launch", "test", "target",
             api.TARGET / "debug/deps/test_palmistry_launch-c5d8797f1fdbc717.exe"),
         "Recovered Nextest metadata does not bind the retained signed test")
    listed["rust-binaries"] = {BINARY_ID: test}
    return listed


class WatcherProof:
    def __init__(self, api, base, exporter, measure):
        self.api = api
        self.base = base
        self.exporter = exporter
        self.measure = measure
        self.phase = api.WP / PHASE_NAME
        self.fixture = api.ARTIFACTS / FIXTURE_NAME
        self.survivors = self.phase / "survivors"
        self.watcher = api.TARGET / "debug/palmistry.exe"

    def inputs(self):
        common = self.api.verify_inputs(self.base, self.exporter)
        return {
            **common,
            **retained_watcher_inputs(self.api, self.base, common),
            "watcher_runtime_admission_sha256": published_admission(self.api, common["governance_commit"]),
        }

    def preflight(self):
        base, api = self.base, self.api
        need(not any(os.path.lexists(path) for path in (self.phase, self.fixture, api.SLOT))
             and not list(api.WP.glob(".build-slot-wait-*")) and not self.measure["build_census"](),
             "Proof phase, canonical fixture leaf, build slot, waiter or compiler is active")
        base.checked_file(self.phase.parent, boundary=api.WP, directory=True)
        base.checked_file(self.fixture.parent, boundary=api.ARTIFACTS, directory=True)
        need((self.phase / "../../../../Handshake_Artifacts" / FIXTURE_NAME).resolve() == self.fixture,
             "The retained test's CWD-relative fixture path escapes the admitted leaf")
        need(shutil.disk_usage(api.TARGET).free >= self.measure["MIN_FREE_AT_START"],
             "Native runtime disk guard failed")
        retained_metadata(api, base)
        return self.inputs()

    def command(self):
        phase = self.phase
        return [str(self.api.NEXT), "nextest", "run", "--config-file", str(phase / "native-nextest.toml"),
                "--profile", "default", "--cargo-metadata", str(phase / "cargo-metadata.json"),
                "--binaries-metadata", str(phase / "native-binaries.json"),
                "--workspace-remap", str(phase), "--no-fail-fast", "--run-ignored", "only",
                "-E", f"binary_id(={BINARY_ID}) & test(={CASE})"]

    def binding(self, phase, deep):
        base, api = self.base, self.api
        need(phase == self.phase, "Runtime phase differs")
        binding = base.read_json(phase / "runtime-admission.json", boundary=phase)
        marker = base.checked_file(api.SLOT / "owner.txt", boundary=api.WP)
        need(marker.read_text(encoding="ascii").strip() == binding["slot_owner"], "Build slot owner changed")
        if deep:
            need(binding["inputs"] == self.inputs(), "Signed proof inputs changed")
        for name, sha in binding["file_hashes"].items():
            base.checked_file(phase / name, sha, phase)
        base.checked_file(api.NEXT, api.NEXT_SHA)
        return binding, self.command()

    def bind_runtime(self, adapter, quiet):
        base, api = self.base, self.api
        quiet["bind_base"](base, adapter, None, None)
        base.phase_input = self.binding
        base.test_command = lambda phase, mode, value: [
            str(Path(sys.executable).resolve()), "-I", "-B", str(Path(__file__).resolve()), mode, value,
        ]
        environment = base.runtime_env

        def survivor_env(result, _candidate):
            return {**environment(result, api.SOURCE), "HANDSHAKE_PALMISTRY_SURVIVOR_DIR": str(self.survivors)}

        base.runtime_env = survivor_env
        allowed = {Path(sys.executable).name.lower(), api.NEXT.name.lower(),
                   "test_palmistry_launch-c5d8797f1fdbc717.exe", "palmistry.exe", "conhost.exe"}
        observe = base.observe

        def observe_exact(job, stage, stream):
            sample = observe(job, stage, stream)
            need(all(name is None or name.lower() in allowed
                     for name in sample["observed_owned_job_members"].values()),
                 "An unexpected executable entered the private watcher job")
            return sample

        base.observe = observe_exact
        adapter["install_audit"](base)

    def run_enrolled_child(self, mode, value):
        base, phase = self.base, self.phase
        result = base.checked_file(phase / "runtime", boundary=phase, directory=True)
        need(base.assigned(base.current_process()), "Private child requires its preassigned job")
        enrollment = base.read_json(result / f"{mode[2:]}-enrolled.json", boundary=result)
        need(enrollment == {"pid": os.getpid(), "value": value,
                            "admission_sha256": base.digest(phase / "runtime-admission.json")},
             "Private child lacks its exact enrollment")
        if mode == "--holder":
            need(re.fullmatch(r"hsk-mt218-[a-f0-9]{32}", value), "Private desktop name differs")
            return base.desktop_holder(phase, value)
        for path, boundary in ((self.survivors, phase), (self.fixture, self.api.ARTIFACTS)):
            directory = base.checked_file(path, boundary=boundary, directory=True)
            need(not any(directory.iterdir()), f"Watcher output area is not fresh: {directory.name}")
        base.CWD = base.checked_file(phase, boundary=self.api.WP, directory=True)
        return base.private_bootstrap(phase, value)

    def stage_inputs(self, owner, inputs):
        base, api, phase = self.base, self.api, self.phase
        self.fixture.mkdir()
        self.survivors.mkdir()
        for source, name, sha in (
            (api.NATIVE / "Cargo.toml", "Cargo.toml", inputs["native_manifest_sha256"]),
            (api.RECOVERY / "cargo-metadata.json", "cargo-metadata.json", api.CARGO_META_SHA),
        ):
            data = base.checked_file(source, sha, api.WP).read_bytes()
            need(api.digest(data) == sha, f"Retained input changed during copy: {name}")
            with (phase / name).open("xb") as stream:
                stream.write(data)
        base.write_json(phase / "native-binaries.json", retained_metadata(api, base))
        self.measure["configuration"](phase / "native-nextest.toml", api.CONFIG, phase / "nextest")
        names = ("Cargo.toml", "cargo-metadata.json", "native-binaries.json", "native-nextest.toml")
        binding = {"commit": api.CANDIDATE, "tree": api.TREE, "slot_owner": owner, "inputs": inputs, "case": CASE,
                   "file_hashes": {name: base.digest(phase / name) for name in names}}
        base.write_json(phase / "runtime-admission.json", binding)
        return binding

    def check_output(self, binding, status, audit, desktop):
        base, phase = self.base, self.phase
        runtime = phase / "runtime"
        invocation = base.read_json(runtime / "runtime-command.json", boundary=runtime)
        env = invocation["env"]
        need(audit["admission"] == binding and audit["nextest_exit"] == status
             and audit["final_input_readback"] == "matched"
             and audit["architecture"]["native_host_machine"] == "0xaa64"
             and audit["operator_audit"] == "unchanged observed desktop, clipboard, focus and order"
             and all(audit["valid_focus_samples"].values()) and audit["job"]["terminated"] == 0
             and desktop["present_before_bootstrap"] and desktop["absent_after_drain"]
             and desktop["observation_handle_closed"] and invocation["argv"] == self.command()
             and Path(invocation["cwd"]) == phase
             and all(Path(env[name]) == runtime / "tmp" for name in ("TEMP", "TMP", "TMPDIR"))
             and env["HANDSHAKE_PROOF_SOURCE_SHA"] == self.api.SOURCE
             and Path(env["CARGO_TARGET_DIR"]) == self.api.TARGET and "HANDSHAKE_PALMISTRY_EXE" not in env
             and Path(env["HANDSHAKE_PALMISTRY_SURVIVOR_DIR"]) == self.survivors,
             "Owned runtime or private watcher isolation proof is incomplete")
        for name, sha in audit["sha256"].items():
            base.checked_file((phase if name.startswith("nextest/") else runtime) / name, sha, phase)
        junit = base.checked_file(phase / "nextest/default/junit.xml", boundary=phase)
        root = ET.fromstring(junit.read_bytes())
        suites = root.findall("testsuite")
        need(root.tag == "testsuites" and len(suites) == 1 and suites[0].get("name") == BINARY_ID,
             "JUnit selected an unexpected suite")
        cases = suites[0].findall("testcase")
        need(len(cases) == 1 and cases[0].get("name") == CASE and cases[0].get("classname") == BINARY_ID,
             "JUnit selected an unexpected case")
        tags = [item.tag for item in cases[0] if item.tag not in {"system-err", "system-out"}]
        need(tags == ([] if status == 0 else ["failure"]), "JUnit differs from the exact case exit")
        path_hash = self.api.digest(str(self.watcher).casefold().encode("utf-8"))
        handles = base.checked_file(runtime / "job-retained-handles.jsonl", boundary=runtime)
        rows = [json.loads(line) for line in handles.read_text(encoding="utf-8").splitlines()]
        watcher_rows = [row for row in rows if row.get("kind") == "bind-live-handle"
                        and row.get("image", "").casefold() == self.watcher.name.casefold()]
        need(len(watcher_rows) <= 2 and all(row["image_sha256"] == path_hash
                                          and row["is_process_in_job"] for row in watcher_rows),
             "An observed watcher was outside the exact owned test scope")
        return {"case": CASE, "result": "PASS" if status == 0 else "FAIL",
                "observed_owned_watcher_pids": [row["pid"] for row in watcher_rows],
                "expected_watcher_image_path_sha256": path_hash, "junit_sha256": base.digest(junit)}

    def output_digests(self):
        outputs = {}
        for name, path, boundary in (
            ("fixture_files", self.fixture, self.api.ARTIFACTS),
            ("isolated_survivor_files", self.survivors, self.phase),
        ):
            root = self.base.checked_file(path, boundary=boundary, directory=True)
            outputs[name] = {item.name: self.base.digest(self.base.checked_file(item, boundary=root))
                             for item in sorted(root.iterdir())}
        return outputs

    def run(self, inputs):
        api, base, phase = self.api, self.base, self.phase
        need(not list(api.WP.glob(".build-slot-wait-*")) and not self.measure["build_census"](),
             "A build waiter or compiler appeared before acquisition")
        api.SLOT.mkdir()
        marker = api.SLOT / "owner.txt"
        owner = f"mt094-pt014-signed-watcher {ACTOR} {base.now()} pid={os.getpid()}"
        with marker.open("x", encoding="ascii") as stream:
            stream.write(owner + "\n")
        phase.mkdir()
        record = {"scope": "MT-094 PT-014-A/C targeted signed startup and shutdown evidence only",
                  "owner": owner, "inputs": inputs}
        status, retain, launched, drained = 124, False, False, False
        try:
            binding = self.stage_inputs(owner, inputs)
            base.phase_input(phase, True)
            launched = True
            status = base.supervise(phase)
            retain = status == 125
            if not retain:
                runtime = phase / "runtime"
                audit = base.read_json(runtime / "runtime-result.json", boundary=runtime)
                desktop = base.read_json(runtime / "desktop-retirement.json", boundary=runtime)
                need(not audit["retain_slot"] and audit["job"]["active"] == 0
                     and "cleanup_error" not in audit and not {"error", "close_error"} & desktop.keys(),
                     "Private job or desktop retirement is uncertain")
                drained = True
                record["runtime_result_sha256"] = base.digest(runtime / "runtime-result.json")
                record["desktop_retirement_sha256"] = base.digest(runtime / "desktop-retirement.json")
                record.update(self.output_digests())
                if status in (0, 100):
                    record["proof"] = self.check_output(binding, status, audit, desktop)
        except Exception as error:
            status = 124
            retain |= launched and not drained
            record["error"] = str(error)
        finally:
            retain |= bool(self.measure["build_census"]())
            if not retain:
                need(base.checked_file(marker, boundary=api.WP).read_text(encoding="ascii").strip() == owner
                     and list(api.SLOT.iterdir()) == [marker], "Slot no longer belongs solely to this proof")
            record.update(status=status, retained_slot=retain, completed_utc=base.now())
            receipt = phase / "proof-result.json"
            base.write_json(receipt, record)
            if not retain:
                marker.unlink()
                api.SLOT.rmdir()
                base.write_json(phase / "slot-release-by-owner.json",
                                {"owner": owner, "exit_code": status, "receipt_sha256": base.digest(receipt),
                                 "slot_absent": not api.SLOT.exists(), "empty_census": [], "released_utc": base.now()})
        return 125 if retain else status


def main():
    need(os.name == "nt", "The retained signed watcher proof requires Windows")
    args = sys.argv[1:]
    api = load_shared()
    exporter, measure, adapter, quiet, base = api.load_helpers()
    proof = WatcherProof(api, base, exporter, measure)
    if len(args) == 2 and args[0] in {"--holder", "--bootstrap"}:
        proof.bind_runtime(adapter, quiet)
        return proof.run_enrolled_child(*args)
    need(not args or args == ["--readback-only"], "Use the exact signed watcher command or read-only preflight")
    inputs = proof.preflight()
    if args:
        print(json.dumps(inputs, indent=2))
        return 0
    proof.bind_runtime(adapter, quiet)
    return proof.run(inputs)


if __name__ == "__main__":
    sys.exit(main())
