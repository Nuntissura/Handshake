"""Shared probe/union test-round runner: preflight, one process per case, completeness check. Stdlib only.

PURPOSE
  Runs a planned list of Rust test cases (one test binary + one exact selector per case) sequentially, one process per
  case, and writes round records compatible with the WP-KERNEL-012 MT-172 union-02 layout (cases.json, running.json,
  progress.jsonl, results.json, <group>/<n>/meta.json). It replaces one-off bash loops whose known defects were:
  long test names as folder names (MAX_PATH), selectors that matched nothing, `set -u` aborting the loop silently,
  and no final check that every planned case produced a result. It never runs cargo and never deletes anything;
  the only rename it does is moving an interrupted case folder aside inside its own round folder on --resume.
  It does not replace the HBR test entrypoint (CX-VAL-007): the plan file is the declared configuration, commit it.

COMMANDS (python -X utf8 test_round.py ...)
  preflight PLAN               checks only; writes nothing; exit 0 ok, 2 on any finding
  run PLAN [--dry-run] [--resume]
                               preflight, then runs every case; --dry-run == preflight; --resume continues a round
                               whose running.json has the same plan_sha256 and binaries_sha256, skipping ids with a
                               result in progress.jsonl and retrying runner_error ids
  verify ROUND_DIR             completeness check of an existing round against its cases.json; exit 0 / 3 / 4
  plan-from-list --binary EXE --group G --item ITEM --round-dir DIR (--select NAME ... | --filter REGEX)
                 [--append PLAN] [--deps-dir DIR] --out PLAN
                               builds or extends a plan from `<EXE> --list`; unknown --select names are an error
  --self-test                  exercises preflight failures, a run (pass/fail/timeout+tree kill/stack overflow/
                               not_run/runner_error) and the completeness check with a Python stub "exe"; no cargo

PLAN (JSON)
  {"round": "MT-172/r08/union-03",              label (free text)
   "round_dir": "WP-KERNEL-012/MT-172/r08/union-03",   absolute, or relative to the sole artifact root
   "deps_dir": "<dir>",                         optional; relative binary names resolve against it
   "timeout_s": 900,                            per case default
   "env": {"RUST_MIN_STACK": "33554432"},       round env; values may use {case} {round} {artifact_root}
   "required_env": ["RUST_MIN_STACK"],          must be present in each case's effective env (inherited counts)
   "path_budget": {"max_path": 260, "deepest_subpath": 130},
   "hang_cmd": ["procdump", "-ma", "{pid}", "{case}/hang.dmp"],   optional CX-HOST-001 dump before a timeout kill
   "env_paths_outside_root_ok": [],             env keys (*_ROOT/*_DIR) allowed to point outside the artifact root
   "candidate_commit"/"role"/"worktree"/"build_log"/"kind": optional, copied into running.json/results.json
   "cases": [{"id": "c1", "group": "lib", "item": "row8", "binary": "handshake_core-<hash>.exe",
              "selector": "storage::...::test_name", "env": {}, "timeout_s": 900, "origin": "union-01"}]}
  id: [A-Za-z0-9_-]{1,16}, unique. group: [a-z0-9_-]{1,12}. Case folder = <round_dir>/<group>/<n>, n = 1-based order
  of the case inside its group (union-02 layout); test names never become folder names.
  deepest_subpath: longest path expected below a case folder; union-02 measured 116 chars
  (store/surreal-test-store-<32hex>-<32hex>/embedded/MANIFEST-000005), so the default 130 keeps a margin.

PER CASE
  command  <exe> <selector> --exact --nocapture --test-threads=1, stdin closed, cwd = case folder
  env      inherited + plan env + case env; then reserved private dirs (plan may not set them):
           TMP/TEMP/TMPDIR=<case>/tmp, HANDSHAKE_DATA_DIR=<case>/data, HANDSHAKE_SURREAL_TEST_STORE_ROOT=<case>/store,
           HANDSHAKE_ARTIFACTS_ROOT=<verified sole root>
  binary   sha256 recomputed before each launch (binary_sha256); a change since round start is a runner_error
  timeout  optional hang_cmd, then kill of the whole process tree (Windows job object + taskkill /T /F; POSIX
           process group). On Windows the job also kills processes a finished test left behind (leftover_processes).
  outcome  pass (exit 0, "1 passed") | not_run (exit 0, no test ran) | fail (exit 101) | timeout | crash (any other
           exit, e.g. 0xC00000FD/0xC0000005/0xC0000409) | runner_error (exception in this tool; traceback recorded;
           the round continues)
  records  <case>/stdout.log, stderr.log, meta.json; one progress.jsonl line; results.json rewritten after each case

PREFLIGHT FINDINGS (all reported together, exit 2)
  sole artifact root unresolved or HANDSHAKE_ARTIFACTS_ROOT/HANDSHAKE_ARTIFACT_ROOT naming another dir (CX-984-012/013);
  round_dir outside the root, not <WP>/... below it, or containing another Handshake_Artifacts component (HSK-ART-004);
  round_dir parts with trailing dot/space or Windows device names; round_dir already used (without --resume, or
  --resume on a folder without running.json); bad/duplicate id or group (device names refused); missing binary;
  selector not in the binary's --list (listed with inherited + plan env); case folder + deepest_subpath > max_path
  (max_path <= 260, deepest_subpath >= 100); required env missing; reserved env set by the plan; plan *_ROOT/*_DIR
  values (relative ones resolved against the case folder) outside the root. Inherited *_ROOT/*_DIR values outside
  the root are printed as WARNING only. Binary sha256 values are printed and recorded.

OUTPUTS (in round_dir)  cases.json, running.json (+completed_at), progress.jsonl, results.json, round.lock (while
  running), progress.fragment-<t>.txt (a half-written line quarantined on resume), <n>.interrupted-<k>/ (earlier attempts)

EXIT  0 complete (test failures are results, not tool errors; CX-VAL-005), 2 preflight/plan/lock error, 3 incomplete
      (missing or duplicate case results are listed), 4 complete but a runner_error or not_run case needs attention,
      130 interrupted.

RECOVERY
  Exit 2: fix the plan/binaries per the listed findings; nothing was written.
  Interrupted or crashed round: `run PLAN --resume` (same plan bytes). A case folder without a progress line is moved to
  <n>.interrupted-<k> and the case runs again. A stale round.lock whose pid is gone is taken over on --resume.
  Exit 3: `verify ROUND_DIR` lists the ids; rerun with --resume. Exit 4: fix the cause, then --resume retries
  runner_error cases; a not_run case means the selector ran nothing (check it against --list).
  --resume refused because binaries changed: the evidence would mix builds; start a new round_dir.
"""
import argparse
import datetime
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import traceback

IS_WIN = os.name == "nt"
ID_RE = re.compile(r"^[A-Za-z0-9_-]{1,16}$")
GROUP_RE = re.compile(r"^[a-z0-9_-]{1,12}$")
NAME_RE = re.compile(r"^[A-Za-z0-9_.-]*[A-Za-z0-9_-]$")  # round_dir parts: no trailing dot/space (Windows strips them)
WIN_DEVICES = {"con", "prn", "aux", "nul"} | {f"{d}{i}" for d in ("com", "lpt") for i in range(1, 10)}
MIN_DEEPEST = 100  # floor for path_budget.deepest_subpath; --self-test lowers it for its stub only
RESERVED = ("TMP", "TEMP", "TMPDIR", "HANDSHAKE_DATA_DIR", "HANDSHAKE_SURREAL_TEST_STORE_ROOT")
ROOT_VARS = ("HANDSHAKE_ARTIFACTS_ROOT", "HANDSHAKE_ARTIFACT_ROOT")
STACK_OVERFLOW_CODE = 0xC00000FD
LIST_TIMEOUT_S = 120
HANG_CMD_TIMEOUT_S = 120


