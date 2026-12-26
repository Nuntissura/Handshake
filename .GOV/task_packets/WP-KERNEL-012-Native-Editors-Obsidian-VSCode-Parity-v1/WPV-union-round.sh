#!/bin/bash
# WP-KERNEL-012 MT-109 wpv-c3x lane round runner.
# Usage: run-round.sh <SHA>
# Builds core+native+backend-bin at <SHA>, runs core nextest and native nextest
# (two invocations - core and native are separate Cargo manifests, not one
# workspace, so a single unified nextest run across both is not possible
# without merging the manifests; this is documented, not silently assumed),
# writes junit-<SHA>-core.xml and junit-<SHA>-native.xml into the lane root.
# No `timeout` wrapper anywhere: nextest's own slow-timeout/terminate-after
# (see nextest.toml) is the hang guard; an outer timeout truncates mid-suite
# with no junit (see run44, 2026-09-24).
set -euo pipefail
export GIT_TERMINAL_PROMPT=0 GCM_INTERACTIVE=never

SHA="${1:?usage: run-round.sh <SHA> [core-only]}"
[[ "$SHA" =~ ^[0-9a-f]{40}$ ]] || { echo "[run-round] FATAL: full lowercase 40-character SHA required"; exit 2; }
# MODE core-only: core + extracted crates only; skips native build, backend binary,
# native preflight and native run (dispatch-scoped rounds whose READY MTs need no native proof).
MODE="${2:-}"
# MODE mt164-capture: Operator-authorized single capture run (packet.json operator_decisions_20260929
# mt164_close) of the MT-164 timing test on an already-built export; lib only, no extracted crates,
# JUnit written to junit-<SHA>-core-mt164-capture.xml, one-shot marker per SHA.
# MODE backend-opt-diag: Operator decision WP012-OPERATOR-DEBUG-BACKEND-DEP-OPT-APPROVED-20261001 condition C1
# (one diagnostic run; CX-EXEC-014 remediation MT-153.json#remediation_20261001_backend_opt_diag). Candidate may be
# an ancestor of the pushed tip; requires the completed union round for <SHA> (the dev-profile reference); no core
# build/run, no extracted crates, no native preflight; builds the backend with WPV-backend-profile.toml and runs
# exactly the two edge-create tests; JUnit junit-<SHA>-native-backend-opt-diag.xml; one-shot marker per SHA.
# MODE targeted: Operator targeted-first cadence (packet.json WP012 targeted-first decision; CX-EXEC-014 remediation
# names the run): same build/run path as full, but reads WPV-round-selection-targeted.sh (ROUND_SELECTION_MODE=targeted)
# and writes every JUnit/build log with a -targeted suffix so the following union round on the same SHA keeps its own
# files. Evidence only; verdicts come from the union round.
# binding-external is supplemental MT-215 evidence only, unarmed by default.
# candle-external-check reads only the pinned test sources. candle-external
# uses the normal verified export and a separate, owner-admitted Cargo root.
[[ -z "$MODE" || "$MODE" = core-only || "$MODE" = mt164-capture || "$MODE" = backend-opt-diag || "$MODE" = targeted || "$MODE" = candle-external || "$MODE" = candle-external-check || "$MODE" = binding-external || "$MODE" = swarm-event-ids ]] || { echo "[run-round] FATAL: unknown mode $MODE"; exit 2; }
OUT_SUFFIX=""; [[ "$MODE" = targeted ]] && OUT_SUFFIX="-targeted"
NATIVE_SKIP=0; [[ "$MODE" = core-only || "$MODE" = mt164-capture ]] && NATIVE_SKIP=1
echo "[run-round] mode=${MODE:-full}"
SCRIPT_DIR="$(dirname "$(readlink -f "$0")")"
GOV_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd -P)"
PROJECT_ROOT="$(dirname "$GOV_ROOT")"