def now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat()


def norm(p):
    return os.path.normcase(os.path.realpath(os.path.abspath(p)))


def envkey(k):
    return k.upper() if IS_WIN else k


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def write_json(path, obj):
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(obj, f, indent=1)
        f.write("\n")
    os.replace(tmp, path)


# ---------------------------------------------------------------- artifact root (HSK-ART-001, CX-984-001/012/013)

def find_kernel(start):
    d = os.path.dirname(os.path.realpath(start))
    while True:
        if os.path.isdir(os.path.join(d, ".GOV", "codex")):
            return d
        parent = os.path.dirname(d)
        if parent == d:
            return None
        d = parent


def resolve_artifact_root():
    """Returns (root, how, error). Never creates or substitutes a root."""
    kernel = find_kernel(__file__)
    if not kernel:
        return None, None, "kernel checkout (.GOV/codex) not found above this script"
    found = os.path.join(os.path.dirname(kernel), "Handshake_Artifacts")
    if not os.path.isdir(found):
        return None, None, f"sole artifact root {found} does not exist (CX-984-012: never auto-create or substitute)"
    how = "discovery: <kernel parent>/Handshake_Artifacts"
    for var in ROOT_VARS:  # every variable that is set must name the same root
        val = os.environ.get(var)
        if val is None:
            continue
        if not os.path.isabs(val) or norm(val) != norm(found):
            return None, None, f"{var}={val} is not the discovered sole artifact root {found} (CX-984-013)"
        how += f"; env {var} equal"
    return os.path.realpath(found), how, None


# ---------------------------------------------------------------- plan + preflight

def load_plan(path):
    with open(path, "rb") as f:
        raw = f.read()
    return json.loads(raw.decode("utf-8-sig")), hashlib.sha256(raw).hexdigest()


def round_dir_of(plan, art):
    rd = plan.get("round_dir") or ""
    return os.path.abspath(rd if os.path.isabs(rd) else os.path.join(art, rd))


def case_layout(plan, rd):
    """[(case, n, case_dir)] in plan order; n is the 1-based index inside the case's group."""
    counts, out = {}, []
    for c in plan.get("cases") or []:
        g = str(c.get("group", ""))
        counts[g] = counts.get(g, 0) + 1
        out.append((c, counts[g], os.path.join(rd, g, str(counts[g]))))
    return out


def binary_path(plan, case):
    b = str(case.get("binary", ""))
    if os.path.isabs(b) or not plan.get("deps_dir"):
        return os.path.abspath(b)
    return os.path.abspath(os.path.join(plan["deps_dir"], b))


def list_tests(exe, env):
    r = subprocess.run([exe, "--list"], stdin=subprocess.DEVNULL, capture_output=True, env=env,
                       timeout=LIST_TIMEOUT_S)
    names = set()
    for line in r.stdout.decode("utf-8", "replace").splitlines():
        m = re.match(r"^(.+): (test|bench)$", line.strip())
        if m:
            names.add(m.group(1))
    return r.returncode, names


def subst(value, case_dir, rd, art):
    return str(value).replace("{case}", case_dir).replace("{round}", rd).replace("{artifact_root}", art)


def case_env(plan, case, case_dir, rd, art):
    """(effective env, plan-provided keys) for one case, private dirs applied."""
    env = {envkey(k): v for k, v in os.environ.items()}
    provided = {}
    for src in (plan.get("env") or {}, case.get("env") or {}):
        for k, v in src.items():
            provided[envkey(k)] = subst(v, case_dir, rd, art)
    env.update(provided)
    tmp = os.path.join(case_dir, "tmp")
    env.update({"TMP": tmp, "TEMP": tmp, "TMPDIR": tmp,
                "HANDSHAKE_DATA_DIR": os.path.join(case_dir, "data"),
                "HANDSHAKE_SURREAL_TEST_STORE_ROOT": os.path.join(case_dir, "store"),
                "HANDSHAKE_ARTIFACTS_ROOT": art})
    env.pop("HANDSHAKE_ARTIFACT_ROOT", None)
    return env, provided


def list_env(plan, rd, art):
    """Env for `--list`: inherited + plan env (e.g. PATH for DLLs), minus case-scoped values; case dirs do not exist."""
    env = {envkey(k): v for k, v in os.environ.items()}
    for k, v in (plan.get("env") or {}).items():
        if "{case}" not in str(v) and envkey(k) not in RESERVED:
            env[envkey(k)] = subst(v, rd, rd, art)
    return env


def under(path, root):
    p, r = norm(path), norm(root)
    return p != r and p.startswith(r.rstrip(os.sep) + os.sep)


def preflight(plan, art, resume=False, run_lists=True):
    """Returns (errors, info). info: binaries_sha256, listed names, layout."""
    errs, info = [], {"binaries_sha256": {}, "missing_selectors": [], "warnings": []}
    rd = round_dir_of(plan, art)
    info["round_dir"] = rd
    if not plan.get("round_dir"):
        errs.append("plan.round_dir is missing")
    elif not under(rd, art):
        errs.append(f"round_dir {rd} is not below the sole artifact root {art}")
    else:
        rel = os.path.relpath(norm(rd), norm(art)).split(os.sep)
        if len(rel) < 2 or not re.match(r"(?i)^wp-", rel[0]):
            errs.append(f"round_dir must be <WP_ID>/<...> below the root (CX-984-002), got {'/'.join(rel)}")
        bad = [p for p in rel if not NAME_RE.match(p) or p.lower() in WIN_DEVICES]
        if bad:
            errs.append(f"round_dir parts must match {NAME_RE.pattern} (no trailing dot/space, no device names): {bad}")
        if any(p.rstrip(" .").lower() == "handshake_artifacts" for p in rel):
            errs.append(f"round_dir {rd} would create a nested/sibling Handshake_Artifacts (HSK-ART-004)")
    if os.path.isdir(rd) and os.listdir(rd):
        if not resume:
            errs.append(f"round_dir {rd} already exists and is not empty (use a new round_dir, or run --resume)")
        elif not os.path.isfile(os.path.join(rd, "running.json")):
            errs.append(f"--resume refused: {rd} is not empty and has no running.json from this tool")
    cases = plan.get("cases")
    if not isinstance(cases, list) or not cases:
        errs.append("plan.cases is empty or not a list")
        return errs, info
    if not all(isinstance(c, dict) for c in cases):
        errs.append("every plan.cases entry must be a JSON object")
        return errs, info
    for key in ("env", "path_budget"):
        if not isinstance(plan.get(key) or {}, dict):
            errs.append(f"plan.{key} must be a JSON object")
            return errs, info
    t = plan.get("timeout_s", 900)
    if not isinstance(t, (int, float)) or t <= 0:
        errs.append(f"timeout_s must be a positive number, got {t!r}")
    budget = plan.get("path_budget") or {}
    max_path, deepest = budget.get("max_path", 260), budget.get("deepest_subpath", 130)
    if not isinstance(max_path, int) or not 0 < max_path <= 260:
        errs.append(f"path_budget.max_path must be an int in 1..260 (Windows MAX_PATH), got {max_path!r}")
        max_path = 260
    if not isinstance(deepest, int) or deepest < MIN_DEEPEST:
        errs.append(f"path_budget.deepest_subpath must be an int >= {MIN_DEEPEST}, got {deepest!r}")
        deepest = 130
    required = [envkey(k) for k in plan.get("required_env") or []]
    outside_ok = {envkey(k) for k in plan.get("env_paths_outside_root_ok") or []}
    seen, listings, env_seen = {}, {}, set()
    for case, n, cdir in case_layout(plan, rd):
        cid = str(case.get("id", ""))
        tag = f"case {cid or '?'} ({case.get('group')}/{n})"
        if not ID_RE.match(cid):
            errs.append(f"{tag}: id must match {ID_RE.pattern}")
        if cid in seen:
            errs.append(f"{tag}: duplicate id (also case #{seen[cid]})")
        seen.setdefault(cid, len(seen) + 1)
        if not GROUP_RE.match(str(case.get("group", ""))) or str(case.get("group")).lower() in WIN_DEVICES:
            errs.append(f"{tag}: group must match {GROUP_RE.pattern} and not be a Windows device name")
        for k in ("item", "binary", "selector"):
            if not case.get(k):
                errs.append(f"{tag}: missing {k}")
        ct = case.get("timeout_s", t)
        if not isinstance(ct, (int, float)) or ct <= 0:
            errs.append(f"{tag}: timeout_s must be a positive number")
        need = len(cdir) + 1 + deepest
        if need > max_path:
            errs.append(f"{tag}: path too long: case folder {len(cdir)} chars + deepest_subpath {deepest} = {need} "
                        f"> max_path {max_path} ({cdir})")
        env, provided = case_env(plan, case, cdir, rd, art)
        for k in provided:
            if k in RESERVED or k == "HANDSHAKE_ARTIFACT_ROOT":
                errs.append(f"{tag}: env {k} is reserved (set per case by the runner)")
            elif k == "HANDSHAKE_ARTIFACTS_ROOT" and norm(provided[k]) != norm(art):
                errs.append(f"{tag}: env HANDSHAKE_ARTIFACTS_ROOT={provided[k]} is not the sole root {art}")
        for k, v in env.items():  # plan-provided and inherited output-like paths (CX-984-008)
            if (k.endswith("_ROOT") or k.endswith("_DIR")) and k not in outside_ok and k not in RESERVED \
                    and k != "HANDSHAKE_ARTIFACTS_ROOT" and v:
                full = v if os.path.isabs(v) else os.path.join(cdir, v)  # relative values resolve against cwd
                if (k, full) in env_seen:
                    continue
                env_seen.add((k, full))
                if not (under(full, art) or norm(full) == norm(art)):
                    msg = (f"env {k}={v} resolves outside the sole artifact root to {full} (CX-984-008; "
                           f"list it in env_paths_outside_root_ok if it is not an output path)")
                    if k in provided:
                        errs.append(f"{tag}: plan {msg}")
                    else:  # inherited from the launching shell: surfaced, not fatal
                        info["warnings"].append(f"inherited {msg}")
        for k in required:
            if not env.get(k):
                errs.append(f"{tag}: required env {k} is missing or empty")
        if not case.get("binary") or not case.get("selector"):
            continue
        exe = binary_path(plan, case)
        if not os.path.isfile(exe):
            errs.append(f"{tag}: binary not found: {exe}")
            continue
        name = os.path.basename(exe)
        if exe not in listings:
            if name in info["binaries_sha256"] and info["binaries_sha256"].get("__path_" + name) != exe:
                errs.append(f"{tag}: two different binaries share the file name {name}")
            info["binaries_sha256"][name] = sha256_file(exe)
            info["binaries_sha256"]["__path_" + name] = exe
            if run_lists:
                try:
                    rc, names = list_tests(exe, list_env(plan, rd, art))
                    listings[exe] = names
                    if rc != 0:
                        errs.append(f"{tag}: `{name} --list` exited {rc}")
                except Exception as e:  # noqa: BLE001 - reported as a finding
                    listings[exe] = set()
                    errs.append(f"{tag}: `{name} --list` failed: {e}")
        if run_lists and case["selector"] not in listings.get(exe, set()):
            info["missing_selectors"].append({"id": cid, "binary": name, "selector": case["selector"]})
            errs.append(f"{tag}: selector not in `{name} --list`: {case['selector']}")
    info["binaries_sha256"] = {k: v for k, v in info["binaries_sha256"].items() if not k.startswith("__path_")}
    return errs, info


# ---------------------------------------------------------------- process tree control