candle_config() {
  python -B - "$SCRIPT_DIR" "$SHA" "$MODE" "$@" <<'PY_CANDLE'
import collections, hashlib, json, os, re, shlex, shutil, subprocess, sys, tomllib
import xml.etree.ElementTree as ET
from pathlib import Path

packet, sha, mode, action, *args = sys.argv[1:]
binding = mode == "binding-external"
leaf = mode == "swarm-event-ids"
isolated = binding or leaf
packet = Path(packet).resolve()
gov = packet.parents[2]
wp = json.loads((packet / 'packet.json').read_text(encoding='utf-8-sig'))
repo = (gov / wp['source_control']['worktree_dir']).resolve(strict=True)
art = Path(os.environ.get('HANDSHAKE_ARTIFACTS_ROOT', gov.parent / 'Handshake_Artifacts')).resolve(strict=True)
root = art / 'WP-KERNEL-012'
cut = root / ('MT-172' if leaf else 'MT-215' if binding else 'test-cut')
lane = cut / ('pt041' if leaf else 'binding' if binding else 'candle')
pilot = lane / ('harness-2' if binding else 'harness')
core = lane / 'export-current/src/backend/handshake_core'
profile = root / 'teams/.local/host-profile.yaml'
config = packet / ('WPV-swarm-event-ids.toml' if leaf else
                   'WPV-binding-external.toml' if binding else 'WPV-candle-external.toml')
cfg = tomllib.loads(config.read_text(encoding='utf-8'))
if not isolated:
    targets = cfg['targets']
    tests = cut / cfg['source'][:9] / 'src/backend/handshake_core/tests'

def require(ok, message):
    if not ok:
        sys.exit(('[' + mode + '] ' if isolated else '[candle] ') + message)

def digest(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()

def emit(**values):
    for name, value in values.items():
        print(name + '=' + shlex.quote(str(value)))

def git(*cmd):
    return subprocess.check_output(['git', '-C', repo, *cmd])

def selection():
    cases, bad = {}, []
    for name, pin in targets.items():
        path = tests / (name + '.rs')
        if not path.is_file() or digest(path) != pin or path.read_bytes() != git(
                'show', cfg['source'] + ':src/backend/handshake_core/tests/' + path.name):
            bad.append(name)
            continue
        for case in re.findall(r'^#\[(?:tokio::)?test[^\]]*\]\s*(?:async )?fn (\w+)\(', path.read_text(encoding='utf-8'), re.M):
            require(case not in cases, 'duplicate selector ' + case)
            cases[case] = name
    require(not bad, 'missing or changed test sources ' + str(bad))
    require(len(cases) == 33 and set(cases.values()) == set(targets) and len(targets) == 5, 'selector drift')
    require(len(cfg['optional']) == 6 and cfg['optional'].keys() <= cases.keys(), 'model gate drift')
    return cases

def binding_slots():
    leases = {}
    for disk in ('c', 'd'):
        path = root / ('slot-disk-' + disk) / 'owner.txt'
        lines = path.read_text().splitlines()
        require(path.resolve() == path and 'owner=' + cfg['owner'] in lines
                and any(line.startswith('start=') for line in lines), 'missing binding slot ' + disk)
        leases[disk] = digest(path)
    return leases

def admit():
    require(cfg['candidate'] == sha and re.fullmatch(r'[\w-]+', cfg['owner'])
            and cfg['reserve_bytes'] > 0 and cfg['io_reserve_bytes'] > 0 and cfg['jobs'] > 1,
            'unarmed candidate, warm owner or resource budget')
    import yaml
    host = yaml.safe_load(profile.read_text())
    schedule = host['scheduling']
    require(host['assignment'] == root.name and host['toolchain']['cargo'] == '1.97.1'
            and schedule['heavy_builds_per_physical_device'] == 1
            and schedule['priority'] == dict(cpu=32, memory=5, io=2)
            and (profile.parent / schedule['slots']).resolve(strict=True) == root / 'teams/slot.sh',
            'host profile drift')
    devices = {d['usage']: d for d in host['devices']}
    fast, io = devices['link_and_build_temp'], devices['check_only_builds_and_test_io']
    ssd = Path(fast['root']).resolve(strict=True)
    cap = fast['wp_cap_bytes']
    require(ssd == Path(wp['operator_decision_20261217_c_drive_build_grant']['location'])
            and cap == wp['operator_decision_20261221_ssd']['size_cap_gb'] * 10**9
            and (profile.parent / io['root_relative_to_profile']).resolve(strict=True) == root
            and ssd.drive == fast['volume'] and root.drive == io['volume'] and fast['disk'] != io['disk'],
            'device admission drift')
    for device in (fast, io):
        slot = root / ('slot-disk-' + device['volume'][0].lower()) / 'owner.txt'
        require('owner=' + cfg['owner'] in slot.read_text().splitlines(), 'slot not held ' + str(slot))
    owner = ssd / cfg['owner']
    for path in (owner / 'target', owner / 'tmp', cut):
        require(path.is_dir() and path.resolve() == path, 'missing or redirected ' + str(path))
    require((owner / 'target/debug/deps').is_dir() and lane.resolve() == lane
            and pilot.resolve() == pilot, 'warm target or lane missing or redirected')
    seen = set()
    used = 0
    def fail(error):
        raise error
    for folder, dirs, files in os.walk(ssd, onerror=fail):
        for name in files:
            stat = (Path(folder) / name).stat()
            key = stat.st_dev, stat.st_ino
            if key not in seen:
                used += stat.st_size
                seen.add(key)
    free = shutil.disk_usage(ssd).free
    print(f'[{lane.name}] unique_bytes={used} cap={cap} free={free}', file=sys.stderr)
    reserve = 0 if action == 'finish' else cfg['reserve_bytes']
    io_reserve = cfg['io_reserve_bytes'] if action == 'host' else 0
    require(used + reserve <= cap and free - reserve >= 50 * 2**30
            and shutil.disk_usage(root).free - io_reserve >= 50 * 2**30, 'insufficient device budget')
    return owner

def render(core, tests, targets):
    manifest = (core / 'Cargo.toml').read_text(encoding='utf-8')
    data = tomllib.loads(manifest)
    if data['package']['name'] != 'handshake_core' or data['package']['edition'] != '2021':
        raise ValueError('unsupported core package')
    # Preserve the same root dev dependencies and all path, platform and feature rules.
    deps = manifest[manifest.index('[dependencies]'):manifest.index('[[test]]')]
    deps = re.sub(r'\bpath\s*=\s*"([^"]+)"', lambda m: 'path = ' + json.dumps((core / m[1]).resolve().as_posix()), deps)
    body = '[package]\nname = "wp012-candle"\nversion = "0.1.0"\nedition = "2021"\nautotests = false\npublish = false\n[workspace]\n'
    deps = deps.replace('[dependencies]', '[dependencies]\nhandshake_core = { path = ' + json.dumps(core.as_posix()) +
        ', features = ["app-runtime", "surreal-test-support", "test-utils"] }', 1)
    body += deps + manifest[manifest.index('[profile.'):]
    for name in targets:
        body += f'\n[[test]]\nname = "{name}"\npath = {json.dumps((tests / (name+".rs")).as_posix())}\n'
    return body

def metadata(path, locked=True):
    args = ['cargo','+1.97.1','metadata','--manifest-path',str(path/'Cargo.toml'),'--offline','--format-version','1','--filter-platform','x86_64-pc-windows-msvc','--features','app-runtime,surreal-test-support,test-utils']
    if locked:
        args += ['--locked']
    output = subprocess.check_output(args, cwd=path)
    if locked and path == pilot:
        Path(stem + '-cargo.json').write_bytes(output)
    raw = json.loads(output)
    nodes = {n['id']:n for n in raw['resolve']['nodes']}
    root = raw['resolve']['root']
    binaries = {t['name']:t for p in raw['packages'] if p['id']==root for t in p['targets'] if t['name'] in targets}
    return root,nodes,binaries
def package_pins(path):
    packages = tomllib.loads((path/'Cargo.lock').read_text(encoding='utf-8'))['package']
    return {(p['name'],p['version'],p.get('source')):p.get('checksum') for p in packages}

def edges(node):
    return {(d['name'], d['pkg'], k['kind'], k['target'])
            for d in node['deps'] for k in d['dep_kinds']}

def contract_hash():
    config_files = ['WPV-union-round.sh', 'WPV-nextest-core.toml', 'WPV-backend-profile.toml',
                    'WPV-export-refresh.sh', 'WPV-export-metadata.py', 'WPV-export-verify.py']
    contract = dict(source=cfg['source'], targets=targets, optional=cfg['optional'], cases=cases,
                    config={file: digest(packet / file) for file in config_files})
    return hashlib.sha256(json.dumps(contract, sort_keys=True).encode()).hexdigest()

def validate_removal():
    def verdict(data):
        return data['host_lead_20261226_resume']['maintenance']['product_removal']['external_runner'].get('equivalence')
    approval = verdict(wp)
    require(approval and approval['verdict'] == 'PASS' and approval['session']
            and approval['role'] in ('INTEGRATION_VALIDATOR', 'WP_VALIDATOR')
            and approval['contract_sha256'] == contract_hash(), 'independent equivalence required')
    # The validator owns the packet verdict. Refuse an unpublished approval or a
    # verdict for a different candidate, source set, runner or proof instance.
    remote = subprocess.check_output(['git', '-C', gov, 'ls-remote', 'origin', 'refs/heads/gov_kernel']).split()[0].decode()
    backed = subprocess.check_output(['git', '-C', gov, 'show', remote + ':' + (packet / 'packet.json').relative_to(gov).as_posix()])
    require(verdict(json.loads(backed)) == approval, 'unbacked equivalence')
    baseline = approval['candidate_sha']
    require(re.fullmatch('[a-f0-9]{40}', baseline), 'baseline identity')
    git('merge-base', '--is-ancestor', baseline, sha)
    for name in targets:
        require(git('show', baseline + ':src/backend/handshake_core/tests/' + name + '.rs') ==
                (tests / (name + '.rs')).read_bytes(), 'baseline drift ' + name)
    covered, gated = set(), set()
    for run in approval['runs']:
        require(re.fullmatch('[a-f0-9]{32}', run['instance']), 'proof instance')
        stem = lane / 'logs' / ('candle-' + baseline + '-' + run['instance'])
        result = Path(str(stem) + '-result.json')
        require(digest(result) == run['result_sha256'], 'changed reviewed result')
        data = json.loads(result.read_text())
        require(data['candidate'] == baseline and data['contract_sha256'] == contract_hash()
                and data['exit'] in (0, 100) and (data['build_exit'] == 0 or data['failed_builds'])
                and not any(data[k] for k in ('missing', 'unexpected', 'skipped'))
                and data['junit_sha256'] == digest(stem.with_suffix('.xml')), 'incomplete reviewed proof')
        for suffix, pin in data['evidence'].items():
            require(digest(Path(str(stem) + suffix)) == pin, 'reviewed evidence changed ' + suffix)
        # Reuse only independently accepted individual results on this baseline.
        accepted = set(run['accepted'])
        require(not covered.intersection(accepted) and not accepted.intersection(data['failures'])
                and all(case in cases and data['selected'].get(case) == cases[case]
                        and cases[case] not in data['failed_builds'] for case in accepted),
                'invalid or overlapping accepted selectors')
        covered.update(accepted)
        gated.update(accepted.intersection(data['not_run']))
    require(covered == cases.keys() and sorted(gated) == approval['not_run'], 'reviewed coverage mismatch')

def prepare():
    settings = tomllib.loads((lane / 'export-current/.cargo/config.toml').read_text(encoding='utf-8'))
    require(settings.get('env') == {'AWS_LC_SYS_PREBUILT_NASM': {'value': '1', 'force': False}},
            'candidate Cargo environment changed')
    require(not any(k in os.environ for k in ('RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS', 'CARGO_BUILD_RUSTFLAGS',
            'CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS')), 'undeclared compiler flags')
    original, graph, binaries = metadata(core)
    originals = {name for name in targets if (core / 'tests' / (name + '.rs')).exists()}
    require(originals == binaries.keys() and (not originals or originals == targets.keys()),
            'candidate has partial or conflicting original targets')
    if not originals:
        validate_removal()
    for name in originals:
        require(digest(core / 'tests' / (name + '.rs')) == targets[name], 'candidate test changed ' + name)
    pilot.mkdir(exist_ok=True)
    (pilot / 'Cargo.toml').write_text(render(core, tests, targets), encoding='utf-8')
    # Cargo alone derives the extra local root. Never unlock the candidate.
    shutil.copyfile(core / 'Cargo.lock', pilot / 'Cargo.lock')
    metadata(pilot, locked=False)
    frozen = digest(pilot / 'Cargo.lock')
    aux, adjusted, moved = metadata(pilot)
    pins = package_pins(core)
    require(digest(pilot / 'Cargo.lock') == frozen
            and package_pins(pilot) == pins | {('wp012-candle', '0.1.0', None): None}, 'lock drift')
    require(adjusted.keys() == graph.keys() | {aux}
            and all(graph[k] == adjusted[k] for k in graph if k != original), 'dependency graph drift')
    base = graph[original]
    require('candle-runtime-engine' in base['features']
            and base['features'] == adjusted[original]['features'] == adjusted[aux]['features']
            and edges(adjusted[original]) == {e for e in edges(base) if e[2] != 'dev'}
            and edges(adjusted[aux]) == edges(base) | {('handshake_core', original, None, None)},
            'feature or dependency edge drift')
    require(moved.keys() == targets.keys() and all(
        (not binaries or moved[name] == dict(binaries[name], src_path=moved[name]['src_path']))
        and moved[name]['kind'] == ['test'] and Path(moved[name]['src_path']) == tests / (name + '.rs')
        for name in targets), 'test target drift')
    Path(stem + '-graph.json').write_text(json.dumps(dict(original=graph, pilot=adjusted,
        binaries=binaries, moved=moved, pins=list(package_pins(core).items())), sort_keys=True))
    print(f'[candle] pins={len(pins)} nodes={len(graph)} features={base["features"]}', file=sys.stderr)

def identity():
    files = [config, profile, lane / 'export-current.identity', pilot / 'Cargo.toml', pilot / 'Cargo.lock',
             core / 'Cargo.toml', core / 'Cargo.lock', packet / 'WPV-union-round.sh',
             packet / 'WPV-backend-profile.toml', packet / 'WPV-nextest-core.toml']
    models = {}
    for case, (var, *required) in cfg['optional'].items():
        if case in selected:
            folder = os.environ.get(var)
            require(folder is None or Path(folder).is_absolute(), 'relative model path ' + var)
            models[case] = 'NOT_RUN'
            if folder and all((Path(folder) / f).is_file() for f in required):
                models[case] = {str(f): digest(f) if f.is_file() else None for f in
                                (Path(folder) / n for n in ('model.safetensors', 'config.json', 'tokenizer.json'))}
    files += [Path(stem + '-graph.json'), lane / 'export-current/.cargo/config.toml']
    tools = {tool: subprocess.check_output([*tool.split(), '--version'], text=True).strip()
             for tool in ('cargo', 'rustc', 'cargo nextest')}
    tools.update({k: os.environ.get(k) for k in ('AWS_LC_SYS_PREBUILT_NASM', 'RUSTUP_TOOLCHAIN',
                  'CARGO_PROFILE_DEV_DEBUG', 'CARGO_PROFILE_TEST_DEBUG', 'CARGO_INCREMENTAL', 'RUSTC_WRAPPER')})
    return dict(candidate=sha, tree=git('rev-parse', sha + '^{tree}').decode().strip(),
                contract_sha256=contract_hash(), source=cfg['source'], targets=targets,
                selected=selected, models=models, tools=tools, target=os.environ['CARGO_TARGET_DIR'],
                hashes={str(f): digest(f) for f in files})

def compiled():
    built = {}
    for line in Path(stem + '-build.jsonl').read_text(encoding='utf-8').splitlines():
        item = json.loads(line)
        if item['reason'] != 'compiler-artifact' or not item.get('executable'):
            continue
        target = item['target']
        name = target['name']
        if name in selected.values() and target['kind'] == ['test']:
            exe = Path(item['executable']).resolve(strict=True)
            require(exe.is_relative_to(Path(os.environ['CARGO_TARGET_DIR']))
                    and Path(target['src_path']) == tests / (name + '.rs'), 'unbound executable')
            built[name] = dict(path=str(exe), sha256=digest(exe), features=item['features'])
    return built

def reconcile(rc, built):
    report = pilot / 'target/nextest/default/junit.xml'
    require(report.stat().st_mtime_ns > Path(stem + '.marker').stat().st_mtime_ns, 'stale JUnit')
    archive = Path(stem + '.xml')
    shutil.copyfile(report, archive)
    rows = [(suite.get('name'), t) for suite in ET.parse(archive).iter('testsuite')
            for t in suite.findall('testcase')]
    expected = collections.Counter(('wp012-candle::' + name, case) for case, name in selected.items() if name in built)
    actual = collections.Counter((suite, t.get('name')) for suite, t in rows)
    failures = [t.get('name') for _, t in rows if t.findall('failure') or t.findall('error')]
    skips = [t.get('name') for _, t in rows if t.findall('skipped')]
    gated = sorted(k for k, v in snapshot['models'].items() if v == 'NOT_RUN' and selected[k] in built)
    result = dict(exit=rc, build_exit=int(args[2]), junit_sha256=digest(archive),
                  failures=failures, skipped=skips, not_run=gated,
                  selected=selected, candidate=sha, contract_sha256=contract_hash(),
                  failed_builds=sorted(set(selected.values()) - built.keys()),
                  missing=list((expected - actual).elements()), unexpected=list((actual - expected).elements()))
    print(json.dumps(result))
    require(expected == actual and not skips and rc == (100 if failures else 0), 'invalid round')
    result['evidence'] = {s: digest(Path(stem + s)) for s in (
        '-prepare.json', '-finish.json', '-graph.json', '-build.jsonl', '-binaries.json', '-build.log',
        '-cargo.json', '-nextest.json', '-list.log', '-run.log', '-session.log')}
    Path(stem + '-result.json').write_text(json.dumps(result, indent=2))

def binding_round():
    # Separate from both the ordinary Native round and the Candle suite.
    crate = 'handshake_swarm_event_ids'
    variants = ('leaf',) if leaf else ('baseline', 'owner')
    pin = cfg['source']
    cases = pin['cases'] if leaf else ['mcp::binding::tests::' + name for name in pin['cases']]
    export = lane / 'export-current'
    native = export / 'src/frontend/handshake_native'
    baseline = native / 'src/mcp/binding.rs'
    wire = export / 'src/frontend/handshake_host_ports/mcp_wire/src/binding.rs'
    nex = packet / ('WPV-nextest-core.toml' if leaf else 'WPV-nextest-native.toml')
    owner = export / 'src/backend' / crate
    if leaf:
        task = json.loads((packet / 'MT-172.json').read_bytes())
        mapping = task['proof']['moved_component_unit_selectors_20261015']['moved_unit_owner']
        require(mapping['manifest'] == 'src/backend/' + crate + '/Cargo.toml'
                and mapping['target_kind'] == 'lib' and mapping['declared_features'] == []
                and mapping['selectors'] == cases, 'PT041 owner drift')
    target = Path(os.environ['CARGO_TARGET_DIR']).resolve(strict=True)
    instance = lane / 'logs' / args[0]
    features = 'integration,integration_tests,wgpu_screenshots'
    require(re.fullmatch('[a-f0-9]{32}', instance.name) and instance.resolve() == instance,
            'invalid binding instance')
    require(os.name == 'nt' and len(set(cases)) == len(cases) == (3 if leaf else 11) and
            os.environ['HANDSHAKE_PROOF_SOURCE_SHA'] == sha and cfg['candidate'] == sha,
            'binding identity or platform mismatch')

    def save(name, value):
        with (instance / name).open('x', encoding='utf-8') as stream:
            json.dump(value, stream, indent=2, sort_keys=True)

    def inputs():
        if leaf:
            source = {}
            for rel, blob in (('Cargo.toml', pin['manifest']), ('src/lib.rs', pin['lib'])):
                path = owner / rel
                data = path.read_bytes()
                require(git('rev-parse', sha + ':' + path.relative_to(export).as_posix()).decode().strip() == blob
                        and data == git('cat-file', 'blob', blob), 'PT041 source drift ' + rel)
                source[rel] = data
            return source
        data = []
        for key, path in zip(variants, (baseline, wire)):
            rel = path.relative_to(export).as_posix()
            raw = path.read_bytes()
            require(git('rev-parse', sha + ':' + rel).decode().strip() == pin[key] and
                    raw == git('cat-file', 'blob', pin[key]), 'binding blob drift ' + key)
            data.append(raw)
        original, shared = data
        split = original.index(b'#[cfg(test)]\nmod tests {')
        suffix = original[split:]
        combined = shared + b'\n' + suffix
        require(original[:split].count(b'\n') == 838 and
                original[:split].replace(b'crate::mcp::server::', b'crate::server::') == shared + b'\n'
                and hashlib.sha256(suffix).hexdigest() == pin['suffix']
                and hashlib.sha256(combined).hexdigest() == pin['assembled'], 'private source drift')
        return dict(baseline=original, owner=combined)

    def graph(folder, frozen=True):
        cmd = ['cargo', 'metadata', '--offline', '--format-version', '1',
               '--filter-platform', 'x86_64-pc-windows-msvc']
        if frozen:
            cmd.append('--locked')
        if folder == native:
            cmd.extend(['--features', features])
        result = json.loads(subprocess.check_output(cmd, cwd=folder))
        require(Path(result['target_directory']) == target, 'unexpected Cargo target')
        return result

    def workspace():
        allowed = {'Cargo.lock', 'Cargo.toml'}
        if leaf:
            allowed.add('src/lib.rs')
        for key in (() if leaf else variants):
            allowed.update(key + '/' + rel for rel in ('Cargo.toml','src/lib.rs','src/mcp/mod.rs','src/mcp/binding.rs'))
        dirs = {parent for rel in allowed for parent in (pilot / rel).parents}
        for entry in pilot.rglob('*'):
            require(entry.resolve(strict=True) == entry and
                    (entry in dirs if entry.is_dir() else
                     entry.relative_to(pilot).as_posix() in allowed and entry.stat().st_nlink == 1),
                    'unexpected workspace entry ' + str(entry))
        for parent in (pilot, *pilot.parents):
            for name in ('config','config.toml'):
                require(not (parent/'.cargo'/name).exists(), 'unexpected Cargo config below ' + str(parent))
        require(Path(os.environ['HANDSHAKE_ARTIFACTS_ROOT']) == art and
                Path(os.environ['CARGO_TARGET_DIR']) == target and (target/'debug/deps').resolve() == target/'debug/deps',
                'unexpected artifacts or target')
        for k in os.environ:
            if k.startswith(('CARGO_PROFILE_', 'CARGO_TARGET_', 'CARGO_BUILD_', 'NEXTEST_')):
                require(k in ('CARGO_PROFILE_DEV_DEBUG', 'CARGO_PROFILE_TEST_DEBUG',
                              'CARGO_BUILD_JOBS', 'CARGO_TARGET_DIR'), 'unapproved override ' + k)

    def prepare_leaf(source):
        for rel, raw in source.items():
            path = pilot / rel
            path.parent.mkdir(exist_ok=True)
            if not path.exists():
                with path.open('xb') as f:
                    f.write(raw)
            require(path.read_bytes() == raw, 'PT041 workspace drift ' + rel)
        workspace()
        lock = pilot / 'Cargo.lock'
        if not lock.exists():
            graph(pilot, False)
        result = graph(pilot)
        save('cargo.json', result)
        workspace()
        release = dict(name=crate, version='0.1.0')
        require(tomllib.loads(lock.read_text()) == dict(version=4, package=[release]), 'PT041 lock drift')
        package, = result['packages']
        lib, = package['targets']
        node, = result['resolve']['nodes']
        uid = package['id']
        require(package['name'] == crate and package['version'] == release['version']
                and Path(package['manifest_path']) == pilot/'Cargo.toml' and not package['source']
                and not package['features'] and not package['dependencies']
                and result['workspace_members'] == [uid] and result['resolve']['root'] == node['id'] == uid
                and not node['deps'] and not node['features']
                and lib['kind'] == ['lib'] and lib['name'] == crate and lib['test']
                and Path(lib['src_path']) == pilot/'src/lib.rs', 'PT041 owner graph drift')
        save('ids.json', {'leaf': uid})

    def prepare_pair():
        instance.mkdir()
        pilot.mkdir(exist_ok=True)
        workspace()
        require(not any(k in os.environ for k in ('RUSTFLAGS','CARGO_ENCODED_RUSTFLAGS',
                'CARGO_BUILD_RUSTFLAGS','CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS',
                'RUSTC_WORKSPACE_WRAPPER','CARGO_BUILD_TARGET','CARGO_ENCODED_RUSTDOCFLAGS',
                'RUSTC','CARGO_INCREMENTAL_OVERRIDE','CARGO_ALIAS_NEXTEST')), 'undeclared compiler configuration')
        require(tomllib.loads((export / '.cargo/config.toml').read_text())['env'] ==
                {'AWS_LC_SYS_PREBUILT_NASM': {'value': '1', 'force': False}}, 'Cargo environment drift')
        source = inputs()
        version = subprocess.check_output(['rustc','-vV'], text=True).splitlines()
        require('host: x86_64-pc-windows-msvc' in version and 'release: 1.97.1' in version,
                'wrong binding toolchain')
        if leaf:
            return prepare_leaf(source)
        reference = graph(native)
        save('native.json', reference)
        nodes = {n['id']:n for n in reference['resolve']['nodes']}
        packages = {p['id']:p for p in reference['packages']}
        host = nodes[reference['resolve']['root']]
        require(set(host['features']) == {'default','bundled-fonts',*features.split(',')},
                'unexpected Native features')
        deps = {'serde':'1.0.229', 'serde_json':'1.0.151', 'windows_sys':'0.61.2'}
        # Native metadata also includes features from unrelated units. Match the compiled
        # Native fingerprints for these three dependencies, then check the full closure.
        metadata_only = {'serde_json': {'indexmap', 'preserve_order'},
                         'windows_sys': {'Win32_NetworkManagement', 'Win32_NetworkManagement_IpHelper'}}
        direct = {}
        manifest = '\n[dependencies]\n'
        for name, version in deps.items():
            pkg, = {d['pkg'] for d in host['deps'] if d['name'] == name}
            desc = packages[pkg]
            require(desc['version'] == version, 'changed Native dependency ' + name)
            direct[name] = (pkg, None)
            active = sorted(set(nodes[pkg]['features']) - metadata_only.get(name, set()))
            manifest += desc['name'] + ' = { version = "=' + version + '", default-features = false, features = ' + json.dumps(active) + ' }\n'
        # serde_json disables memchr defaults. Native enables them through other consumers.
        memchr, = {d['pkg'] for d in nodes[direct['serde_json'][0]]['deps'] if d['name'] == 'memchr'}
        require(packages[memchr]['version'] == '2.8.2', 'Native memchr pin drift')
        direct['memchr'] = (memchr, 'dev')
        manifest += '\n[dev-dependencies]\nmemchr = "=2.8.2"\n'
        # Resolver 2 unifies proc-macro dependencies with build dependencies on the host.
        derive, = {d['pkg'] for d in nodes[direct['serde'][0]]['deps'] if d['name'] == 'serde_derive'}
        manifest += '\n[build-dependencies]\n'
        for name, version in (('syn','3.0.6'), ('quote','1.0.45'), ('proc_macro2','1.0.106')):
            pkg, = {d['pkg'] for d in nodes[derive]['deps'] if d['name'] == name}
            desc = packages[pkg]
            require(desc['version'] == version and 'default' in nodes[pkg]['features'],
                    'Native host dependency drift ' + name)
            direct[name] = (pkg, 'build')
            manifest += desc['name'] + ' = "=' + version + '"\n'
        files = {'Cargo.toml': b'[workspace]\nresolver = "2"\nmembers = ["baseline", "owner"]\n'}
        for key in variants:
            files[key + '/Cargo.toml'] = (f'[package]\nname = "wp012-binding-{key}"\n'
                'version = "0.1.0"\nedition = "2021"\npublish = false\n'
                '[lib]\nname = "handshake_native"\n' + manifest).encode()
            files[key + '/src/lib.rs'] = b'pub mod mcp;\n'
            files[key + '/src/mcp/mod.rs'] = b'pub mod binding;\n'
            files[key + '/src/mcp/binding.rs'] = source[key]
        for rel, data in files.items():
            path = pilot / rel
            require(path.resolve() == path, 'redirected helper path')
            path.parent.mkdir(parents=True, exist_ok=True)
            if not path.exists():
                with path.open('xb') as f:
                    f.write(data)
            require(path.read_bytes() == data, 'existing workspace drift ' + rel)
        workspace()
        lock = pilot / 'Cargo.lock'
        if not lock.exists():
            with lock.open('xb') as f:
                f.write((native / 'Cargo.lock').read_bytes())
            graph(pilot, False)
        aux = graph(pilot)
        save('cargo.json', aux)
        ids = {}
        for key in variants:
            desc, = [p for p in aux['packages'] if p['name'] == 'wp012-binding-' + key]
            ids[key] = desc['id']
            lib, = desc['targets']
            require(lib['name'] == 'handshake_native' and lib['kind'] == ['lib'] and
                    Path(lib['src_path']) == pilot/key/'src/lib.rs', 'unexpected lib')
        require(set(aux['workspace_members']) == set(ids.values()), 'membership drift')
        pins = package_pins(native)
        for k, checksum in package_pins(pilot).items():
            if k not in [('wp012-binding-' + key,'0.1.0',None) for key in variants]:
                require(checksum and pins.get(k) == checksum, 'unverified package ' + str(k))
        closure = {}
        for node in aux['resolve']['nodes']:
            if node['id'] in ids.values():
                require(edges(node) == {(name, pkg, kind, None) for name, (pkg, kind) in direct.items()},
                        'binding edge drift')
            else:
                ref = nodes[node['id']]
                # Native metadata can unify unrelated host and target features. Require the exact
                # compiled closure below as well as a matching Native provider for every edge.
                require(set(node['features']) <= set(ref['features']) and edges(node) <= edges(ref),
                        'effective feature or edge drift: ' + node['id'])
                dep = packages[node['id']]
                ident = dep['name'].replace('-', '_')
                require(ident not in closure, 'duplicate dependency ' + ident)
                closure[ident] = [dep['name'], dep['version'], sorted(node['features']),
                                  sorted(d['name'] for d in node['deps'])]
        save('closure.json', closure)
        require(hashlib.sha256(json.dumps(closure, sort_keys=True).encode()).hexdigest() == pin['closure'],
                'effective binding closure differs from Native fingerprints')
        save('ids.json', ids)

    def identity():
        workspace()
        original = inputs()
        if leaf:
            require(all((pilot/rel).read_bytes() == raw for rel,raw in original.items()),
                    'PT041 workspace no longer matches export')
        sources = [owner/'Cargo.toml', owner/'src/lib.rs'] if leaf else [
            baseline, wire, native/'Cargo.toml', native/'Cargo.lock']
        files = [*sources, export/'.cargo/config.toml',
                 profile, nex, packet/'WPV-union-round.sh',
                 packet/'WPV-export-refresh.sh', packet/'WPV-export-verify.py', packet/'WPV-export-metadata.py']
        for f in pilot.rglob('*'):
            require(f.resolve() == f, 'redirected workspace path')
            if f.is_file():
                files.append(f)
        rust = [p for p in files if p.suffix == '.rs']
        require(len(rust) == (2 if leaf else 8), 'external Rust root drift')
        for path in ([] if leaf else rust):
            compact = re.sub(r'\s+', '', path.read_text(encoding='utf-8'))
            require(not any(term in compact for term in pin['forbidden']), 'AC215-8 ' + str(path))
        names = ('cargo','cargo-nextest','rustc','link.exe') if leaf else ('cargo','cargo-nextest','rustc','icacls')
        metadata = ('ids.json','cargo.json') if leaf else ('ids.json','native.json','cargo.json','closure.json')
        return dict(candidate=sha, tree=git('rev-parse', sha+'^{tree}').decode().strip(),
                    cfg={k:v for k,v in cfg.items() if not k.startswith('previous')},
                    tools={name:digest(Path(shutil.which(name))) for name in names},
                    versions=[subprocess.check_output(cmd, text=True).strip() for cmd in
                              (['cargo','-V'], ['rustc','-vV'], ['cargo','nextest','--version'])],
                    hashes={str(p):digest(p) for p in files},
                    metadata={f:digest(instance/f) for f in metadata},
                    env={k:os.environ.get(k) for k in ('CARGO_HOME','CARGO_NET_OFFLINE','HANDSHAKE_ARTIFACTS_ROOT',
                         'CARGO_PROFILE_DEV_DEBUG','CARGO_PROFILE_TEST_DEBUG',
                         'CARGO_TARGET_DIR','CARGO_BUILD_JOBS','RUSTUP_TOOLCHAIN','CARGO_INCREMENTAL',
                         'RUSTC_WRAPPER','HANDSHAKE_PROOF_SOURCE_SHA','AWS_LC_SYS_PREBUILT_NASM')})

    def history(state):
        prev, expected = cfg['previous'], cfg['previous_sha256']
        seen, latest = set(), {}
        while prev or expected:
            require(re.fullmatch('[a-f0-9]{32}', prev) and prev not in seen, 'invalid prior instance')
            seen.add(prev)
            old = instance.parent / prev
            report = old/'complete.json'
            require(old.resolve() == old and report.resolve() == report and digest(report) == expected,
                    'prior receipt mismatch')
            prior = json.loads(report.read_bytes())
            require(prior['identity'] == state and prior['instance'] == prev, 'prior inputs changed')
            require({'start.json','outcomes.json'} <= prior['evidence'].keys(), 'missing evidence')
            for path, value in prior['evidence'].items():
                require(Path(path).name == path and (old/path).resolve() == old/path and
                        digest(old/path) == value, 'prior evidence drift')
            before = json.loads((old/'start.json').read_bytes())
            require(set(prior['results']) == set(variants) and before['identity'] == state and
                    prior['results'] == json.loads((old/'outcomes.json').read_bytes()), 'prior report drift')
            if not latest:
                latest = prior['results']
            prev, expected = before['prior'], before['prior_sha256']
        return latest

    def selected():
        state = identity()
        carried = {key:[] for key in variants}
        for key, result in history(state).items():
            if result.get('green') and (result.get('valid') or result.get('retained')):
                require(set(result['green']) <= set(cases), 'unknown prior test')
                path = Path(result['exe'])
                if path.is_file() and path.resolve() == path and digest(path) == result['hash']:
                    carried[key] = result['green']
        active = {key:sorted(set(cases)-set(carried[key])) for key in variants}
        require(any(active.values()), 'no missing cases')
        save('start.json', dict(identity=state, active=active, carried=carried,
             slots=binding_slots(), prior=cfg['previous'], prior_sha256=cfg['previous_sha256'],
             export_identity=digest(lane/'export-current.identity'), config=digest(config)))
        emit(BINDING_SELECTED=' '.join(k for k in variants if active[k]))

    if action == 'freeze':
        workspace()
        key = args[1]
        require(key in variants, 'unknown producer')
        binaries = json.loads((instance/(key+'.json')).read_bytes())['rust-binaries']
        item, = binaries.values()
        exe = Path(item['binary-path']).resolve(strict=True)
        require(exe.parent == target/'debug/deps' and exe.suffix == '.exe', 'unexpected executable')
        save(key+'.exe.json', dict(exe=str(exe), hash=digest(exe)))
        return
    if action == 'prepare':
        prepare_pair()
        selected()
        return
    start = json.loads((instance/'start.json').read_bytes())
    def verify():
        require(identity() == start['identity'] and digest(config) == start['config'] and
                digest(lane/'export-current.identity') == start['export_identity'], 'proof inputs changed')
    def profile_bytes(key):
        lines = nex.read_bytes().splitlines(keepends=True)
        defaults = b''.join(lines[:3] + lines[26:28] if leaf else lines[:6])
        store = f'../logs/{instance.name}/{key}/nextest'
        data = defaults + f'\n[store]\ndir = "{store}"\n'.encode()
        expected = {'slow-timeout': {'period': '60s', 'terminate-after': 5},
                    'test-threads': 1, 'junit': {'path': 'junit.xml'}}
        require(tomllib.loads(data.decode()) == {'profile': {'default': expected}, 'store': {'dir': store}},
                'GP-354 binding profile drift')
        return data

    if action == 'producer':
        verify()
        key = args[1]
        require(key in variants and start['active'][key], 'unexpected producer')
        (instance/key).mkdir()
        require((instance/key).resolve() == instance/key, 'redirected producer store')
        with (instance/(key+'.toml')).open('xb') as f:
            f.write(profile_bytes(key))
        return
    if action == 'finish':
        verify()
        admit()
        report = json.loads((instance/'outcomes.json').read_bytes())
        require(set(report) == set(variants), 'incomplete comparison')
        history(start['identity'])
        for result in report.values():
            if result.get('valid') or result.get('retained'):
                require(digest(Path(result['exe'])) == result['hash'], 'binary changed after run')
        evidence = {f.name:digest(f) for f in instance.iterdir() if f.is_file()}
        save('complete.json', dict(instance=instance.name, identity=start['identity'],
             results=report, evidence=evidence))
        print('PT041 results' if leaf else 'binding results', instance, 'receipt=' + digest(instance/'complete.json'))
        for key, result in report.items():
            print(key, 'green', len(result['green']), 'failures', str(result.get('failed', [])[:11])[:1200],
                  'error', str(result.get('error', ''))[:400])
        require(all(r.get('valid') and set(r['green']) == set(cases) for r in report.values()),
                'binding comparison incomplete')
        return

    verify()
    ids = json.loads((instance/'ids.json').read_bytes())
    results, ready = {}, {}
    previous = history(start['identity'])
    for key in variants:
        if not start['active'][key]:
            results[key] = previous[key]
            require(digest(Path(results[key]['exe'])) == results[key]['hash'], 'carried binary changed')
            continue
        result = results[key] = dict(valid=False, green=start['carried'][key])
        if result['green']:
            result.update(retained=True, exe=previous[key]['exe'], hash=previous[key]['hash'])
        try:
            result['build'] = int((instance/(key+'.rc')).read_text())
            require(result['build'] == 0, 'producer failed')
            binaries = json.loads((instance/(key+'.json')).read_bytes())['rust-binaries']
            name, = binaries
            item = binaries[name]
            exe = Path(item['binary-path']).resolve(strict=True)
            require(name == (crate if leaf else 'wp012-binding-'+key) and item['package-id'] == ids[key] and
                    item['binary-name'] == (crate if leaf else 'handshake_native') and exe.parent == target/'debug/deps'
                    and exe.suffix == '.exe', 'unexpected binary')
            locked = json.loads((instance/(key+'.exe.json')).read_bytes())
            require(locked == dict(exe=str(exe), hash=digest(exe)), 'executable changed between producers')
            result.update(locked)
            if result['green'] and any(locked[k] != previous[key][k] for k in ('exe','hash')):
                result.update(green=[], retained=False)
                start['active'][key] = sorted(cases)
            ready[key] = name
        except (SystemExit, Exception) as e:
            result['error'] = str(e)
    paths = [Path(r['exe']) for r in results.values() if 'exe' in r]
    require(len(paths) < 2 or not paths[0].samefile(paths[1]), 'aliased test binaries')
    for key, name in ready.items():
        result = results[key]
        try:
            wanted = start['active'][key]
            work = instance / key
            require(work.is_dir() and work.resolve() == work and work.is_relative_to(art), 'redirected runtime root')
            env = dict(os.environ, RUST_MIN_STACK='10485760', HANDSHAKE_TEST_ARTIFACTS_ROOT=str(work))
            for var in ('TMP','TEMP','TMPDIR','LOCALAPPDATA'):
                env[var] = str(work)
            env.pop('HANDSHAKE_ARGUS_BINDING_ROOT',None)
            local_profile = instance/(key+'.toml')
            expected = profile_bytes(key)
            common = ['--cargo-metadata',str(instance/'cargo.json'),
                      '--binaries-metadata',str(instance/(key+'.json')), '--config-file',str(local_profile)]
            def launch(step, options, output):
                verify()
                require(work.resolve() == work and local_profile.read_bytes() == expected, 'runtime or profile drift')
                require(start['slots'] == binding_slots(), 'slot custody interrupted')
                require(digest(Path(result['exe'])) == result['hash'], 'executable changed')
                with (instance/(key+output)).open('xb') as log, (instance/(key+output+'.err')).open('xb') as err:
                    return subprocess.run(['cargo','nextest',step,*common,*options], cwd=pilot,
                        env=env, stdout=log, stderr=err).returncode
            require(launch('list',['--message-format','json'],'.list') == 0, 'listing failed')
            suites = json.loads((instance/(key+'.list')).read_bytes())['rust-suites']
            require(set(suites) == {name} and set(suites[name]['testcases']) == set(cases)
                    and all(not row['ignored'] for row in suites[name]['testcases'].values()), 'selector drift')
            xml = work/'nextest/default/junit.xml'
            require(not xml.exists() and xml.resolve() == xml, 'redirected JUnit path')
            marker = instance/(key+'.marker')
            marker.touch(exist_ok=False)
            rc = result['exit'] = launch('run',['--no-fail-fast','-E',
                ' | '.join('test(='+case+')' for case in wanted)], '.run')
            require(xml.resolve() == xml and xml.stat().st_mtime_ns > marker.stat().st_mtime_ns,
                    'stale or redirected JUnit')
            require(local_profile.read_bytes() == expected and start['slots'] == binding_slots(),
                    'profile or custody changed during test')
            archive = instance/(key+'.xml')
            shutil.copyfile(xml, archive)
            rows = [(s.get('name'), t) for s in ET.parse(archive).iter('testsuite') for t in s.findall('testcase')]
            actual = collections.Counter((suite,t.get('name')) for suite,t in rows)
            expected = collections.Counter((name,c) for c in wanted)
            failed = [t.get('name') for _,t in rows if t.findall('failure') or t.findall('error')]
            skipped = [t.get('name') for _,t in rows if t.findall('skipped')]
            details = {row.get('name'): [child.get('type', child.tag) for child in row
                                        if child.tag in ('failure','error','skipped')]
                       for _,row in rows}
            result.update(failed=failed, skipped=skipped, classes=details, missing=list((expected-actual).elements()),
                          extra=list((actual-expected).elements()))
            require(actual == expected and not skipped and rc == (100 if failed else 0), 'invalid JUnit or exit')
            result.update(valid=True, retained=False, green=sorted(set(cases)-set(failed)))
        except (SystemExit, Exception) as e:
            result['error'] = str(e)
    save('outcomes.json', results)

if isolated:
    if action != 'host':
        require(binding_slots() == json.loads(os.environ['BINDING_SLOTS']), 'slot custody changed')
    if action not in ('host', 'capacity'):
        binding_round()
        sys.exit(0)
else:
    cases = selection()
    chosen = cfg['cases'] or sorted(cases)
    require(set(chosen) <= cases.keys() and len(set(chosen)) == len(chosen), 'unknown or duplicate selection')
    selected = {case: cases[case] for case in chosen}
    if action == 'check':
        print(json.dumps(dict(candidate=sha, selected=selected, pins=targets, contract_sha256=contract_hash())))
        sys.exit(0)
if action in ('host', 'capacity'):
    owner = admit()
    if action == 'host':
        if isolated:
            emit(BINDING_SLOTS=json.dumps(binding_slots(), sort_keys=True))
        emit(HOST_PROFILE=profile.as_posix(), WORKTREE=repo.as_posix(), LANE=lane.as_posix(),
             ARTIFACT_ROOT=art.as_posix(), TARGET=(owner / 'target').as_posix(),
             BUILD_TEMP=(owner / 'tmp').as_posix(), CARGO_BUILD_JOBS=cfg['jobs'])
    sys.exit(0)

stem = args[0]
if action == 'prepare':
    prepare()
    emit(CANDLE_BINS=' '.join(sorted(set(selected.values()))))
if action == 'list':
    built = json.loads(Path(stem + '-binaries.json').read_text())
    listed = json.loads(Path(stem + '-nextest.json').read_text())['rust-binaries']
    require(set(listed) == {'wp012-candle::' + name for name in built}
            and all(Path(listed['wp012-candle::' + name]['binary-path']) == Path(item['path'])
                    and digest(Path(item['path'])) == item['sha256'] for name, item in built.items()),
            'nextest binary selection drift')
    sys.exit(0)
if action == 'compiled':
    built = compiled()
    Path(stem + '-binaries.json').write_text(json.dumps(built))
    emit(CANDLE_FILTER=' | '.join('test(=' + case + ')' for case in selected if selected[case] in built),
         READY_BINS=' '.join(sorted(built)))
    sys.exit(0)
snapshot = identity()
Path(stem + '-' + action + '.json').write_text(json.dumps(snapshot, indent=2))
print('[candle] models=' + json.dumps(snapshot['models']), file=sys.stderr)
if action == 'finish':
    require(snapshot == json.loads(Path(stem + '-prepare.json').read_text()), 'proof inputs changed')
    admit()
    if args[1] != 'build':
        built = compiled()
        require(built == json.loads(Path(stem + '-binaries.json').read_text()), 'executables changed')
        reconcile(int(args[1]), built)
PY_CANDLE
}

if [[ "$MODE" = binding-external || "$MODE" = swarm-event-ids ]]; then
  installer_root="$(printenv 'ProgramFiles(x86)')"
  [[ -n "$installer_root" ]] || { echo "[binding] missing installer root" >&2; exit 2; }
  vswhere="$(cygpath -u "$installer_root")/Microsoft Visual Studio/Installer/vswhere.exe"
  linker="$("$vswhere" -utf8 -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 \
    -find 'VC\Tools\MSVC\*\bin\Hostx64\x64\link.exe')"
  linker="${linker%$'\r'}"
  [[ -n "$linker" && "$linker" != *$'\n'* && "$linker" != *$'\r'* ]] || {
    echo "[binding] expected exactly one MSVC x64 linker" >&2; exit 2;
  }
  linker="$(cygpath -u "$linker")"
  [[ -x "$linker" && "$linker" == */VC/Tools/MSVC/*/bin/Hostx64/x64/link.exe ]] || {
    echo "[binding] invalid MSVC x64 linker" >&2; exit 2;
  }
  export PATH="${linker%/*}:$PATH"
  type -a link find sort
  [[ "$(command -v link)" -ef "$linker" && "$(command -v find)" -ef /usr/bin/find &&
     "$(command -v sort)" -ef /usr/bin/sort ]] || {
    echo "[binding] GP-345 requires MSVC link and Git Unix find and sort first" >&2; exit 2;
  }
fi

REMOTE=origin
if [[ "$MODE" = candle-external-check ]]; then
  candle_config check
  exit 0
elif [[ "$MODE" = candle-external || "$MODE" = binding-external || "$MODE" = swarm-event-ids ]]; then
  SETTINGS="$(candle_config host)"
  eval "$SETTINGS"
  [[ "$MODE" != binding-external && "$MODE" != swarm-event-ids ]] || export BINDING_SLOTS
  EXPORT_ROOT="$LANE"
  REMOTE=github
  ROUND_OUTPUT_SUFFIX=""
  MT168_RESOURCE_OVERRIDE=0
else
HOST_PROFILE="$PROJECT_ROOT/gov-runtime/host-profile-wp012.json"
[[ -f "$HOST_PROFILE" ]] || { echo "[run-round] FATAL: declared host profile missing: $HOST_PROFILE"; exit 2; }
eval "$(python - "$HOST_PROFILE" <<'PY'
import json, shlex, sys
p = json.load(open(sys.argv[1], encoding='utf-8-sig'))
for k in ('LANE', 'TARGET', 'WORKTREE', 'NEXTEST', 'ARTIFACT_ROOT', 'WP_CAP_BYTES'):
    print(k + '=' + shlex.quote(str(p[k])))
print('ROUND_OUTPUT_SUFFIX=' + shlex.quote(str(p.get('ROUND_OUTPUT_SUFFIX', ''))))
for k, v in p['env'].items():
    print(('HOST_NATIVE_PATH' if k == 'PATH' else 'export ' + k) + '=' + shlex.quote(str(v)))
PY
)"
export PATH="$(cygpath -p -u "$HOST_NATIVE_PATH")"
[[ "$ROUND_OUTPUT_SUFFIX" =~ ^(-[a-z0-9]+)*$ ]] || { echo "[run-round] FATAL: unsafe round output suffix"; exit 2; }
OUT_SUFFIX="$OUT_SUFFIX$ROUND_OUTPUT_SUFFIX"
[[ -d "$ARTIFACT_ROOT" ]] || { echo "[run-round] FATAL: designated artifact root absent"; exit 2; }
[[ "$LANE" == "$ARTIFACT_ROOT/WP-KERNEL-012/MT-170/"* && "$TARGET" == "$LANE/target" ]] \
  || { echo "[run-round] FATAL: host output is outside assigned MT owner"; exit 2; }
EXPORT_ROOT="$LANE"
MT168_RESOURCE_OVERRIDE="$(python - "$SCRIPT_DIR" "$SHA" <<'PY_OVERRIDE'
import json, pathlib, sys
root = pathlib.Path(sys.argv[1])
decision = json.loads((root / 'MT-168.json').read_text(encoding='utf-8-sig')).get('operator_decision_20261009_resource_override', {})
selection = json.loads((root / 'WPV-round-selection.json').read_text(encoding='utf-8-sig'))
enabled = (decision.get('state') == 'APPROVED' and decision.get('mt_id') == 'MT-168'
           and decision.get('candidate_commit') == sys.argv[2]
           and decision.get('resource_refusal_enabled') is False and decision.get('resource_stopping_enabled') is False
           and selection.get('candidate') == sys.argv[2] and selection.get('work_owner_mt') == 'MT-168'
           and selection.get('covers') == ['MT-168'])
print('1' if enabled else '0')
PY_OVERRIDE
)"
fi

# Own child only: compilation scheduling preserves this shell and test launch.
compile_cargo() {
  MT168_RESOURCE_OVERRIDE="$MT168_RESOURCE_OVERRIDE" HANDSHAKE_COMPILER_HOST_PROFILE="$HOST_PROFILE" python - "$@" <<'PY_COMPILER_PRIORITY'
import ctypes as c
from ctypes import wintypes as w
import datetime, json, os, pathlib, shutil, subprocess, sys
if '--message-format' in sys.argv:
    sys.stdout = sys.stderr

if os.name != 'nt':
    raise RuntimeError('Declared Windows compiler scheduling requires Windows Python')
with open(os.environ['HANDSHAKE_COMPILER_HOST_PROFILE'], encoding='utf-8') as profile_file:
    if profile_file.name.endswith('.yaml'):
        import yaml
        priority = yaml.safe_load(profile_file)['scheduling']['priority']
        scheduling = dict(cpu_class=priority['cpu'], memory_priority=priority['memory'],
                          effective_io_priority=priority['io'])
    else:
        scheduling = json.load(profile_file)['compilation_scheduling']
if (scheduling['cpu_class'], scheduling['memory_priority'], scheduling['effective_io_priority']) != (32, 5, 2):
    raise RuntimeError('Declared compilation scheduling must match Normal policy')
print('[run-round] compiler_scheduling_declared ' + json.dumps(scheduling), flush=True)
k = c.WinDLL('kernel32', use_last_error=True)
n = c.WinDLL('ntdll')
k.OpenProcess.argtypes = [w.DWORD, w.BOOL, w.DWORD]
k.OpenProcess.restype = w.HANDLE
k.CloseHandle.argtypes = [w.HANDLE]
k.GetPriorityClass.argtypes = [w.HANDLE]
k.GetPriorityClass.restype = w.DWORD
k.SetPriorityClass.argtypes = [w.HANDLE, w.DWORD]
k.GetProcessInformation.argtypes = [w.HANDLE, c.c_int, c.c_void_p, w.DWORD]
k.SetProcessInformation.argtypes = [w.HANDLE, c.c_int, c.c_void_p, w.DWORD]
k.GetProcessTimes.argtypes = [w.HANDLE] + [c.POINTER(w.FILETIME)] * 4
k.QueryFullProcessImageNameW.argtypes = [w.HANDLE, w.DWORD, w.LPWSTR, c.POINTER(w.DWORD)]
for api in (n.NtQueryInformationProcess, n.NtSetInformationProcess):
    api.restype = c.c_long
n.NtQueryInformationProcess.argtypes = [w.HANDLE, c.c_int, c.c_void_p, w.ULONG, c.POINTER(w.ULONG)]
n.NtSetInformationProcess.argtypes = [w.HANDLE, c.c_int, c.c_void_p, w.ULONG]

def check(ok):
    if not ok:
        raise c.WinError(c.get_last_error())

def ntcheck(status):
    if status != 0:
        raise RuntimeError('Priority NTSTATUS ' + hex(status & 0xffffffff))

def normalized(path):
    return os.path.normcase(os.path.realpath(path))

def priorities(handle):
    mem = w.DWORD()
    check(k.GetProcessInformation(handle, 0, c.byref(mem), 4))
    out = {'cpu': k.GetPriorityClass(handle), 'memory': mem.value}
    for cls, key in ((33, 'io_configured'), (110, 'io_effective')):
        val, length = w.ULONG(), w.ULONG()
        ntcheck(n.NtQueryInformationProcess(handle, cls, c.byref(val), 4, c.byref(length)))
        out[key] = val.value
    return out

def normalize(pid, expected_path, kind, mutate=True, expected_creation_filetime=None):
    handle = k.OpenProcess(0x600, False, pid)
    check(handle)
    try:
        image, size = c.create_unicode_buffer(32768), w.DWORD(32768)
        check(k.QueryFullProcessImageNameW(handle, 0, image, c.byref(size)))
        if normalized(image.value) != normalized(expected_path):
            raise RuntimeError('Compiler scheduling executable identity mismatch')
        times = [w.FILETIME() for _ in range(4)]
        check(k.GetProcessTimes(handle, *[c.byref(v) for v in times]))
        start = (times[0].dwHighDateTime << 32) | times[0].dwLowDateTime
        if expected_creation_filetime is not None:
            if start != expected_creation_filetime:
                raise RuntimeError('Cache server creation identity changed')
        before = priorities(handle)
        if mutate:
            check(k.SetPriorityClass(handle, 32))
            val = w.DWORD(5)
            check(k.SetProcessInformation(handle, 0, c.byref(val), 4))
            val.value = 2
            ntcheck(n.NtSetInformationProcess(handle, 33, c.byref(val), 4))
        after = priorities(handle)
        record = dict(utc=datetime.datetime.now(datetime.timezone.utc).isoformat(),
                      kind=kind, pid=pid, start_filetime=start, image=image.value,
                      before=before, after=after)
        print('[run-round] compiler_scheduling ' + json.dumps(record), flush=True)
        if after != dict(cpu=32, memory=5, io_configured=2, io_effective=2):
            raise RuntimeError('Compiler scheduling readback mismatch')
    finally:
        k.CloseHandle(handle)

normalize(os.getpid(), sys.executable, 'owned_compile_launcher')
wrapper = os.environ.get('RUSTC_WRAPPER', '')
if pathlib.Path(wrapper).name.lower() == 'sccache.exe':
    port = os.environ.get('SCCACHE_SERVER_PORT', '')
    if not port.isdecimal() or not 0 < int(port) < 65536:
        raise RuntimeError('Exact declared sccache port required')
    ps = r'''
$ErrorActionPreference = 'Stop'
$connections = @(Get-NetTCPConnection -State Listen -ErrorAction Stop | Where-Object { $_.LocalPort -eq [int]$env:SCCACHE_SERVER_PORT })
$ids = @($connections.OwningProcess | Select-Object -Unique)
$me = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$rows = @($ids | ForEach-Object {
    $p = Get-CimInstance Win32_Process -Filter "ProcessId=$_"
    if (-not $p) { throw 'Cache endpoint owner disappeared' }
    $owner = Invoke-CimMethod -InputObject $p -MethodName GetOwnerSid
    if ($owner.ReturnValue -ne 0 -or $owner.Sid -ne $me) { throw 'Cache endpoint belongs to another principal' }
    $native = [Diagnostics.Process]::GetProcessById($p.ProcessId)
    try { $creationFiletime = $native.StartTime.ToUniversalTime().ToFileTimeUtc() } finally { $native.Dispose() }
    [pscustomobject]@{ pid=$p.ProcessId; path=$p.ExecutablePath; command=$p.CommandLine; creation_filetime=$creationFiletime; sid=$owner.Sid }
})
ConvertTo-Json -InputObject $rows -Compress
'''
    raw = subprocess.check_output(['powershell.exe', '-NoLogo', '-NoProfile', '-NonInteractive',
                                   '-WindowStyle', 'Hidden', '-Command', ps], text=True)
    servers = json.loads(raw)
    if len(servers) > 1:
        raise RuntimeError('Ambiguous declared cache endpoint')
    for server in servers:
        if normalized(server['path']) != normalized(wrapper):
            raise RuntimeError('Declared cache endpoint executable mismatch')
        if normalized(server['command'].strip().strip('"')) != normalized(wrapper):
            raise RuntimeError('Declared cache endpoint is not the bare shared server')
        print('[run-round] cache_server_identity ' + json.dumps(server), flush=True)
        normalize(server['pid'], wrapper, 'declared_shared_cache_server', expected_creation_filetime=server['creation_filetime'])
    if not servers:
        print('[run-round] cache_server absent; own normalized Cargo ancestry starts it naturally', flush=True)

command = sys.argv[1:]
if not command or command[0] != 'cargo':
    raise RuntimeError('Internal compilation launcher accepts Cargo only')
cargo_path = shutil.which(command[0])
if not cargo_path:
    raise RuntimeError('Cargo missing from declared host PATH')
child = subprocess.Popen(command)
try:
    normalize(child.pid, cargo_path, 'owned_cargo_inheritance_and_repair')
except Exception as error:
    completed = child.poll()
    print('[run-round] compiler_scheduling ' + json.dumps(dict(
        kind='owned_cargo_readback_unavailable', pid=child.pid,
        utc=datetime.datetime.now(datetime.timezone.utc).isoformat(),
        error=str(error), observed_priority=False, completed_exit=completed,
        resource_override=os.environ.get('MT168_RESOURCE_OVERRIDE') == '1',
        action='retain actual Cargo outcome; do not interrupt compilation')), flush=True)
    # A successful short-lived child may disappear before its readback. Neither
    # that race nor failed scheduling inspection authorizes stopping a build.
    # The launcher was independently normalized; missing child evidence remains
    # explicit and must be reconciled rather than invented or called PASS.
raise SystemExit(child.wait())
PY_COMPILER_PRIORITY
}

check_target_cap() {
  if [[ "$MODE" = candle-external || "$MODE" = binding-external || "$MODE" = swarm-event-ids ]]; then candle_config capacity; return; fi
  local bytes free_kib
  bytes="$(python - "$ARTIFACT_ROOT/WP-KERNEL-012" <<'PY_CAP'
import os, stat, sys
root = os.path.abspath(sys.argv[1])
if os.name == 'nt':
    slash = chr(92)
    prefix = slash * 2 + '?' + slash
    if not root.startswith(prefix):
        root = prefix + 'UNC' + slash + root[2:] if root.startswith(slash * 2) else prefix + root
def fail(exc):
    raise exc
total = 0
for directory, _, files in os.walk(root, followlinks=False, onerror=fail):
    for name in files:
        entry = os.lstat(os.path.join(directory, name))
        if stat.S_ISREG(entry.st_mode):
            total += entry.st_size
print(total)
PY_CAP
)" || bytes=""
  free_kib="$(df -Pk "$TARGET" | awk 'NR == 2 {print $4}')" || free_kib=""
  [[ "$bytes" =~ ^[0-9]+$ && "$free_kib" =~ ^[0-9]+$ ]] || {
    if [[ "$MT168_RESOURCE_OVERRIDE" = 1 ]]; then echo "[run-round] MT168 resource diagnostics unavailable; Operator resource override active"; return 0; fi
    echo "[run-round] FATAL: cannot measure WP size or free space"; exit 2;
  }
  echo "[run-round] WP bytes=$bytes cap=$WP_CAP_BYTES free_kib=$free_kib floor_kib=52428800"
  if [[ "$MT168_RESOURCE_OVERRIDE" = 1 ]]; then echo "[run-round] MT168 Operator resource override: inventory diagnostic only"; return 0; fi
  (( bytes <= WP_CAP_BYTES && free_kib >= 52428800 )) || {
    echo "[run-round] FATAL: WP cap or free-space floor exceeded"; exit 2;
  }
}

if [[ "$MODE" = candle-external || "$MODE" = binding-external || "$MODE" = swarm-event-ids ]]; then
  mkdir -p "$LANE"
  [[ ! -e "$LANE/export-current/.git" ]] || { echo "[candle] prior session pointer needs review"; exit 2; }
  [[ "$(git -C "$WORKTREE" branch --show-current)" = feat/WP-KERNEL-012 ]] || exit 2
fi
[ -d "$LANE" ] && [ -d "$TARGET" ] || { echo "[run-round] FATAL: assigned lane or warm target missing"; exit 2; }
[ -z "$(git -C "$WORKTREE" status --porcelain)" ] || { echo "[run-round] FATAL: builder worktree is dirty"; exit 2; }
REMOTE_SHA="$(git -C "$WORKTREE" ls-remote "$REMOTE" refs/heads/feat/WP-KERNEL-012 | cut -f1)"
if [[ "$MODE" = backend-opt-diag ]]; then
  git -C "$WORKTREE" merge-base --is-ancestor "$SHA" "$REMOTE_SHA" || { echo "[run-round] FATAL: diagnostic candidate is not an ancestor of the pushed branch tip ($REMOTE_SHA)"; exit 2; }
  [[ -f "$LANE/junit-$SHA-native.xml" ]] || { echo "[run-round] FATAL: backend-opt-diag requires the completed union round (dev reference) for $SHA"; exit 2; }
  [[ ! -e "$LANE/BACKEND-OPT-DIAG-${SHA:0:8}.started" ]] || { echo "[run-round] FATAL: backend-opt-diag already consumed for $SHA"; exit 2; }
else
  [ "$(git -C "$WORKTREE" rev-parse HEAD)" = "$SHA" ] || { echo "[run-round] FATAL: candidate is not builder HEAD"; exit 2; }
  [ "$REMOTE_SHA" = "$SHA" ] || { echo "[run-round] FATAL: candidate is not pushed branch tip ($REMOTE_SHA)"; exit 2; }
fi
# Owned-backend build profile (Operator decision WP012-OPERATOR-DEBUG-BACKEND-DEP-OPT-APPROVED-20261001, C2/C3):
# checked-in allow-list config next to this script, resolved at runtime, passed only to the backend build line.
BACKEND_PROFILE_TOML="$(dirname "$(readlink -f "$0")")/WPV-backend-profile.toml"
[ -f "$BACKEND_PROFILE_TOML" ] || { echo "[run-round] FATAL: backend profile config missing: $BACKEND_PROFILE_TOML"; exit 2; }
BACKEND_PROFILE_CONFIG="$(cygpath -m "$BACKEND_PROFILE_TOML")"
BACKEND_PROFILE_SHA256="$(sha256sum "$BACKEND_PROFILE_TOML" | cut -c1-64)"
echo "[run-round] backend_build_profile=dev+dep-opt2 config=$BACKEND_PROFILE_CONFIG sha256=$BACKEND_PROFILE_SHA256 decision=WP012-OPERATOR-DEBUG-BACKEND-DEP-OPT-APPROVED-20261001 jobs=1"
# Test builds use the same config (Operator decision WP012-OPERATOR-MT167-OPTIMIZE-TEST-DB-20261001). Proof is read
# from the verbose build log, not assumed: every allow-listed crate rustc compiled must carry -C opt-level=2 and
# handshake_core must not; in the core build every allow-listed crate must be compiled at O2 or Fresh (fingerprint
# unchanged since an O2 compile). Any violation is INVALID_CONFIG (exit 5, no verdicts from this round).
OPT_CRATES=(surrealdb:surrealdb surrealdb_core:surrealdb-core librocksdb_sys:surrealdb-librocksdb-sys rocksdb:surrealdb-rocksdb
  surrealdb_collections:surrealdb-collections surrealdb_types:surrealdb-types surrealdb_strand:surrealdb-strand surrealdb_protocol:surrealdb-protocol)
check_test_profile() {
  # $1 label  $2 verbose build log  $3 require-all (1 = every allow-listed crate must be present)
  local label="$1" log="$2" require_all="$3" entry crate pkg lines bad=0 compiled=0 fresh=0 absent=0
  for entry in "${OPT_CRATES[@]}"; do
    crate="${entry%%:*}"; pkg="${entry##*:}"
    lines="$(grep -E -- "--crate-name $crate .*--crate-type lib" "$log" || true)"
    if [[ -n "$lines" ]]; then
      if grep -q -- "-C opt-level=2" <<<"$lines"; then compiled=$((compiled+1)); echo "[run-round] test_profile_proof $label $crate compiled opt-level=2"
      else bad=1; echo "[run-round] test_profile_proof $label $crate compiled WITHOUT opt-level=2"; fi
    elif grep -Eq "^ *Fresh $pkg v" "$log"; then fresh=$((fresh+1)); echo "[run-round] test_profile_proof $label $crate fresh"
    else absent=$((absent+1)); echo "[run-round] test_profile_proof $label $crate absent"; [[ "$require_all" = 1 ]] && bad=1
    fi
  done
  if grep -E -- "--crate-name handshake_core " "$log" | grep -q -- "-C opt-level=2"; then bad=1; echo "[run-round] test_profile_proof $label handshake_core compiled WITH opt-level=2"; fi
  echo "[run-round] test_profile_proof $label compiled_o2=$compiled fresh=$fresh absent=$absent bad=$bad log=$log"
  [[ "$bad" = 0 ]] || { echo "[run-round] INVALID_CONFIG test profile proof failed ($label)"; exit 5; }
}
check_target_cap

mkdir -p "$LANE/logs" "$LANE/tmp" "$LANE/runtime" "$LANE/workspace"
if [[ -n "$ROUND_OUTPUT_SUFFIX" ]]; then
  for output in "$LANE"/logs/*"$SHA$OUT_SUFFIX".log "$LANE"/junit-"$SHA"*"$OUT_SUFFIX".xml; do
    [[ ! -e "$output" ]] || { echo "[run-round] FATAL: prior round output exists: $output"; exit 2; }
  done
fi

# 1. Stable round source path ([VPX-011], Operator 2026-10-01 "WP-012 scripts now"; CX-VAL-007):
#    one fixed per-owner export-current, refreshed in place to the frozen candidate (changed files only,
#    current mtimes, removed files deleted, round outputs cleared, every file verified against the
#    candidate archive, identity written last; full replace when the identity is missing/partial/mismatched).
#    A per-candidate path (export-<sha>) changes Cargo's hash for the sibling path crates and cold-rebuilds
#    every dependent; the identity record, not the path, now carries candidate provenance.
# shellcheck source=/dev/null
source "$(dirname "$(readlink -f "$0")")/WPV-export-refresh.sh"
META_HELPER="$(dirname "$(readlink -f "$0")")/WPV-export-metadata.py"
META_LOG_ROOT="$LANE/logs"
META_IDENT="$EXPORT_ROOT/export-current.identity"
META_PREVIOUS="none"
META_MODE="full"
if [ -f "$META_IDENT" ]; then
  META_RECORDED_PREVIOUS="$(sed -n 's/^candidate_sha=//p' "$META_IDENT")"
  if [[ "$META_RECORDED_PREVIOUS" =~ ^[0-9a-f]{40}$ ]] && grep -q '^state=complete$' "$META_IDENT" \
    && git -C "$WORKTREE" cat-file -e "$META_RECORDED_PREVIOUS^{commit}" 2>/dev/null; then
    META_PREVIOUS="$META_RECORDED_PREVIOUS"
    [ -d "$EXPORT_ROOT/export-current" ] && META_MODE="incremental"
  fi
fi
META_INSTANCE="$(python -c 'import uuid; print(uuid.uuid4().hex)')"
META_STEM="$META_LOG_ROOT/export-current-metadata-$SHA-$META_MODE-$META_INSTANCE"
META_BEFORE="$META_STEM-before.json"
META_AFTER="$META_STEM-after.json"
META_COMPARE="$META_STEM-compare.json"
python "$META_HELPER" snapshot --worktree "$WORKTREE" --sha "$META_PREVIOUS" \
  --export "$EXPORT_ROOT/export-current" --output "$META_BEFORE" --instance "$META_INSTANCE" \
  || { echo "[run-round] FATAL: pre-refresh metadata snapshot failed"; exit 2; }
REFRESH_RC=0
wpv_refresh_export_current "$SHA" "$WORKTREE" "$EXPORT_ROOT" "[run-round]" || REFRESH_RC=$?
python "$META_HELPER" snapshot --worktree "$WORKTREE" --sha "$SHA" \
  --export "$EXPORT_ROOT/export-current" --output "$META_AFTER" --instance "$META_INSTANCE" \
  || { echo "[run-round] FATAL: post-refresh metadata snapshot failed"; exit 2; }
META_COMPARE_RC=0
python "$META_HELPER" compare --worktree "$WORKTREE" --candidate "$SHA" --previous "$META_PREVIOUS" \
  --mode "$META_MODE" --before "$META_BEFORE" --after "$META_AFTER" --output "$META_COMPARE" \
  || META_COMPARE_RC=$?
echo "[run-round] metadata artifacts before=$META_BEFORE sha256=$(sha256sum "$META_BEFORE" | cut -d' ' -f1) after=$META_AFTER sha256=$(sha256sum "$META_AFTER" | cut -d' ' -f1) compare=$META_COMPARE sha256=$(sha256sum "$META_COMPARE" | cut -d' ' -f1)"
if [ "$REFRESH_RC" -ne 0 ] || [ "$META_COMPARE_RC" -ne 0 ]; then
  echo "[run-round] FATAL: export refresh or source metadata guard failed; Cargo not started"
  exit 2
fi
EXPORT="$WPV_EXPORT"
echo "[run-round] verdict binding: export identity sha256=$WPV_EXPORT_IDENTITY_SHA256 refresh_mode=$WPV_EXPORT_MODE HANDSHAKE_PROOF_SOURCE_SHA=$SHA"
check_target_cap

# 3. Complete env set (statically derived from tests/backend_proof_support/mod.rs
#    env::var reads + queue-proof-commands.txt; see 00-lane.txt note dated
#    2026-09-24 for the source trace of each var).
OWNER_ROOT="$LANE"                              # <artifact-root>/WP-KERNEL-012/MT-109/wpv-c3x
export CARGO_TARGET_DIR="$TARGET"
export TMP="$LANE/tmp"; export TEMP="$TMP"; export TMPDIR="$TMP"
export CARGO_PROFILE_DEV_DEBUG=line-tables-only
export CARGO_PROFILE_TEST_DEBUG=line-tables-only
export CARGO_INCREMENTAL=0
export HANDSHAKE_PROOF_SOURCE_SHA="$SHA"
export HANDSHAKE_ARTIFACTS_ROOT="$ARTIFACT_ROOT"
if [[ "$MODE" = binding-external || "$MODE" = swarm-event-ids ]]; then
  export CARGO_BUILD_JOBS CARGO_NET_OFFLINE=true TMP="$BUILD_TEMP" TEMP="$BUILD_TEMP" TMPDIR="$BUILD_TEMP"
  export RUSTUP_TOOLCHAIN=1.97.1 AWS_LC_SYS_PREBUILT_NASM="${AWS_LC_SYS_PREBUILT_NASM-1}"
  SETTINGS="$(candle_config prepare "$META_INSTANCE")"
  eval "$SETTINGS"
  BINDING_LOG="$LANE/logs/$META_INSTANCE"
  # One producer for each disjoint lib. Listing and running tests below reuse these exact binaries.
  for variant in $BINDING_SELECTED; do
    check_target_cap
    candle_config producer "$META_INSTANCE" "$variant"
    rc=0
    project="$LANE/harness-2"
    package="wp012-binding-$variant"
    if [[ "$MODE" = swarm-event-ids ]]; then
      project="$LANE/harness"
      package=handshake_swarm_event_ids
    fi
    ( cd "$project" && compile_cargo cargo nextest list --list-type binaries-only --message-format json \
        --locked --offline --lib -p "$package" \
        --config-file "$BINDING_LOG/$variant.toml" ) \
        > "$BINDING_LOG/$variant.json" 2> "$BINDING_LOG/$variant.log" || rc=$?
    if [[ "$rc" = 0 ]]; then
      candle_config freeze "$META_INSTANCE" "$variant" || rc=4
    fi
    printf '%s\n' "$rc" > "$BINDING_LOG/$variant.rc"
    if [[ "$rc" != 0 ]]; then tail -c 4096 "$BINDING_LOG/$variant.log"; fi
  done
  check_target_cap
  candle_config compare "$META_INSTANCE"
  wpv_export_verify "$SHA" "$WORKTREE" "$EXPORT" || exit 4
  [[ "$(sha256sum "$META_IDENT" | cut -d' ' -f1)" = "$WPV_EXPORT_IDENTITY_SHA256" ]] || exit 4
  candle_config finish "$META_INSTANCE"
  exit 0
fi
# HANDSHAKE_ARTIFACTS_ROOT alone resolves to a 2-component path
# (Handshake_Artifacts/wp-kernel-012) which FAILS canonical_handshake_artifact_boundary
# in tests/backend_proof_support/mod.rs (requires ["wp-kernel-012"],
# ["handshake-test","wp-kernel-012"], or a WP-KERNEL-012/MT-<id>/owner 3+ level
# shape). Keep the root inside the assigned owner. The native proof helper
# appends wp-kernel-012; shortening evidence to e makes the observed run52
# 261-character RocksDB path 254 characters.
export HANDSHAKE_TEST_ARTIFACTS_ROOT="$LANE/e"
mkdir -p "$HANDSHAKE_TEST_ARTIFACTS_ROOT"
export HANDSHAKE_TEST_STAGE_BINDING_ROOT="$OWNER_ROOT/stage-binding"
mkdir -p "$HANDSHAKE_TEST_STAGE_BINDING_ROOT"
# HSK_TEST_BACKEND_TARGET_ROOT must be a strict descendant of HANDSHAKE_ARTIFACTS_ROOT
# (canonical_handshake_artifact_boundary, backend_proof_support/mod.rs:861) - it
# cannot live under $TARGET (C:) while HANDSHAKE_ARTIFACTS_ROOT is D:. run51
# (2026-09-24) failed 31 native tests on exactly this mismatch (mod.rs:814).
# Build the backend binary directly into its final D:-side location so no
# separate copy step is needed.
export HSK_TEST_BACKEND_TARGET_ROOT="$TARGET"
export HSK_TEST_BACKEND_BIN="$HSK_TEST_BACKEND_TARGET_ROOT/debug/handshake_core.exe"
export HANDSHAKE_TEST_SURREAL_SYNC=never
export SURREAL_DATASTORE_SYNC=never
export HANDSHAKE_SURREAL_TEST_STORE_ROOT="$LANE/runtime"
# GPU selection is explicit in the machine-local profile; selected MT-170 proof uses headless egui/AccessKit.
if [[ "$MODE" != candle-external ]]; then
  export HANDSHAKE_GPU_SCREENSHOT="${HANDSHAKE_GPU_SCREENSHOT:?host profile must select screenshot mode}"
fi
# atelier_surreal_support/mod.rs:39 requires an isolated HANDSHAKE_WORKSPACE_ROOT
# ("native artifact fixtures require an isolated HANDSHAKE_WORKSPACE_ROOT");
# run50 (2026-09-24) failed 3 atelier_stealth_window_tests without this set.
export HANDSHAKE_WORKSPACE_ROOT="$OWNER_ROOT/workspace-root"
mkdir -p "$HANDSHAKE_WORKSPACE_ROOT"

# Resolve the selected targets before any unrelated fixture setup.
CORE_TESTS=(); NATIVE_TESTS=()
if [[ -z "$MODE" || "$MODE" = targeted ]]; then
  EARLY_SELECTION="$SCRIPT_DIR/WPV-round-selection.sh"
  [[ "$MODE" = targeted ]] && EARLY_SELECTION="$SCRIPT_DIR/WPV-round-selection-targeted.sh"
  source "$EARLY_SELECTION"
  [[ "${ROUND_SELECTION_SHA:-}" = "$SHA" ]] || { echo "[run-round] FATAL: selection candidate mismatch"; exit 2; }
  [[ "${ROUND_SELECTION_OUTPUT_SUFFIX:-}" = "$ROUND_OUTPUT_SUFFIX" ]] || { echo "[run-round] FATAL: selection output suffix mismatch"; exit 2; }
fi
if [[ "$MODE" = candle-external || " ${CORE_TESTS[*]} " == *" model_session_scheduler_tests "* ]]; then
# MT-165 disposable session-worktree repo (Operator decision WP012-MT165-DISPOSABLE-GIT-REPO-20260930).
# Session-worktree code runs `git -C <repo> worktree add|remove` where <repo> is fixed at compile time:
# CARGO_MANIFEST_DIR/../../.. (workflows.rs repo_root_from_manifest_dir; api/jobs.rs and
# model_session_scheduler_tests.rs guards) = this export root, which is not a git checkout. Make the
# export a throwaway repo whose git dir lives under the WP artifact root (the export only gets a .git
# pointer file), HEAD = the exact candidate fetched read-only from the builder worktree (no branch, no
# push, nothing ever merged back). HANDSHAKE_SESSION_WORKTREE_ROOT (workspace_safety.rs
# session_worktree_path) points session worktrees into the lane; model_session_scheduler_tests
# overrides it with $TMP/hsk-session-worktrees-model-session-scheduler-<pid>, also in the lane.
# On every exit (success, failure, TERM/INT) the trap records `git worktree list`; with no leftover
# session worktree it moves the git dir, the pointer file and the session root to the Recycle Bin
# (WPV-recycle.ps1, shell API, silent). Leftovers are kept and logged for the MT-165 verdict.
# A force-killed script (TerminateProcess) cannot run the trap; the validator then cleans by hand.
SESSION_GIT_DIR="$LANE/sg/${SHA:0:8}.git"
export HANDSHAKE_SESSION_WORKTREE_ROOT="$LANE/sg/${SHA:0:8}-wt"
SESSION_GIT_LOG="$LANE/logs/session-git-$SHA$OUT_SUFFIX.log"
if [[ "$MODE" = candle-external ]]; then
  STEM="$LANE/logs/candle-$SHA-$META_INSTANCE"
  SESSION_GIT_LOG="$STEM-session.log"
fi
RECYCLE_HELPER="$(dirname "$(readlink -f "$0")")/WPV-recycle.ps1"
[ -f "$RECYCLE_HELPER" ] || { echo "[run-round] FATAL: recycle helper missing: $RECYCLE_HELPER"; exit 2; }
[[ "$SESSION_GIT_DIR" == "$HANDSHAKE_ARTIFACTS_ROOT/WP-KERNEL-012/"* ]] || { echo "[run-round] FATAL: session git dir outside WP artifact root"; exit 2; }
[ ! -e "$EXPORT/.git" ] || { echo "[run-round] FATAL: export already holds .git (prior session repo preserved for review): $EXPORT/.git"; exit 2; }
[ ! -e "$SESSION_GIT_DIR" ] && [ ! -e "$HANDSHAKE_SESSION_WORKTREE_ROOT" ] \
  || { echo "[run-round] FATAL: prior session git dir or root preserved for review under $LANE/sg"; exit 2; }
mkdir -p "$LANE/sg"
SESSION_GIT_MARKER="$LANE/tmp/session-git-start-$SHA$OUT_SUFFIX"
touch "$SESSION_GIT_MARKER"
session_git_cleanup() {
  local rc=$?
  trap - EXIT
  set +e
  {
    echo "cleanup_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ) script_exit=$rc"
    echo "--- git worktree list --porcelain (export repo)"
    git -C "$EXPORT" worktree list --porcelain
    echo "--- session root entries: $HANDSHAKE_SESSION_WORKTREE_ROOT"
    [ -d "$HANDSHAKE_SESSION_WORKTREE_ROOT" ] && ls -A "$HANDSHAKE_SESSION_WORKTREE_ROOT"
    echo "--- scheduler roots created this round under $TMP"
    find "$TMP" -maxdepth 1 -name 'hsk-session-worktrees-model-session-scheduler-*' -newer "$SESSION_GIT_MARKER"
  } >> "$SESSION_GIT_LOG" 2>&1
  local registered leftover_dirs scheduler_roots
  registered="$(git -C "$EXPORT" worktree list --porcelain 2>/dev/null | grep -c '^worktree ')"
  leftover_dirs=0; [ -d "$HANDSHAKE_SESSION_WORKTREE_ROOT" ] && leftover_dirs="$(ls -A "$HANDSHAKE_SESSION_WORKTREE_ROOT" | wc -l)"
  scheduler_roots="$(find "$TMP" -maxdepth 1 -name 'hsk-session-worktrees-model-session-scheduler-*' -newer "$SESSION_GIT_MARKER" | wc -l)"
  if [[ "$registered" == 1 && "$leftover_dirs" == 0 && "$scheduler_roots" == 0 ]]; then
    for p in "$SESSION_GIT_DIR" "$EXPORT/.git" "$HANDSHAKE_SESSION_WORKTREE_ROOT"; do
      [ -e "$p" ] || continue
      case "$p" in "$EXPORT/.git") root="$EXPORT" ;; *) root="$HANDSHAKE_ARTIFACTS_ROOT/WP-KERNEL-012" ;; esac
      pwsh -NoProfile -NonInteractive -File "$RECYCLE_HELPER" -Path "$p" -AllowedRoot "$root" >> "$SESSION_GIT_LOG" 2>&1 \
        || echo "SESSION_GIT_RECYCLE_FAILED $p" >> "$SESSION_GIT_LOG"
    done
    if [[ -e "$SESSION_GIT_DIR" || -e "$EXPORT/.git" || -e "$HANDSHAKE_SESSION_WORKTREE_ROOT" ]]; then
      echo "[run-round] SESSION_GIT_RECYCLE_FAILED log $SESSION_GIT_LOG"
      [[ "$MODE" != candle-external ]] || rc=4
    else
      echo "[run-round] SESSION_GIT_REMOVED (recycle bin); log $SESSION_GIT_LOG"
    fi
  else
    echo "SESSION_GIT_LEFTOVERS registered_worktrees=$registered session_root_entries=$leftover_dirs scheduler_roots=$scheduler_roots" >> "$SESSION_GIT_LOG"
    echo "[run-round] SESSION_GIT_LEFTOVERS kept for MT-165 review; log $SESSION_GIT_LOG"
    [[ "$MODE" != candle-external ]] || rc=4
  fi
  if [[ "$MODE" = candle-external && "${CANDLE_RECONCILE:-0}" = 1 && "$rc" != 4 ]]; then
    candle_config finish "$STEM" "$PHASE" "$BUILD_RC" || rc=4
  fi
  exit "$rc"
}
trap session_git_cleanup EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
git init -q --separate-git-dir="$SESSION_GIT_DIR" "$EXPORT"
git -C "$EXPORT" -c core.longpaths=true fetch -q --depth=1 --no-tags \
  --upload-pack="git -c uploadpack.allowAnySHA1InWant=true upload-pack" "$WORKTREE" "$SHA"
git -C "$EXPORT" update-ref --no-deref HEAD "$SHA"
[ "$(git -C "$EXPORT" rev-parse HEAD)" = "$SHA" ] || { echo "[run-round] FATAL: session repo HEAD is not the candidate"; exit 2; }
echo "[run-round] session git repo $SESSION_GIT_DIR HEAD=$SHA; HANDSHAKE_SESSION_WORKTREE_ROOT=$HANDSHAKE_SESSION_WORKTREE_ROOT" | tee -a "$SESSION_GIT_LOG"
fi

if [[ "$MODE" = candle-external ]]; then
  # The existing MT-165 detached Git pointer supplies build.rs with a real
  # candidate index. No files are checked out over the verified archive.
  git -C "$EXPORT" read-tree "$SHA"
  [[ "$(git -C "$EXPORT" write-tree)" = "$(git -C "$WORKTREE" rev-parse "$SHA^{tree}")" ]] || exit 4
  export CARGO_BUILD_JOBS CARGO_NET_OFFLINE=true TMP="$BUILD_TEMP" TEMP="$BUILD_TEMP" TMPDIR="$BUILD_TEMP"
  export RUSTUP_TOOLCHAIN=1.97.1 AWS_LC_SYS_PREBUILT_NASM="${AWS_LC_SYS_PREBUILT_NASM-1}"
  SETTINGS="$(candle_config prepare "$STEM")"
  eval "$SETTINGS"
  read -ra BINS <<< "$CANDLE_BINS"
  COMMON=(--locked --offline --config "$BACKEND_PROFILE_CONFIG" --features app-runtime,surreal-test-support,test-utils)
  ARGS=()
  for bin in "${BINS[@]}"; do ARGS+=(--test "$bin"); done
  check_target_cap
  BUILD_RC=0
  ( cd "$LANE/harness" && compile_cargo cargo build --profile test --keep-going -v \
      --message-format json-render-diagnostics "${COMMON[@]}" "${ARGS[@]}" ) \
      > "$STEM-build.jsonl" 2> "$STEM-build.log" || BUILD_RC=$?
  [[ "$BUILD_RC" = 0 ]] || tail -60 "$STEM-build.log"
  SETTINGS="$(candle_config compiled "$STEM")"
  eval "$SETTINGS"
  PHASE=build
  INVALID=0
  if [[ -n "$READY_BINS" ]]; then
    ( check_test_profile candle "$STEM-build.log" 1 ) || INVALID=1
    read -ra BINS <<< "$READY_BINS"
    ARGS=()
    for bin in "${BINS[@]}"; do ARGS+=(--test "$bin"); done
    ( cd "$LANE/harness" && compile_cargo cargo nextest list --list-type binaries-only --message-format json \
      --config-file "$SCRIPT_DIR/WPV-nextest-core.toml" "${COMMON[@]}" "${ARGS[@]}" ) \
      > "$STEM-nextest.json" 2> "$STEM-list.log" || { tail -60 "$STEM-list.log"; exit 4; }
    candle_config list "$STEM"
    export TMP="$LANE/tmp" TEMP="$LANE/tmp" TMPDIR="$LANE/tmp" RUST_MIN_STACK=10485760
    touch "$STEM.marker"
    PHASE=0
    ( cd "$LANE/harness" && cargo nextest run --no-fail-fast --config-file "$SCRIPT_DIR/WPV-nextest-core.toml" \
      --cargo-metadata "$STEM-cargo.json" --binaries-metadata "$STEM-nextest.json" -E "$CANDLE_FILTER" ) \
      2>&1 | tee "$STEM-run.log" || PHASE=$?
  fi
  wpv_export_verify "$SHA" "$WORKTREE" "$EXPORT" || INVALID=1
  [[ "$(git -C "$EXPORT" rev-parse HEAD)" = "$SHA" && "$(git -C "$EXPORT" write-tree)" = "$(git -C "$WORKTREE" rev-parse "$SHA^{tree}")" ]] || INVALID=1
  [[ "$INVALID" = 0 ]] && CANDLE_RECONCILE=1
  echo "[candle] evidence=$STEM build=$BUILD_RC nextest=$PHASE invalid=$INVALID independent equivalence required"
  [[ "$INVALID" = 0 ]] || exit 4
  [[ "$BUILD_RC" = 0 ]] || exit "$BUILD_RC"
  [[ "$READY_BINS" = "$CANDLE_BINS" ]] || exit 4
  exit "$PHASE"
fi

# 2. Build core union (--no-run), native union (--no-run), and the backend
#    binary, one cargo invocation per crate, no timeout wrapper.
CORE_TESTS=(
  knowledge_documents_api_tests knowledge_fail_closed_tests loom_atomic_receipt_tests
  loom_block_collection_views_tests wp_kernel_012_native_editor_routes_tests
  loom_daily_journal_tests loom_transclusion_tests loom_media_tiers_tests
  project_wiki_drift_tests mt154_non_loom_route_authority_tests
  knowledge_crdt_bridge_api_tests knowledge_ingestion_api_tests
  knowledge_memory_api_tests knowledge_retrieval_debug_api_tests
  atelier_stealth_window_tests atelier_loom_projection_api_tests
  calendar_storage_tests mt155_product_screenshot_capture_route_auth_tests
  kernel_product_screenshot_capture_tests mt157_debug_breakpoints_authority_tests
  micro_task_executor_tests mt151_early_lock_release_race_tests
  model_session_scheduler_tests
)
# MT-127 is BLOCKED on its separately governed end-of-WP sweep/build/interactive
# proofs. Select only the other READY MTs' named targets. Native --lib is
# required in full by MT-143 PC-143-07; core --lib is filtered below.
NATIVE_TESTS=(
  test_app_host_mount test_app_host_mount_secondary test_author_id_budget
  test_block_collection_view test_calendar_interop test_canvas_board
  test_canvas_board_argus test_ckc_embed test_code_nav_client
  test_code_note_cross_ref test_completion_hover_accesskit
  test_context_menu test_context_menu_surfaces test_e7_knowledge_accesskit
  test_e7_knowledge_accesskit_argus test_e7_swarm_edit_proof
  test_editor_body_context_menu test_event_emitter test_fems_interop_proofs
  test_find_in_files test_flight_recorder_authz
  test_interconnect_ckc_to_note test_interconnect_loom_backlink_search
  test_interconnect_note_code_crossref test_interconnect_shared_undo_ledger
  test_locus_interop test_loom_address test_lsp_client test_manual_content
  test_mcp_snapshot_viewport test_memory_proposal test_memory_proposal_argus
  test_mt116_chip_pill_containment test_navigation_bus
  test_other_pillar_interop_proofs test_quick_switcher
  test_runtime_chat_pane test_stage_interop test_tags_panel
  test_tags_panel_argus test_theme
)
NATIVE_LIB=1
# Named-test round selection (Operator 2026-09-30: run only the named proof tests of the MTs the round
# judges, CX-EXEC-014; reuse passed results under CX-VAL-002). WPV-round-selection.sh is generated per
# candidate and committed with its WPV-round-selection.json manifest; it overrides CORE_TESTS,
# NATIVE_TESTS, NATIVE_LIB, CORE_FILTER, NATIVE_FILTER and EXTRACTED_CRATES. Mode full requires it.
SELECTION_FILE="$(dirname "$(readlink -f "$0")")/WPV-round-selection.sh"
[[ "$MODE" = targeted ]] && SELECTION_FILE="$(dirname "$(readlink -f "$0")")/WPV-round-selection-targeted.sh"
if [[ -z "$MODE" || "$MODE" = targeted ]]; then
  [ -f "$SELECTION_FILE" ] || { echo "[run-round] FATAL: round selection missing: $SELECTION_FILE"; exit 2; }
  # shellcheck source=/dev/null
  source "$SELECTION_FILE"
  [ "${ROUND_SELECTION_SHA:-}" = "$SHA" ] || { echo "[run-round] FATAL: round selection is for ${ROUND_SELECTION_SHA:-none}, not $SHA"; exit 2; }
  [ "${ROUND_SELECTION_MODE:-full}" = "${MODE:-full}" ] || { echo "[run-round] FATAL: selection mode ${ROUND_SELECTION_MODE:-full} != run mode ${MODE:-full}"; exit 2; }
  echo "[run-round] round selection: core ${#CORE_TESTS[@]} targets + lib, native ${#NATIVE_TESTS[@]} targets lib=$NATIVE_LIB"
fi
# A targeted selection may set CORE_SKIP=1 (native-only phase after a passing core phase; orchestrator cadence 2026-10-02).
CORE_SKIP="${CORE_SKIP:-0}"
CORE_CHECK_LIB="${CORE_CHECK_LIB:-0}"
[[ "$CORE_CHECK_LIB" = 0 || "$CORE_CHECK_LIB" = 1 ]] || { echo "[run-round] FATAL: CORE_CHECK_LIB must be 0 or 1"; exit 2; }
[[ "$CORE_CHECK_LIB" != 1 || "$CORE_SKIP" != 1 ]] || { echo "[run-round] FATAL: CORE_CHECK_LIB requires the enabled core phase"; exit 2; }
[[ "$CORE_SKIP" = 1 && "$MODE" != targeted && "$MODE" != backend-opt-diag ]] && { echo "[run-round] FATAL: CORE_SKIP only allowed in targeted mode"; exit 2; }
NATIVE_JUNIT_NAME="junit-$SHA-native$OUT_SUFFIX.xml"
if [[ "$MODE" = backend-opt-diag ]]; then
  CORE_SKIP=1
  EXTRACTED_CRATES=()
  NATIVE_TESTS=(test_block_collection_view test_tags_panel)
  NATIVE_LIB=0
  NATIVE_FILTER='(binary(=test_block_collection_view) & test(=block_collection_views_live_surrealdb_self_seed_full_round_trip)) | (binary(=test_tags_panel) & test(=tags_tag_hub_live_surrealdb_self_seeds_mounted_round_trip))'
  NATIVE_JUNIT_NAME="junit-$SHA-native-backend-opt-diag.xml"
  echo "[run-round] backend-opt-diag selection: native ${NATIVE_TESTS[*]} filter $NATIVE_FILTER"
fi
NATIVE_TARGET_ARGS=(); [[ "$NATIVE_LIB" = 1 ]] && NATIVE_TARGET_ARGS=(--lib)
for t in "${NATIVE_TESTS[@]}"; do NATIVE_TARGET_ARGS+=(--test "$t"); done

core_test_args=(); [[ "${CORE_LIB:-1}" = 1 ]] && core_test_args+=(--lib)
for t in "${CORE_TESTS[@]}"; do core_test_args+=(--test "$t"); done
CORE_JUNIT_NAME="junit-$SHA-core$OUT_SUFFIX.xml"
if [[ "$MODE" = mt164-capture ]]; then
  CAPTURE_MARKER="$LANE/MT164-CAPTURE-${SHA:0:8}.started"
  [[ ! -e "$CAPTURE_MARKER" ]] || { echo "[run-round] FATAL: mt164 capture already consumed for $SHA"; exit 2; }
  [[ -f "$LANE/junit-$SHA-core.xml" ]] || { echo "[run-round] FATAL: capture requires the completed union round for $SHA"; exit 2; }
  core_test_args=()
  EXTRACTED_CRATES=()
  CORE_JUNIT_NAME="junit-$SHA-core-mt164-capture.xml"
fi
[[ -n "$MODE" || -n "${ROUND_SELECTION_SHA:-}" ]] || EXTRACTED_CRATES=(handshake_document handshake_storage_support)
[[ "$MODE" = core-only ]] && EXTRACTED_CRATES=(handshake_document handshake_storage_support)
[[ "$MODE" = mt164-capture || "$MODE" = backend-opt-diag ]] && EXTRACTED_CRATES=()

BUILD_START_MARKER="$LANE/tmp/build-start-$SHA"
touch "$BUILD_START_MARKER"
if [[ "$CORE_SKIP" != 1 ]]; then
if [[ "$CORE_CHECK_LIB" = 1 ]]; then
CORE_CHECK_LOG="$LANE/logs/core-check-lib-$SHA$OUT_SUFFIX.log"
echo "[run-round] core_check_lib config_sha256=$BACKEND_PROFILE_SHA256 log=$CORE_CHECK_LOG"
( cd "$EXPORT/src/backend/handshake_core" && \
  compile_cargo cargo check --locked -j 1 --lib --config "$BACKEND_PROFILE_CONFIG" --features app-runtime,surreal-test-support,test-utils ) 2>&1 | tee "$CORE_CHECK_LOG"
check_target_cap
fi
echo "[run-round] building core union"
# -j 1: handshake_core lib and lib-test compiled in parallel hit rustc-LLVM out of memory on 1f4e0f69
# (2026-09-30, host shared with foreign builds); build them one at a time.
CORE_BUILD_LOG="$LANE/logs/core-build-v-$SHA$OUT_SUFFIX.log"
echo "[run-round] build_profile line=core-test config_sha256=$BACKEND_PROFILE_SHA256 (dev/test + 8-crate opt-level 2) log=$CORE_BUILD_LOG"
( cd "$EXPORT/src/backend/handshake_core" && \
  compile_cargo cargo test --locked -j 1 --no-run -v --config "$BACKEND_PROFILE_CONFIG" --features app-runtime,surreal-test-support,test-utils "${core_test_args[@]}" ) 2>&1 | tee "$CORE_BUILD_LOG"
check_test_profile core "$CORE_BUILD_LOG" 1
check_target_cap
fi

if [[ "$NATIVE_SKIP" != 1 ]]; then
echo "[run-round] building native union"
NATIVE_BUILD_LOG="$LANE/logs/native-build-$SHA$OUT_SUFFIX.log"
echo "[run-round] build_profile line=native-test config_sha256=$BACKEND_PROFILE_SHA256 (inert: handshake_native graph has no surrealdb crate) log=$NATIVE_BUILD_LOG"
( cd "$EXPORT/src/frontend/handshake_native" && \
  compile_cargo cargo test --locked -j 1 --no-run --config "$BACKEND_PROFILE_CONFIG" --features integration,integration_tests,wgpu_screenshots "${NATIVE_TARGET_ARGS[@]}" ) 2>&1 | tee "$NATIVE_BUILD_LOG"
if grep -Eq '^ *Compiling (surrealdb|surrealdb-[a-z-]+) v' "$NATIVE_BUILD_LOG"; then
  echo "[run-round] INVALID_CONFIG native build compiled an allow-listed surrealdb crate (expected inert)"; exit 5
fi
echo "[run-round] test_profile_proof native inert (no allow-listed crate compiled)"
check_target_cap
fi

for crate in "${EXTRACTED_CRATES[@]}"; do
  echo "[run-round] building extracted $crate unit target"
  EXTRACTED_BUILD_LOG="$LANE/logs/extracted-build-v-$crate-$SHA$OUT_SUFFIX.log"
  echo "[run-round] build_profile line=extracted-test:$crate config_sha256=$BACKEND_PROFILE_SHA256 log=$EXTRACTED_BUILD_LOG"
  ( cd "$EXPORT/src/backend/$crate" && \
    compile_cargo cargo test --locked -j 1 --no-run -v --config "$BACKEND_PROFILE_CONFIG" --lib --features surreal-test-support ) 2>&1 | tee "$EXTRACTED_BUILD_LOG"
  check_test_profile "extracted:$crate" "$EXTRACTED_BUILD_LOG" 0
  check_target_cap
done

if [[ "$NATIVE_SKIP" != 1 ]]; then
echo "[run-round] building backend binary for HSK_TEST_BACKEND_BIN"
echo "[run-round] build_profile line=backend config_sha256=$BACKEND_PROFILE_SHA256 (dev + 8-crate opt-level 2, -j 1)"
( cd "$EXPORT/src/backend/handshake_core" && \
  compile_cargo cargo build --locked -j 1 --config "$BACKEND_PROFILE_CONFIG" --target-dir "$HSK_TEST_BACKEND_TARGET_ROOT" --bin handshake_core --features app-runtime,surreal-test-support,test-utils )
check_target_cap
[ -f "$HSK_TEST_BACKEND_BIN" ] || { echo "[run-round] FATAL: backend bin not found at $HSK_TEST_BACKEND_BIN"; exit 3; }

if [[ "$MODE" = backend-opt-diag ]]; then
  echo "[run-round] backend-opt-diag: native nextest MT-008 preflight skipped (would build unselected binaries)"
elif [[ " ${NATIVE_TESTS[*]} " == *" test_code_nav_client "* || " ${NATIVE_TESTS[*]} " == *" test_completion_hover_accesskit "* ]]; then
# Validate the changed native config against the just-built union binaries
# before any test executes. This is the same candidate/build, not a separate
# per-MT build or proof run.
echo "[run-round] native nextest selection/config preflight"
( cd "$EXPORT/src/frontend/handshake_native" && \
  "$NEXTEST" nextest list --locked --config "$BACKEND_PROFILE_CONFIG" --config-file "$LANE/nextest.toml" \
    --features integration,integration_tests,wgpu_screenshots \
    --test test_code_nav_client --test test_completion_hover_accesskit \
    > "$LANE/logs/native-nextest-list-$SHA$OUT_SUFFIX.log" )
( cd "$EXPORT/src/frontend/handshake_native" && \
  "$NEXTEST" nextest show-config --config "$BACKEND_PROFILE_CONFIG" --config-file "$LANE/nextest.toml" \
    test-groups --no-pager --groups owned-backend \
    --features integration,integration_tests,wgpu_screenshots \
    --test test_code_nav_client --test test_completion_hover_accesskit \
    > "$LANE/logs/native-nextest-groups-$SHA$OUT_SUFFIX.log" )
grep -q 'test_code_nav_client' "$LANE/logs/native-nextest-groups-$SHA$OUT_SUFFIX.log" \
  || { echo "[run-round] FATAL: MT-008 code-nav absent from owned-backend group"; exit 3; }
grep -q 'test_completion_hover_accesskit' "$LANE/logs/native-nextest-groups-$SHA$OUT_SUFFIX.log" \
  || { echo "[run-round] FATAL: MT-008 completion/hover absent from owned-backend group"; exit 3; }
echo "[run-round] native nextest MT-008 owned-backend group verified"
fi
fi

# HBR-COMPART-002 / [VPX-011]: per-round rebuild accounting. Only the changed crates and their dependents
# should compile; more is a rule defect to report.
COMPILED_CRATES="$(find "$TARGET/debug/deps" -maxdepth 1 \( -name '*.rlib' -o -name '*.rmeta' \) -newer "$BUILD_START_MARKER" -printf '%f\n' 2>/dev/null | sed -E 's/^lib//; s/-[0-9a-f]{16}\..*$//' | sort -u || true)"
RELINKED_BINS="$(find "$TARGET/debug/deps" -maxdepth 1 -name '*.exe' -newer "$BUILD_START_MARKER" 2>/dev/null | wc -l || true)"
BACKEND_RELINKED=0; [ -f "$HSK_TEST_BACKEND_BIN" ] && [ "$HSK_TEST_BACKEND_BIN" -nt "$BUILD_START_MARKER" ] && BACKEND_RELINKED=1
echo "[run-round] rebuild accounting: compiled_crates=$(printf '%s\n' "$COMPILED_CRATES" | grep -c .) relinked_test_binaries=$RELINKED_BINS backend_bin_relinked=$BACKEND_RELINKED refresh_mode=$WPV_EXPORT_MODE"
echo "[run-round] compiled crate names: $(printf '%s ' $COMPILED_CRATES)"

# 4. nextest run: core and native; the separately governed ignored proofs for
#    BLOCKED MT-068/098/140 await their bounded supervisors, not this round.
#    excluding the duplicated failure_diagnostic_tests module from every
#    native binary except its declared owner.
#    OWNER NOT YET CONFIRMED BY AUTHORITY: provisionally test_app_host_mount
#    (first binary in the union that includes tests/backend_proof_support
#    directly). Flagged to IV/builder 2026-09-24; correct OWNER_BIN below
#    once confirmed.
OWNER_BIN="test_app_host_mount"
EXCLUDE_FILTER="not (test(/backend_proof_support::failure_diagnostic_tests::/) and not binary($OWNER_BIN))"
[[ -n "${ROUND_SELECTION_SHA:-}" ]] || CORE_FILTER='not binary(handshake_core) or test(/^(api::flight_recorder::tests::document_saved_receipt_|storage::surreal::retry::tests::|storage::surreal::resource_authority_tests::|storage::surreal::schema::tests::(declarative_schema_catalog_is_complete_and_content_sensitive|mt139_current_schema_info_pin_matches_fresh_mem_catalog|mt109_loom_catalog_dependencies_are_complete_and_deterministic|mt138_canonical_atelier_catalog_fingerprint_matches_compiled_pin|mt138_full_schema_atelier_noop_matches_bounded_projection|mt109_authority_catalog_pins_are_deterministic|mt139_exact_predecessor_upgrade_preserves_data_and_restarts_current|canvas_receipt_revision_158_upgrade_requires_exact_catalog_and_restarts_current|standalone_loom_revision_159_upgrade_requires_exact_catalog_and_restarts_current|schema_delta_upgrade_statements_re_emit_every_mt154_delta|document_grant_revision_160_upgrade_requires_exact_catalog_and_restarts_current|indexed_grant_revision_161_upgrade_preserves_data_and_restarts_current|document_grant_single_live_policy_witness_controls_record_user_visibility)$|api::loom::tests::(mt153_loom_route_family_authority_matrix|mounted_record_user_loom_creates_are_atomic_and_denied_writes_leave_no_rows)$|api::workspaces::tests::(owned_workspace_delete_cascades_documents_versions_and_canvas_with_audit|mt109_c2_memory_surfaces_provisioned_and_process_routes_deny_by_default|mt154_owner_workspace_delete_removes_calendar_stage_canvas_rows)$|api::kernel::tests::|storage::surreal::mt136_database_surface_proof_(a|b|c)::|api::debug_adapter::|api::jobs::tests::(create_job_rejects_unknown_job_kind|create_job_allows_terminal_when_authorized|create_model_run_job_launches_runtime_session_and_preserves_native_binding)$)/)'
if [[ "$MODE" = mt164-capture ]]; then
  CORE_FILTER='binary(=handshake_core) & test(=storage::surreal::resource_authority_tests::grant_check_cost_is_independent_of_grant_count)'
  (set -o noclobber; date -u +%Y-%m-%dT%H:%M:%SZ > "$CAPTURE_MARKER") || exit 2
fi

# Test-process thread stacks: 10 MiB (MT-154 FAIL_V3 remediation, diagnosis
# MT164-UDF-AND-CHAIN-STACK-OVERFLOW; SurrealDB 3.2.0 embedded docs recommend 10 MiB).
# Exported after all builds so only test processes inherit it. Covers libtest test threads
# (test/src/lib.rs:695 thread::Builder::new() without stack_size) and tokio runtime workers
# (tokio-1.53.1 runtime/blocking/pool.rs:463-467 sets stack_size only when configured);
# std resolves unset sizes from RUST_MIN_STACK (std/src/thread/lifecycle.rs:29-45, rust 1.91.1).
# Threads with an explicit Builder::stack_size (e.g. storage/tests.rs test store runtime) keep it.
export RUST_MIN_STACK=10485760
echo "[run-round] test-process RUST_MIN_STACK=$RUST_MIN_STACK"
if [[ "$CORE_SKIP" = 1 ]]; then
  echo "[run-round] $MODE mode: core build and run skipped"
  CORE_NEXTEST_EXIT=skipped
else
echo "[run-round] nextest CORE run"
CORE_JUNIT="$EXPORT/src/backend/handshake_core/target/nextest/default/junit.xml"
CORE_JUNIT_MARKER="$LANE/tmp/core-junit-start-$SHA$OUT_SUFFIX"
touch "$CORE_JUNIT_MARKER"
# nextest exits non-zero (100) whenever any test fails, even with --no-fail-fast
# letting the full suite run to completion; that non-zero exit is expected and
# must NOT abort this script under `set -e` (run50, 2026-09-24, aborted here
# before the native phase ever ran because a real test failure alone tripped
# `set -e`). Capture the exit code explicitly instead of relying on script-level
# error propagation, and only treat it as fatal if nextest exits abnormally
# (>1: crash / usage error), not on 100 (test run failed).
set +e
( cd "$EXPORT/src/backend/handshake_core" && \
  "$NEXTEST" nextest run --locked --no-fail-fast --config "$BACKEND_PROFILE_CONFIG" \
    --config-file "$LANE/nextest-core.toml" \
    --features app-runtime,surreal-test-support,test-utils -E "$CORE_FILTER" "${core_test_args[@]}" )
CORE_NEXTEST_EXIT=$?
set -e
if [[ "$CORE_NEXTEST_EXIT" != 0 && "$CORE_NEXTEST_EXIT" != 100 ]]; then
  echo "[run-round] CORE_NEXTEST_ABNORMAL exit=$CORE_NEXTEST_EXIT"
  CORE_INVALID=1
fi
if [[ "${CORE_INVALID:-0}" != 1 && -f "$CORE_JUNIT" && "$CORE_JUNIT" -nt "$CORE_JUNIT_MARKER" ]]; then
  CORE_TEST_COUNT="$(sed -n 's/^<testsuites[^>]* tests="\([0-9][0-9]*\)".*/\1/p' "$CORE_JUNIT" | head -n 1)"
  if [[ -n "$CORE_TEST_COUNT" && "$CORE_TEST_COUNT" -gt 0 ]]; then
    cp "$CORE_JUNIT" "$LANE/$CORE_JUNIT_NAME"
    echo "[run-round] core nextest exit=$CORE_NEXTEST_EXIT tests=$CORE_TEST_COUNT"
  else
    echo "[run-round] CORE_ZERO_OR_UNPARSEABLE_TEST_COUNT: $CORE_JUNIT"
    CORE_INVALID=1
  fi
else
  echo "[run-round] CORE_JUNIT_MISSING_OR_STALE: $CORE_JUNIT"
  CORE_INVALID=1
fi
fi

if [[ "$NATIVE_SKIP" = 1 ]]; then
  echo "[run-round] $MODE mode: native build and run skipped"
  NATIVE_NEXTEST_EXIT=skipped
else
echo "[run-round] nextest NATIVE run (excluding duplicated failure_diagnostic_tests except $OWNER_BIN)"
NATIVE_JUNIT="$EXPORT/src/frontend/handshake_native/target/nextest/default/junit.xml"
NATIVE_JUNIT_MARKER="$LANE/tmp/native-junit-start-$SHA$OUT_SUFFIX"
touch "$NATIVE_JUNIT_MARKER"
if [[ "$MODE" = backend-opt-diag ]]; then
  (set -o noclobber; date -u +%Y-%m-%dT%H:%M:%SZ > "$LANE/BACKEND-OPT-DIAG-${SHA:0:8}.started") || exit 2
fi
set +e
( cd "$EXPORT/src/frontend/handshake_native" && \
  "$NEXTEST" nextest run --locked --no-fail-fast --config "$BACKEND_PROFILE_CONFIG" \
    --config-file "$LANE/nextest.toml" \
    --features integration,integration_tests,wgpu_screenshots -E "${NATIVE_FILTER:-$EXCLUDE_FILTER}" "${NATIVE_TARGET_ARGS[@]}" )
NATIVE_NEXTEST_EXIT=$?
set -e
if [[ "$NATIVE_NEXTEST_EXIT" != 0 && "$NATIVE_NEXTEST_EXIT" != 100 ]]; then
  echo "[run-round] NATIVE_NEXTEST_ABNORMAL exit=$NATIVE_NEXTEST_EXIT"
  NATIVE_INVALID=1
fi
if [[ "${NATIVE_INVALID:-0}" != 1 && -f "$NATIVE_JUNIT" && "$NATIVE_JUNIT" -nt "$NATIVE_JUNIT_MARKER" ]]; then
  NATIVE_TEST_COUNT="$(sed -n 's/^<testsuites[^>]* tests="\([0-9][0-9]*\)".*/\1/p' "$NATIVE_JUNIT" | head -n 1)"
  if [[ -n "$NATIVE_TEST_COUNT" && "$NATIVE_TEST_COUNT" -gt 0 ]]; then
    cp "$NATIVE_JUNIT" "$LANE/$NATIVE_JUNIT_NAME"
    echo "[run-round] native nextest exit=$NATIVE_NEXTEST_EXIT tests=$NATIVE_TEST_COUNT"
  else
    echo "[run-round] NATIVE_ZERO_OR_UNPARSEABLE_TEST_COUNT: $NATIVE_JUNIT"
    NATIVE_INVALID=1
  fi
else
  echo "[run-round] NATIVE_JUNIT_MISSING_OR_STALE: $NATIVE_JUNIT"
  NATIVE_INVALID=1
fi
fi

EXTRACTED_INVALID=0
EXTRACTED_RESULTS=()
for crate in "${EXTRACTED_CRATES[@]}"; do
  echo "[run-round] nextest extracted $crate unit run"
  CRATE_JUNIT="$EXPORT/src/backend/$crate/target/nextest/default/junit.xml"
  CRATE_JUNIT_MARKER="$LANE/tmp/$crate-junit-start-$SHA$OUT_SUFFIX"
  touch "$CRATE_JUNIT_MARKER"
  set +e
  ( cd "$EXPORT/src/backend/$crate" && \
    "$NEXTEST" nextest run --locked --no-fail-fast --config "$BACKEND_PROFILE_CONFIG" \
      --config-file "$LANE/nextest-core.toml" --lib --features surreal-test-support )
  CRATE_NEXTEST_EXIT=$?
  set -e
  EXTRACTED_RESULTS+=("$crate:exit=$CRATE_NEXTEST_EXIT")
  if [[ "$CRATE_NEXTEST_EXIT" != 0 && "$CRATE_NEXTEST_EXIT" != 100 ]]; then
    echo "[run-round] EXTRACTED_NEXTEST_ABNORMAL crate=$crate exit=$CRATE_NEXTEST_EXIT"
    EXTRACTED_INVALID=1
  elif [[ -f "$CRATE_JUNIT" && "$CRATE_JUNIT" -nt "$CRATE_JUNIT_MARKER" ]]; then
    CRATE_TEST_COUNT="$(sed -n 's/^<testsuites[^>]* tests="\([0-9][0-9]*\)".*/\1/p' "$CRATE_JUNIT" | head -n 1)"
    if [[ -n "$CRATE_TEST_COUNT" && "$CRATE_TEST_COUNT" -gt 0 ]]; then
      cp "$CRATE_JUNIT" "$LANE/junit-$SHA-$crate$OUT_SUFFIX.xml"
      echo "[run-round] extracted crate=$crate exit=$CRATE_NEXTEST_EXIT tests=$CRATE_TEST_COUNT"
    else
      echo "[run-round] EXTRACTED_ZERO_OR_UNPARSEABLE_TEST_COUNT crate=$crate"
      EXTRACTED_INVALID=1
    fi
  else
    echo "[run-round] EXTRACTED_JUNIT_MISSING_OR_STALE crate=$crate path=$CRATE_JUNIT"
    EXTRACTED_INVALID=1
  fi
done

if [[ "${CORE_INVALID:-0}" == 1 || "${NATIVE_INVALID:-0}" == 1 || "$EXTRACTED_INVALID" == 1 ]]; then
  echo "[run-round] INVALID_ROUND_RESULT core_exit=$CORE_NEXTEST_EXIT native_exit=$NATIVE_NEXTEST_EXIT extracted_invalid=$EXTRACTED_INVALID extracted=${EXTRACTED_RESULTS[*]}"
  exit 4
fi
echo "[run-round] done. junit: $LANE/$CORE_JUNIT_NAME , $LANE/$NATIVE_JUNIT_NAME , $LANE/junit-$SHA-handshake_document$OUT_SUFFIX.xml , $LANE/junit-$SHA-handshake_storage_support$OUT_SUFFIX.xml (core_exit=$CORE_NEXTEST_EXIT native_exit=$NATIVE_NEXTEST_EXIT extracted=${EXTRACTED_RESULTS[*]})"
if [[ "$CORE_NEXTEST_EXIT" = 100 || "$NATIVE_NEXTEST_EXIT" = 100 || " ${EXTRACTED_RESULTS[*]} " = *":exit=100 "* ]]; then
  exit 100
fi