class Tree:
    """Owns one child process tree: Windows job object (kill on close) with taskkill fallback, POSIX process group."""

    def __init__(self, proc):
        """On Windows proc was started with CREATE_SUSPENDED: it joins the job before any grandchild can exist."""
        self.proc, self.job, self.method = proc, None, "taskkill" if IS_WIN else "killpg"
        if IS_WIN:
            try:
                self.job = _win_job_for(proc)
                self.method = "job_object+taskkill"
            except Exception:  # noqa: BLE001 - fallback recorded in method
                self.job = None
            status = _NT.NtResumeProcess(int(proc._handle))
            if status != 0:
                self.kill()
                raise RuntimeError("NtResumeProcess failed 0x%08X" % (status & 0xFFFFFFFF))

    def active(self):
        return _win_job_active(self.job) if self.job else None

    def kill(self):
        if IS_WIN:
            if self.job:
                _K32.TerminateJobObject(self.job, 1)
            _taskkill_tree(self.proc.pid)
        else:
            try:
                os.killpg(self.proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass

    def close(self):
        """Ends anything the case left running (job close kills members); returns that count when known."""
        left = self.active()
        if self.job:
            if left:
                _K32.TerminateJobObject(self.job, 1)
            _K32.CloseHandle(self.job)
            self.job = None
        elif IS_WIN:
            _taskkill_tree(self.proc.pid)  # no job: best effort, children of an exited parent may survive
        else:
            try:
                os.killpg(self.proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
        return left


def _taskkill_tree(pid):
    exe = os.path.join(os.environ.get("SystemRoot", r"C:\Windows"), "System32", "taskkill.exe")
    try:
        subprocess.run([exe, "/T", "/F", "/PID", str(pid)], stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
    except Exception:  # noqa: BLE001 - the job object (when present) already terminated the tree
        pass


_K32 = _NT = None
if IS_WIN:
    import ctypes
    from ctypes import wintypes as _w

    _K32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _K32.CreateJobObjectW.restype = _w.HANDLE
    _K32.CreateJobObjectW.argtypes = [ctypes.c_void_p, _w.LPCWSTR]
    _K32.SetInformationJobObject.argtypes = [_w.HANDLE, ctypes.c_int, ctypes.c_void_p, _w.DWORD]
    _K32.QueryInformationJobObject.argtypes = [_w.HANDLE, ctypes.c_int, ctypes.c_void_p, _w.DWORD, ctypes.c_void_p]
    _K32.AssignProcessToJobObject.argtypes = [_w.HANDLE, _w.HANDLE]
    _K32.TerminateJobObject.argtypes = [_w.HANDLE, ctypes.c_uint]
    _K32.CloseHandle.argtypes = [_w.HANDLE]
    _K32.OpenProcess.restype = _w.HANDLE
    _K32.OpenProcess.argtypes = [_w.DWORD, _w.BOOL, _w.DWORD]
    _K32.GetExitCodeProcess.argtypes = [_w.HANDLE, ctypes.POINTER(_w.DWORD)]
    _NT = ctypes.WinDLL("ntdll")
    _NT.NtResumeProcess.argtypes = [_w.HANDLE]
    _NT.NtResumeProcess.restype = ctypes.c_long

    class _IOC(ctypes.Structure):
        _fields_ = [(n, ctypes.c_ulonglong) for n in ("r", "w", "o", "rt", "wt", "ot")]

    class _BASIC(ctypes.Structure):
        _fields_ = [("PerProcessUserTimeLimit", ctypes.c_longlong), ("PerJobUserTimeLimit", ctypes.c_longlong),
                    ("LimitFlags", _w.DWORD), ("MinimumWorkingSetSize", ctypes.c_size_t),
                    ("MaximumWorkingSetSize", ctypes.c_size_t), ("ActiveProcessLimit", _w.DWORD),
                    ("Affinity", ctypes.c_size_t), ("PriorityClass", _w.DWORD), ("SchedulingClass", _w.DWORD)]

    class _EXT(ctypes.Structure):
        _fields_ = [("Basic", _BASIC), ("Io", _IOC), ("ProcessMemoryLimit", ctypes.c_size_t),
                    ("JobMemoryLimit", ctypes.c_size_t), ("PeakProcessMemoryUsed", ctypes.c_size_t),
                    ("PeakJobMemoryUsed", ctypes.c_size_t)]

    class _ACCT(ctypes.Structure):
        _fields_ = [("TotalUserTime", ctypes.c_longlong), ("TotalKernelTime", ctypes.c_longlong),
                    ("ThisPeriodTotalUserTime", ctypes.c_longlong), ("ThisPeriodTotalKernelTime", ctypes.c_longlong),
                    ("TotalPageFaultCount", _w.DWORD), ("TotalProcesses", _w.DWORD),
                    ("ActiveProcesses", _w.DWORD), ("TotalTerminatedProcesses", _w.DWORD)]


def _win_job_for(proc):
    job = _K32.CreateJobObjectW(None, None)
    if not job:
        raise ctypes.WinError(ctypes.get_last_error())
    ext = _EXT()
    ext.Basic.LimitFlags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    if not _K32.SetInformationJobObject(job, 9, ctypes.byref(ext), ctypes.sizeof(ext)) or \
            not _K32.AssignProcessToJobObject(job, int(proc._handle)):
        err = ctypes.get_last_error()
        _K32.CloseHandle(job)
        raise ctypes.WinError(err)
    return job


def _win_job_active(job):
    a = _ACCT()
    if not _K32.QueryInformationJobObject(job, 1, ctypes.byref(a), ctypes.sizeof(a), None):
        return None
    return int(a.ActiveProcesses)


def pid_alive(pid):
    if IS_WIN:
        h = _K32.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
        if not h:
            return False
        code = _w.DWORD()
        ok = _K32.GetExitCodeProcess(h, ctypes.byref(code))
        _K32.CloseHandle(h)
        return bool(ok) and code.value == 259  # STILL_ACTIVE
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


# ---------------------------------------------------------------- one case

RESULT_RE = re.compile(r"^test result: .*$", re.M)
PANIC_NEW = re.compile(r"panicked at (?P<file>.+?):(?P<line>\d+):(?P<col>\d+):\s*$", re.M)
PANIC_OLD = re.compile(r"panicked at '(?P<msg>.*?)', (?P<file>.+?):(?P<line>\d+):(?P<col>\d+)", re.M)


def read_tail(path, limit=4 << 20):
    try:
        with open(path, "rb") as f:
            f.seek(0, 2)
            size = f.tell()
            f.seek(max(0, size - limit))
            return f.read().decode("utf-8", "replace")
    except OSError:
        return ""


def analyse(stdout, stderr, exit_code, timed_out):
    text = stdout + "\n" + stderr
    results = RESULT_RE.findall(stdout) or RESULT_RE.findall(text)
    result_line = results[-1].strip() if results else None
    panic = None
    m = PANIC_NEW.search(stderr) or PANIC_NEW.search(stdout)
    if m:
        src = stderr if m.string is stderr else stdout
        start = src.rfind("\n", 0, m.start()) + 1
        lines = src[start:].splitlines()
        excerpt = []
        for ln in lines[:8]:
            if excerpt and (not ln.strip() or ln.startswith("note:")):
                break
            excerpt.append(ln)
        panic = {"file": m.group("file"), "line": int(m.group("line")), "excerpt": "\n".join(excerpt)[:1500]}
    else:
        m = PANIC_OLD.search(text)
        if m:
            panic = {"file": m.group("file"), "line": int(m.group("line")), "excerpt": m.group(0)[:1500]}
    u32 = exit_code & 0xFFFFFFFF if isinstance(exit_code, int) else None
    overflow = "has overflowed its stack" in text or u32 == STACK_OVERFLOW_CODE
    if timed_out:
        outcome = "timeout"
    elif exit_code == 0:
        ran = re.search(r"test result: ok\. (\d+) passed", result_line or "")
        outcome = "pass" if ran and int(ran.group(1)) >= 1 else "not_run"
    elif exit_code == 101:
        outcome = "fail"
    else:
        outcome = "crash"
    return outcome, result_line, panic, overflow


def run_case(plan, case, n, cdir, rd, art, expected_sha=None):
    rec = {"id": case["id"], "n": n, "group": case["group"], "item": case["item"], "origin": case.get("origin"),
           "binary": os.path.basename(binary_path(plan, case)), "selector": case["selector"],
           "outcome": None, "exit": None, "exit_hex": None, "duration_s": None, "started_at": now(),
           "timeout_s": case.get("timeout_s", plan.get("timeout_s", 900)), "result_line": None, "panic": None,
           "stack_overflow": False, "leftover_processes": None, "kill_method": None, "hang_cmd": None,
           "classification": None, "evidence": None, "artifact_path": cdir}
    for sub in ("tmp", "data", "store"):
        os.makedirs(os.path.join(cdir, sub), exist_ok=True)
    env, _ = case_env(plan, case, cdir, rd, art)
    exe = binary_path(plan, case)
    rec["binary_sha256"] = sha256_file(exe)
    want = (expected_sha or {}).get(os.path.basename(exe))
    if expected_sha is not None and rec["binary_sha256"] != want:
        raise RuntimeError(f"binary changed since round start: {exe} sha256 {rec['binary_sha256']} != {want}")
    cmd = [exe, case["selector"], "--exact", "--nocapture", "--test-threads=1"]
    out_p, err_p = os.path.join(cdir, "stdout.log"), os.path.join(cdir, "stderr.log")
    t0 = time.monotonic()
    timed_out = False
    with open(out_p, "wb") as out, open(err_p, "wb") as err:
        kw = {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP | 0x4} if IS_WIN else {"start_new_session": True}
        proc = LAUNCH(cmd, stdin=subprocess.DEVNULL, stdout=out, stderr=err, env=env, cwd=cdir, **kw)
        tree = Tree(proc)
        rec["kill_method"] = tree.method
        try:
            try:
                proc.wait(timeout=rec["timeout_s"])
            except subprocess.TimeoutExpired:
                timed_out = True
                rec["hang_cmd"] = run_hang_cmd(plan, proc.pid, cdir)
                tree.kill()
                try:
                    proc.wait(timeout=30)
                except subprocess.TimeoutExpired:
                    rec["kill_method"] += "+unreaped"
        finally:
            rec["leftover_processes"] = tree.close()
    rec["duration_s"] = round(time.monotonic() - t0, 2)
    rec["exit"] = proc.returncode
    if isinstance(proc.returncode, int):
        rec["exit_hex"] = "0x%08X" % (proc.returncode & 0xFFFFFFFF)
    outcome, line, panic, overflow = analyse(read_tail(out_p), read_tail(err_p), proc.returncode, timed_out)
    rec.update(outcome=outcome, result_line=line, panic=panic, stack_overflow=overflow)
    rec["evidence"] = line if outcome == "pass" else (
        (f"panicked at {panic['file']}:{panic['line']}: " + panic["excerpt"].splitlines()[-1]) if panic else
        line or f"exit {rec['exit_hex']}" + (" stack overflow" if overflow else ""))
    return rec


def run_hang_cmd(plan, pid, cdir):
    hc = plan.get("hang_cmd")
    if not hc:
        return "not_declared"
    argv = [str(a).replace("{pid}", str(pid)).replace("{case}", cdir) for a in hc]
    try:
        with open(os.path.join(cdir, "hang.log"), "wb") as log:
            r = subprocess.run(argv, stdin=subprocess.DEVNULL, stdout=log, stderr=log, timeout=HANG_CMD_TIMEOUT_S)
        return f"exit {r.returncode}"
    except Exception as e:  # noqa: BLE001 - recorded, the kill still happens
        return f"error: {e}"


LAUNCH = subprocess.Popen  # replaced only by --self-test to inject a runner exception


# ---------------------------------------------------------------- round

def read_progress(rd):
    p = os.path.join(rd, "progress.jsonl")
    out = []
    if os.path.isfile(p):
        with open(p, encoding="utf-8") as f:
            for line in f:
                line = line.strip()
                if line:
                    try:
                        rec = json.loads(line)
                        out.append(rec if isinstance(rec, dict) else {"corrupt_line": line[:200]})
                    except ValueError:
                        out.append({"corrupt_line": line[:200]})
    return out


def effective(records):
    """Valid records minus runner_error records superseded by a later record of the same id (--resume retries)."""
    recs = [r for r in records if "corrupt_line" not in r]
    last = {r.get("id"): i for i, r in enumerate(recs)}
    return [r for i, r in enumerate(recs) if r.get("outcome") != "runner_error" or last[r.get("id")] == i]


def completeness(planned_ids, records):
    counts = {}
    for r in effective(records):
        counts[r.get("id")] = counts.get(r.get("id"), 0) + 1
    missing = [i for i in planned_ids if counts.get(i, 0) == 0]
    dup = [i for i in planned_ids if counts.get(i, 0) > 1]
    extra = [i for i in counts if i not in set(planned_ids)]
    return missing, dup, extra


def round_exit(records, missing, dup, extra):
    if missing or dup or extra:
        return 3
    return 4 if any(r.get("outcome") in ("runner_error", "not_run") for r in effective(records)) else 0


def repair_progress_tail(rd):
    """A kill mid-append leaves a line without newline; move that fragment to a quarantine file in the round."""
    p = os.path.join(rd, "progress.jsonl")
    if not os.path.isfile(p) or os.path.getsize(p) == 0:
        return
    with open(p, "rb+") as f:
        data = f.read()
        if data.endswith(b"\n"):
            return
        cut = data.rfind(b"\n") + 1
        with open(os.path.join(rd, "progress.fragment-%d.txt" % int(time.time())), "wb") as q:
            q.write(data[cut:])
        f.seek(cut)
        f.truncate()


def retry_io(fn, *a, tries=5):
    for k in range(tries):
        try:
            return fn(*a)
        except PermissionError:  # viewer/antivirus holding the file on Windows
            if k == tries - 1:
                raise
            time.sleep(0.5 * (k + 1))


def summary(records):
    by = {}
    for r in records:
        by.setdefault(r.get("item"), {}).setdefault(r.get("outcome"), 0)
        by[r.get("item")][r.get("outcome")] += 1
    tot = {}
    for r in records:
        tot[r.get("outcome")] = tot.get(r.get("outcome"), 0) + 1
    return by, tot


def print_summary(records, missing, dup, extra):
    corrupt = sum(1 for r in records if "corrupt_line" in r)
    records = effective(records)
    by, tot = summary(records)
    print("summary by item:")
    for item in sorted(by, key=str):
        print(f"  {item}: " + ", ".join(f"{k}={v}" for k, v in sorted(by[item].items(), key=str)))
    print("totals: " + ", ".join(f"{k}={v}" for k, v in sorted(tot.items(), key=str)))
    if missing or dup or extra:
        print(f"INCOMPLETE: missing={missing} duplicate={dup} unplanned={extra}")
    else:
        print(f"COMPLETE: {len(records)} results for {len(records)} planned cases")
    if corrupt:
        print(f"note: {corrupt} corrupt progress line(s) ignored")
    bad = sorted(r.get("id") for r in records if r.get("outcome") in ("runner_error", "not_run"))
    if bad:
        print(f"ATTENTION: runner_error/not_run cases {bad} (exit 4; --resume retries runner_error)")


class LockHeld(Exception):
    pass


def take_lock(rd, resume):
    lock = os.path.join(rd, "round.lock")
    try:
        fd = os.open(lock, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
    except FileExistsError:
        try:
            pid = int(open(lock, encoding="utf-8").read().split()[0])
        except (OSError, ValueError, IndexError):
            pid = None  # unreadable or still being written: treat as held
        if not resume or pid is None or pid_alive(pid):
            raise LockHeld(f"round.lock held (pid {pid}); another runner may be active: {lock}")
        try:  # atomic takeover: only one contender wins the rename, then re-create exclusively
            os.rename(lock, f"{lock}.stale-{pid}-{int(time.time())}")
            fd = os.open(lock, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
        except OSError as e:
            raise LockHeld(f"round.lock takeover lost: {e}")
    os.write(fd, f"{os.getpid()} {now()}\n".encode())
    os.close(fd)
    return lock


def run_round(plan, plan_sha, art, art_how, resume=False):
    errs, info = preflight(plan, art, resume=resume)
    report_preflight(errs, info, art, art_how)
    if errs:
        return 2
    rd = info["round_dir"]
    try:
        os.makedirs(rd, exist_ok=True)
        lock = take_lock(rd, resume)
    except (OSError, LockHeld) as e:
        print(f"FATAL: {e}")
        return 2
    try:
        return _run_locked(plan, plan_sha, art, rd, info, resume)
    except KeyboardInterrupt:
        print("INTERRUPTED: rerun with --resume")
        return 130
    finally:
        try:
            os.remove(lock)  # own lock file inside own round folder
        except OSError:
            pass


def _run_locked(plan, plan_sha, art, rd, info, resume):
    running_p = os.path.join(rd, "running.json")
    layout = case_layout(plan, rd)
    planned = [c["id"] for c, _, _ in layout]
    if resume and os.path.isfile(running_p):
        running = json.load(open(running_p, encoding="utf-8"))
        if running.get("plan_sha256") != plan_sha:
            print("FATAL: --resume with a different plan than running.json records")
            return 2
        if running.get("binaries_sha256") != info["binaries_sha256"]:
            print(f"FATAL: --resume refused: binaries changed since round start "
                  f"(was {running.get('binaries_sha256')}, now {info['binaries_sha256']}); start a new round")
            return 2
        running.pop("completed_at", None)
        running.setdefault("resumes", []).append(now())
    else:
        meta = {k: plan[k] for k in ("round", "role", "candidate_commit", "worktree", "build_log") if k in plan}
        running = {"kind": plan.get("kind", "test_round"), **meta, "started_at": now(), "round_dir": rd,
                   "deps_dir": plan.get("deps_dir"), "case_count": len(layout),
                   "command": "<exe> <selector> --exact --nocapture --test-threads=1, stdin closed, sequential, "
                              "per-case timeout with process-tree kill, no fail-fast",
                   "env_profile": {**(plan.get("env") or {}), "HANDSHAKE_ARTIFACTS_ROOT": art,
                                   "HANDSHAKE_SURREAL_TEST_STORE_ROOT": "<case>/store",
                                   "HANDSHAKE_DATA_DIR": "<case>/data", "TMP/TEMP/TMPDIR": "<case>/tmp"},
                   "timeout_s": plan.get("timeout_s", 900), "binaries_sha256": info["binaries_sha256"],
                   "missing_selectors": info["missing_selectors"], "plan_sha256": plan_sha,
                   "tool": {"path": os.path.realpath(__file__), "sha256": sha256_file(os.path.realpath(__file__))}}
        write_json(os.path.join(rd, "cases.json"),
                   {"round": plan.get("round"), "deps": plan.get("deps_dir"),
                    "cases": [{**{k: c.get(k) for k in ("id", "group", "item", "binary", "selector", "origin")},
                               "n": n, "listed": True, "case_dir": d} for c, n, d in layout]})
    retry_io(write_json, running_p, running)
    repair_progress_tail(rd)
    done = {r.get("id") for r in effective(read_progress(rd)) if r.get("outcome") != "runner_error"}
    prog_p = os.path.join(rd, "progress.jsonl")
    expected_sha = running["binaries_sha256"]
    interrupted = False
    for case, n, cdir in layout:
        if case["id"] in done:
            continue
        print(f"[{case['id']}] {case['group']}/{n} {case['selector']}", flush=True)
        try:
            if os.path.exists(cdir):  # earlier attempt (interrupted or runner_error): keep it, move aside in own round
                k = 1
                while os.path.exists(f"{cdir}.interrupted-{k}"):
                    k += 1
                retry_io(os.rename, cdir, f"{cdir}.interrupted-{k}")
            rec = run_case(plan, case, n, cdir, rd, art, expected_sha)
        except KeyboardInterrupt:
            interrupted = True
            break
        except Exception:  # noqa: BLE001 - one case never aborts the round
            rec = {"id": case["id"], "n": n, "group": case["group"], "item": case["item"],
                   "origin": case.get("origin"), "binary": os.path.basename(binary_path(plan, case)),
                   "selector": case["selector"], "outcome": "runner_error", "exit": None, "duration_s": None,
                   "started_at": now(), "error": traceback.format_exc(), "panic": None, "stack_overflow": False,
                   "classification": None, "evidence": "runner_error (see error)", "artifact_path": cdir}
        try:
            os.makedirs(cdir, exist_ok=True)
            retry_io(write_json, os.path.join(cdir, "meta.json"), rec)
        except OSError as e:
            rec["meta_write_error"] = str(e)
        try:  # the progress line is the canonical result; a failure here is loud but does not stop the round
            retry_io(append_line, prog_p, json.dumps(rec) + "\n")
        except OSError as e:
            print(f"[{case['id']}] ERROR: progress.jsonl append failed ({e}); case will show as missing", flush=True)
        print(f"[{case['id']}] {rec['outcome']} exit={rec.get('exit')} {rec.get('duration_s')}s "
              f"{rec.get('evidence') or ''}"[:300], flush=True)
        try:
            write_results(rd, running, plan, planned, final=False)
        except OSError as e:
            print(f"warning: results.json refresh failed ({e}); rebuilt at the end", flush=True)
    return finish(rd, running, plan, planned, interrupted)


def append_line(path, text):
    with open(path, "a", encoding="utf-8") as f:
        f.write(text)
        f.flush()
        os.fsync(f.fileno())


def write_results(rd, running, plan, planned, final):
    raw = read_progress(rd)
    recs = effective(raw)
    order = {i: k for k, i in enumerate(planned)}
    recs.sort(key=lambda r: order.get(r.get("id"), len(order)))
    missing, dup, extra = completeness(planned, recs)
    by, tot = summary(recs)
    out = {k: v for k, v in running.items() if k not in ("kind",)}
    out.update({"completed_at": now() if final else None, "counts": tot, "counts_by_item": by,
                "complete": not (missing or dup or extra), "missing_case_ids": missing,
                "duplicate_case_ids": dup, "unplanned_case_ids": extra,
                "corrupt_progress_lines": sum(1 for r in raw if "corrupt_line" in r), "cases": recs})
    retry_io(write_json, os.path.join(rd, "results.json"), out)
    return raw, missing, dup, extra


def finish(rd, running, plan, planned, interrupted):
    recs, missing, dup, extra = write_results(rd, running, plan, planned, final=not interrupted)
    if not interrupted:
        running["completed_at"] = now()
        retry_io(write_json, os.path.join(rd, "running.json"), running)
    print_summary(recs, missing, dup, extra)
    if interrupted:
        print("INTERRUPTED: rerun with --resume")
        return 130
    return round_exit(recs, missing, dup, extra)


def verify_round(rd):
    cases = json.load(open(os.path.join(rd, "cases.json"), encoding="utf-8"))["cases"]
    planned = [c["id"] for c in cases]
    recs = read_progress(rd)
    missing, dup, extra = completeness(planned, recs)
    print_summary(recs, missing, dup, extra)
    return round_exit(recs, missing, dup, extra)


def report_preflight(errs, info, art, how):
    print(f"artifact root: {art} ({how})")
    print(f"round dir: {info.get('round_dir')}")
    for name, digest in sorted(info.get("binaries_sha256", {}).items()):
        print(f"binary {name} sha256={digest}")
    for w in info.get("warnings", []):
        print("WARNING: " + w)
    if errs:
        print(f"PREFLIGHT FAILED ({len(errs)} findings):")
        for e in errs:
            print("  - " + e)
    else:
        print("PREFLIGHT OK")


# ---------------------------------------------------------------- plan builder

def plan_from_list(a):
    exe = os.path.abspath(a.binary if os.path.isabs(a.binary) or not a.deps_dir else os.path.join(a.deps_dir, a.binary))
    rc, names = list_tests(exe, dict(os.environ))
    if rc != 0:
        raise SystemExit(f"`{exe} --list` exited {rc}")
    if a.select:
        unknown = [s for s in a.select if s not in names]
        if unknown:
            raise SystemExit("not in --list: " + ", ".join(unknown))
        picked = list(a.select)
    elif a.filter:
        picked = sorted(n for n in names if re.search(a.filter, n))
    else:
        raise SystemExit("give --select NAME ... or --filter REGEX")
    if not picked:
        raise SystemExit("no test matched")
    plan = load_plan(a.append)[0] if a.append else {"round_dir": a.round_dir, "timeout_s": 900, "env": {},
                                                    "required_env": [], "cases": []}
    if a.deps_dir and not plan.get("deps_dir"):
        plan["deps_dir"] = a.deps_dir
    used = {c["id"] for c in plan["cases"]}
    k = 1
    same_deps = plan.get("deps_dir") and a.deps_dir and norm(plan["deps_dir"]) == norm(a.deps_dir)
    binary = a.binary if same_deps and not os.path.isabs(a.binary) else exe  # resolves to the listed file
    for sel in picked:
        while f"c{k}" in used:
            k += 1
        used.add(f"c{k}")
        plan["cases"].append({"id": f"c{k}", "group": a.group, "item": a.item, "binary": binary, "selector": sel})
    write_json(a.out, plan)
    print(f"wrote {a.out}: {len(picked)} cases added, {len(plan['cases'])} total")
    return 0


# ---------------------------------------------------------------- self-test

STUB = r'''
import os, subprocess, sys, time
TESTS = ["t_pass", "t_fail", "t_hang", "t_overflow", "t_none", "t_err", "mod::t_pass2"]
a = sys.argv[1:]
if a == ["--list"]:
    for t in TESTS: print(t + ": test")
    print(f"{len(TESTS)} tests, 0 benchmarks"); sys.exit(0)
sel = a[0]
assert a[1:] == ["--exact", "--nocapture", "--test-threads=1"], a
assert sys.stdin.read() == "", "stdin not closed"
for k in ("TMP", "HANDSHAKE_DATA_DIR", "HANDSHAKE_SURREAL_TEST_STORE_ROOT"):
    assert os.path.isdir(os.environ[k]) and os.environ[k].startswith(os.getcwd()), k
print("\nrunning 1 test")
if sel in ("t_pass", "mod::t_pass2", "t_err"):
    print(f"test {sel} ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 0.01s")
elif sel == "t_fail":
    sys.stderr.write("\nthread 't_fail' (123) panicked at src\\stub.rs:42:7:\nboom: expected 1 got 2\nnote: run with `RUST_BACKTRACE=1`\n")
    print("test t_fail ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 6 filtered out; finished in 0.01s")
    sys.exit(101)
elif sel == "t_hang":
    child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(600)"])
    open(os.path.join(os.getcwd(), "child.pid"), "w").write(str(child.pid))
    time.sleep(600)
elif sel == "t_overflow":
    sys.stderr.write("\nthread 'main' has overflowed its stack\nfatal runtime error: stack overflow\n")
    sys.stderr.flush(); os._exit(-1073741571 if os.name == "nt" else 134)
elif sel == "t_none":
    print("\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 0.00s")
'''


def self_test():
    global LAUNCH, MIN_DEEPEST
    art_real, _, err = resolve_artifact_root()
    if err:
        print("self-test needs the sole artifact root: " + err)
        return 2
    base = os.path.join(art_real, "handshake-tool", "test_round-selftest")
    os.makedirs(base, exist_ok=True)
    work = tempfile.mkdtemp(prefix="st", dir=base)
    fails = []

    def check(cond, label):
        print(("ok   " if cond else "FAIL ") + label)
        if not cond:
            fails.append(label)

    try:
        art = os.path.join(work, "root")  # fake sole root; deliberately not named Handshake_Artifacts (HSK-ART-004)
        bindir = os.path.join(work, "bin")
        os.makedirs(os.path.join(art, "WP-T"))
        os.makedirs(bindir)
        open(os.path.join(bindir, "stub.py"), "w", encoding="utf-8").write(STUB)
        if IS_WIN:
            exe = os.path.join(bindir, "stub.cmd")
            open(exe, "w").write(f'@"{sys.executable}" "%~dp0stub.py" %*\r\n')
        else:
            exe = os.path.join(bindir, "stub")
            open(exe, "w").write(f'#!/bin/sh\nexec "{sys.executable}" "$(dirname "$0")/stub.py" "$@"\n')
            os.chmod(exe, 0o755)
        MIN_DEEPEST = 0  # the stub writes nothing deep; restored in finally
        budget = {"max_path": 260, "deepest_subpath": 20}

        def plan(rd, cases, **kw):
            return {"round_dir": rd, "deps_dir": bindir, "timeout_s": 60, "env": {"HSK_ST": "1"},
                    "required_env": ["HSK_ST"], "path_budget": budget, "cases": cases, **kw}

        def case(cid, sel, **kw):
            return {"id": cid, "group": "g", "item": "it", "binary": os.path.basename(exe), "selector": sel, **kw}

        # preflight failures
        e, _ = preflight(plan("WP-T/r1", [case("c1", "t_missing")]), art)
        check(any("selector not in" in x for x in e), "preflight: missing selector reported")
        e, _ = preflight(plan("WP-T/" + "x" * 230, [case("c1", "t_pass")]), art)
        check(any("path too long" in x for x in e), "preflight: long path reported")
        e, _ = preflight(plan(os.path.join(work, "outside"), [case("c1", "t_pass")]), art)
        check(any("not below the sole artifact root" in x for x in e), "preflight: round_dir outside root reported")
        e, _ = preflight(plan("WP-T/Handshake_Artifacts/r1", [case("c1", "t_pass")]), art)
        check(any("Handshake_Artifacts" in x for x in e), "preflight: nested Handshake_Artifacts reported")
        e, _ = preflight(plan("WP-T/r1", [case("c1", "t_pass"), case("c1", "t_fail")]), art)
        check(any("duplicate id" in x for x in e), "preflight: duplicate id reported")
        p = plan("WP-T/r1", [case("c1", "t_pass")])
        p["required_env"] = ["HSK_ST_NOT_SET_ANYWHERE"]
        e, _ = preflight(p, art)
        check(any("required env" in x for x in e), "preflight: missing required env reported")
        e, _ = preflight(plan("WP-T/r1", [case("c1", "t_pass", binary="nope.exe")]), art)
        check(any("binary not found" in x for x in e), "preflight: missing binary reported")
        e, _ = preflight(plan("WP-T/r1", [case("c1", "t_pass", env={"TMP": "x"})]), art)
        check(any("reserved" in x for x in e), "preflight: reserved env reported")
        e, _ = preflight(plan("WP-T/Handshake_Artifacts /r1", [case("c1", "t_pass")]), art)
        check(any("Handshake_Artifacts" in x for x in e), "preflight: trailing-space Handshake_Artifacts reported")
        e, _ = preflight(plan("WP-T/r1", [{**case("c1", "t_pass"), "group": "nul"}]), art)
        check(any("device name" in x for x in e), "preflight: Windows device group name reported")
        e, _ = preflight(plan("WP-T/r1", [case("c1", "t_pass", env={"CARGO_TARGET_DIR": "../../../../../../escape"})]), art)
        check(any("outside the sole artifact root" in x for x in e), "preflight: relative env path escape reported")
        e, _ = preflight({**plan("WP-T/r1", [case("c1", "t_pass")]), "path_budget": {"max_path": 10000}}, art)
        check(any("max_path" in x for x in e), "preflight: max_path above 260 reported")
        e, info = preflight(plan("WP-T/r1", [case("c1", "t_pass")]), art)
        check(not e and len(info["binaries_sha256"]) == 1, f"preflight: clean plan passes with sha256 ({e})")

        # run: every outcome, one injected runner exception, round continues
        cases = [case("c1", "t_pass"), case("c2", "t_fail"), case("c3", "t_hang", timeout_s=3),
                 case("c4", "t_overflow"), case("c5", "t_none"), case("c6", "t_err"),
                 {**case("c7", "mod::t_pass2"), "group": "h"}]
        rp = plan("WP-T/r2", cases)
        real = subprocess.Popen

        def launch(cmd, **kw):
            if cmd[1] == "t_err":
                raise RuntimeError("injected runner failure")
            return real(cmd, **kw)

        LAUNCH = launch
        try:
            rc = run_round(rp, "sha-test", art, "self-test fake root")
        finally:
            LAUNCH = real
        rd = round_dir_of(rp, art)
        res = {r["id"]: r for r in json.load(open(os.path.join(rd, "results.json"), encoding="utf-8"))["cases"]}
        want = {"c1": "pass", "c2": "fail", "c3": "timeout", "c4": "crash",
                "c5": "not_run", "c6": "runner_error", "c7": "pass"}
        check(rc == 4, f"run: exit 4 when complete but runner_error/not_run present (got {rc})")
        for cid, out in want.items():
            check(res.get(cid, {}).get("outcome") == out, f"run: {cid} outcome {out} (got {res.get(cid, {}).get('outcome')})")
        check((res["c2"].get("panic") or {}).get("file") == "src\\stub.rs" and res["c2"]["panic"]["line"] == 42,
              "run: panic file:line parsed")
        check(res["c4"].get("stack_overflow") is True, "run: stack overflow flagged")
        check("injected runner failure" in (res["c6"].get("error") or ""), "run: runner_error keeps traceback")
        pidf = os.path.join(rd, "g", "3", "child.pid")
        child = int(open(pidf).read()) if os.path.isfile(pidf) else None
        time.sleep(0.5)
        check(child is not None and not pid_alive(child), "run: timeout killed the grandchild process (tree kill)")
        check(os.path.isfile(os.path.join(rd, "h", "1", "meta.json")), "run: <group>/<n>/meta.json layout")
        for f in ("cases.json", "running.json", "progress.jsonl", "results.json"):
            check(os.path.isfile(os.path.join(rd, f)), f"run: {f} written")
        check(json.load(open(os.path.join(rd, "running.json"), encoding="utf-8")).get("completed_at") is not None,
              "run: running.json completed_at set")

        # completeness: drop one progress line -> verify exits 3 and names it; duplicate line -> 3
        prog = os.path.join(rd, "progress.jsonl")
        lines = open(prog, encoding="utf-8").read().splitlines()
        open(prog, "w", encoding="utf-8").write("\n".join(lines[:-1]) + "\n")
        check(verify_round(rd) == 3, "verify: missing case -> exit 3")
        open(prog, "w", encoding="utf-8").write("\n".join(lines + lines[:1]) + "\n")
        check(verify_round(rd) == 3, "verify: duplicate result -> exit 3")
        open(prog, "w", encoding="utf-8").write("\n".join(lines) + "\n")
        check(verify_round(rd) == 4, "verify: complete with runner_error/not_run -> exit 4")

        # resume: last result lost plus a half-written line -> fragment quarantined, c7 rerun, runner_error c6 retried
        open(prog, "w", encoding="utf-8").write("\n".join(lines[:-1]) + "\n" + '{"id": "c7", "outc')
        rc = run_round(rp, "sha-test", art, "self-test fake root", resume=True)
        res = {r["id"]: r for r in json.load(open(os.path.join(rd, "results.json"), encoding="utf-8"))["cases"]}
        check(rc == 4 and verify_round(rd) == 4 and len(res) == 7, f"resume: completes all 7 ids (rc {rc})")
        check(res["c6"]["outcome"] == "pass" and res["c7"]["outcome"] == "pass", "resume: runner_error c6 retried, c7 rerun")
        check(any(f.startswith("progress.fragment-") for f in os.listdir(rd)), "resume: partial progress line quarantined")
        check(os.path.isdir(os.path.join(rd, "h", "1.interrupted-1")), "resume: interrupted case folder kept aside")
        open(exe, "a").write("\nrem changed\n")
        check(run_round(rp, "sha-test", art, "self-test fake root", resume=True) == 2,
              "resume: refused after the binary changed")
        check(preflight(rp, art)[0] and any("already exists" in x for x in preflight(rp, art)[0]),
              "preflight: reused round_dir refused without --resume")
    finally:
        LAUNCH, MIN_DEEPEST = subprocess.Popen, 100
        shutil.rmtree(work, ignore_errors=True)  # only the temp folder this self-test created
        try:
            os.rmdir(base)
        except OSError:
            pass
    print(f"SELF-TEST {'FAILED: ' + ', '.join(fails) if fails else 'PASSED'}")
    return 1 if fails else 0


# ---------------------------------------------------------------- CLI

def main(argv):
    if argv[:1] == ["--self-test"]:
        return self_test()
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("preflight")
    p.add_argument("plan")
    p = sub.add_parser("run")
    p.add_argument("plan")
    p.add_argument("--dry-run", action="store_true")
    p.add_argument("--resume", action="store_true")
    p = sub.add_parser("verify")
    p.add_argument("round_dir")
    p = sub.add_parser("plan-from-list")
    p.add_argument("--binary", required=True)
    p.add_argument("--group", required=True)
    p.add_argument("--item", required=True)
    p.add_argument("--round-dir")
    p.add_argument("--deps-dir")
    p.add_argument("--select", nargs="+")
    p.add_argument("--filter")
    p.add_argument("--append")
    p.add_argument("--out", required=True)
    a = ap.parse_args(argv)
    if a.cmd == "verify":
        return verify_round(os.path.abspath(a.round_dir))
    if a.cmd == "plan-from-list":
        if not a.append and not a.round_dir:
            ap.error("--round-dir is required unless --append")
        return plan_from_list(a)
    art, how, err = resolve_artifact_root()
    if err:
        print("FATAL: " + err)
        return 2
    try:
        plan, plan_sha = load_plan(a.plan)
        if not isinstance(plan, dict):
            raise ValueError("top level must be a JSON object")
    except (OSError, ValueError) as e:
        print(f"FATAL: cannot load plan {a.plan}: {e}")
        return 2
    if a.cmd == "preflight" or a.dry_run:
        errs, info = preflight(plan, art, resume=getattr(a, "resume", False))
        report_preflight(errs, info, art, how)
        return 2 if errs else 0
    return run_round(plan, plan_sha, art, how, resume=a.resume)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
