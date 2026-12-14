#!/usr/bin/env python3
"""Read-only service inventory and pre/post-maintenance acceptance gate.

Discover installed AND loaded OpenMayhem units, including sleeping wrappers.
Never infer the required service set from process names or a stopped baseline.
Only non-sensitive service state and contract identifiers are recorded.
"""
import argparse
import datetime
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import urllib.parse

UNIT = re.compile(r"(?:openmayhem|mayhem)-[A-Za-z0-9_.@:-]+\.(?:service|timer)\Z")
PROPERTIES = (
    "Id", "LoadState", "UnitFileState", "ActiveState", "SubState", "Type",
    "Result", "Requires", "Wants", "PartOf", "TriggeredBy", "MainPID",
)
ENABLED = {"enabled", "enabled-runtime"}
USER_MANAGER = False

ADMISSION = {
    f"openmayhem-proxy-admission-{role}.service": role
    for role in ("issuer", "verify-fiat", "verify-tnk", "verify-tap")
}


def bounded_json(stream):
    raw = stream.read(524289)
    if len(raw) > 524288:
        raise ValueError("oversized document")
    obj = json.loads(raw)
    if not isinstance(obj, dict):
        raise ValueError("object required")
    return obj


def local_contract(origin):
    # Never follow redirects, forward credentials, or probe a non-local address.
    url = urllib.parse.urlsplit(origin)
    if (url.scheme not in {"http", "https"} or url.hostname not in {"127.0.0.1", "::1", "localhost"}
            or url.username is not None or url.path not in ("", "/") or url.query or url.fragment):
        raise ValueError("expected local Core")
    protocol = http.client.HTTPSConnection if url.scheme == "https" else http.client.HTTPConnection
    def read(endpoint):
        conn = protocol(url.hostname, url.port, timeout=4)
        try:
            conn.request("GET", "/v1/" + endpoint)
            with conn.getresponse() as response:
                if response.status != 200:
                    raise ValueError("Core unavailable")
                return bounded_json(response)
        finally:
            conn.close()
    health, status = read("health"), read("status")
    if (health["ok"] is not True or type(health["contract_version"]) is not int
            or health["contract_version"] < 1 or not re.fullmatch("[0-9a-f]{64}", health["contract_code_sha256"])):
        raise ValueError("invalid Core contract")
    network = dict(network_id=str(status["msb"]["networkId"]), msb_bootstrap=status["msb"]["bootstrapHex"],
                   subnet_bootstrap=status["peer"]["subnetBootstrapHex"], contract_version=health["contract_version"])
    return network, health["contract_code_sha256"]


def admission_binding(pid):
    # The worker reads its JSON once. A corrected file alone cannot prove a
    # running process has reloaded it. Neither the file nor its path is logged.
    if pid <= 1:
        raise ValueError("no main process")
    proc = Path("/proc") / str(pid)
    prefix = b"PROXY_ADMISSION_WORKER_CONFIG="
    paths = [os.fsdecode(e[len(prefix):]) for e in (proc / "environ").read_bytes().split(b"\0")
             if e.startswith(prefix)]
    if len(paths) != 1 or not Path(paths[0]).is_absolute():
        raise ValueError("no worker config")
    start_ticks = int((proc / "stat").read_text().rsplit(")", 1)[1].split()[19])
    start = time.time() - time.clock_gettime(time.CLOCK_BOOTTIME) + start_ticks / os.sysconf("SC_CLK_TCK")
    root = (proc / "cwd").resolve(strict=True)
    with Path(paths[0]).open("rb") as f, (root / "contract/release.json").open("rb") as manifest:
        if max(os.fstat(f.fileno()).st_ctime, os.fstat(manifest.fileno()).st_ctime) > start:
            raise ValueError("configuration or release newer than process")
        config, release = bounded_json(f), bounded_json(manifest)
    return config, release


def check_admission(units, expected, failures):
    active = [name for name in ADMISSION if expected.get(name) == "active"]
    if not active:
        return {}
    peers, evidence = {}, {}
    reference = None
    for name in active:
        try:
            pid = int(units[name]["MainPID"])
            config, release = admission_binding(pid)
            origin = config["core_origin"]
            if origin not in peers:
                peers[origin] = local_contract(origin)
            network, digest = peers[origin]
            role = ADMISSION[name]
            if role == "issuer":
                correct_role = config["phase"] == "issue"
            else:
                correct_role = config["phase"] == "verify" and config["verification"]["rail"] == role[7:]
            configured = config["network"]["contract_version"]
            if type(configured) is not int or type(release["contract_version"]) is not int:
                raise ValueError("invalid version")
            evidence[name] = dict(configured=configured, release=release["contract_version"],
                                  live=network["contract_version"], digest=digest)
            binding = (network, digest, config["issuer_pubkey"], config["fee_policy_hash"])
            if reference is None:
                reference = binding
            if (not correct_role or config["network"] != network or binding != reference
                    or release["contract_version"] != network["contract_version"]
                    or release["contract_code_sha256"] != digest):
                failures.append(f"{name}: admission role, policy, network or release differs from live Core")
        except (OSError, KeyError, ValueError, IndexError, TypeError, http.client.HTTPException):
            failures.append(f"{name}: cannot verify loaded admission configuration against live Core")
    # Fail closed if a restart raced the observation.
    current = inspect(active)
    for name in active:
        if (current.get(name, {}).get("MainPID") != units.get(name, {}).get("MainPID")
                or current.get(name, {}).get("ActiveState") != "active"):
            failures.append(f"{name}: worker changed during contract verification")
    return evidence


def systemctl(*args):
    return subprocess.run(
        ["systemctl", *( ["--user"] if USER_MANAGER else [] ), "--no-pager", *args], check=True, text=True,
        capture_output=True, timeout=30,
    ).stdout


def discover():
    names = set()
    for args in (
        ("list-unit-files", "--type=service", "--type=timer", "--no-legend"),
        ("list-units", "--all", "--type=service", "--type=timer", "--plain", "--no-legend"),
    ):
        for line in systemctl(*args).splitlines():
            words = line.lstrip("● ").split()
            if words and UNIT.fullmatch(words[0]):
                names.add(words[0])
    return sorted(names)


def inspect(names):
    units = {}
    # Bound each systemctl response and avoid per-process/per-receipt inspection.
    for offset in range(0, len(names), 64):
        raw = systemctl("show", "--property=" + ",".join(PROPERTIES), "--", *names[offset:offset + 64])
        for block in raw.strip().split("\n\n"):
            props = dict(line.split("=", 1) for line in block.splitlines() if "=" in line)
            name = props.get("Id")
            if name:
                units[name] = props
    return units


def expectations(units, required=(), paused=()):
    expected = {}
    for name, unit in units.items():
        if name in paused:
            expected[name] = "inactive"
        elif name in required or unit.get("UnitFileState") in ENABLED or unit.get("ActiveState") == "active":
            # Timer-driven oneshots are normally inactive between successful runs.
            expected[name] = "healthy" if unit.get("Type") == "oneshot" else "active"
    for name in required:
        expected.setdefault(name, "active")
    for name, unit in units.items():
        if name not in expected and unit.get("Type") == "oneshot" and any(
            expected.get(timer) == "active" for timer in unit.get("TriggeredBy", "").split()
        ):
            expected[name] = "healthy"
    return expected


def dependencies(unit):
    return (unit.get("Wants", "") + " " + unit.get("Requires", "")).split()


def expand_pause_dependencies(units, expected):
    """Inspect the complete pull-in graph only when verifying a deliberate pause."""
    todo = [name for name, state in expected.items() if state != "inactive"]
    seen = set()
    while todo:
        batch = set(todo) - seen
        if len(seen | batch) > 2048:
            raise ValueError("Dependency graph exceeds bounded pause audit")
        units.update(inspect(sorted(batch - units.keys())))
        seen.update(batch)
        todo = [dep for name in batch for dep in dependencies(units.get(name, {})) if dep not in seen]


def problems(units, expected):
    failures = []
    reachable = set()
    todo = [name for name, state in expected.items() if state != "inactive"]
    while todo:
        name = todo.pop()
        if name in reachable:
            continue
        reachable.add(name)
        todo.extend(dependencies(units.get(name, {})))
    for name, desired in sorted(expected.items()):
        unit = units.get(name, {})
        state = unit.get("ActiveState", "missing")
        if unit.get("LoadState") != "loaded":
            failures.append(f"{name}: missing or not loaded")
        elif desired == "inactive":
            if state != "inactive":
                failures.append(f"{name}: intentionally paused but {state}")
            # A written pause must survive parent starts; exclusion alone is unsafe.
            if unit.get("UnitFileState") != "disabled" or name in reachable:
                failures.append(f"{name}: pause needs disabled activation and no required-unit pull-in")
        elif desired == "active" and state != "active":
            failures.append(f"{name}: required active, found {state}")
        elif desired == "healthy" and (state not in {"active", "inactive", "activating"}
                                      or unit.get("Result", "success") != "success"):
            failures.append(f"{name}: oneshot unhealthy ({state}, {unit.get('Result', 'unknown')})")
    return failures



PAYOUT_WORKER = "mayhem-payout-worker.service"
PAYOUT_TIMER = "mayhem-payout-worker.timer"
PAYOUT_BEFORE_FAILURE = f"{PAYOUT_WORKER}: oneshot unhealthy (failed, exit-code)"


def local_machine_sha256():
    return hashlib.sha256(Path("/etc/machine-id").read_bytes()).hexdigest()


def validate_before_approval(baseline, snapshot_sha256, evidence, machine_sha256):
    """Accept one owner-approved, failed writer BEFORE as input to a strict AFTER."""
    if not isinstance(evidence, dict) or set(evidence) != {
        "approval", "role", "scope", "unit", "failure", "baseline_sha256", "machine_sha256",
    }:
        raise ValueError("Invalid BEFORE approval evidence")
    if (not isinstance(evidence["approval"], str) or not evidence["approval"].strip()
            or len(evidence["approval"]) > 256
            or evidence["role"] != "writer" or evidence["scope"] != "system"
            or evidence["unit"] != PAYOUT_WORKER or evidence["failure"] != PAYOUT_BEFORE_FAILURE
            or not re.fullmatch(r"[a-f0-9]{64}", snapshot_sha256)
            or not re.fullmatch(r"[a-f0-9]{64}", machine_sha256)
            or evidence["baseline_sha256"] != snapshot_sha256 or evidence["machine_sha256"] != machine_sha256):
        raise ValueError("BEFORE approval does not match the writer, manager, unit and snapshot")
    expected, units = baseline["expected"], baseline["units"]
    worker, timer = units.get(PAYOUT_WORKER, {}), units.get(PAYOUT_TIMER, {})
    if (baseline.get("schema_version") != 1 or baseline.get("scope") != "system"
            or baseline.get("failures") != [PAYOUT_BEFORE_FAILURE]
            or problems(units, expected) != [PAYOUT_BEFORE_FAILURE]
            or expected.get(PAYOUT_WORKER) != "healthy" or expected.get(PAYOUT_TIMER) != "active"
            or any(worker.get(k) != v for k, v in {"Id": PAYOUT_WORKER, "LoadState": "loaded", "Type": "oneshot",
                   "ActiveState": "failed", "SubState": "failed", "Result": "exit-code"}.items())
            or PAYOUT_TIMER not in worker.get("TriggeredBy", "").split()
            or timer.get("Id") != PAYOUT_TIMER or timer.get("UnitFileState") not in ENABLED
            or timer.get("LoadState") != "loaded" or timer.get("ActiveState") != "active"):
        raise ValueError("BEFORE does not show the sole approved, timer-driven writer oneshot failure")



def validate_planned_engine_pause(name, scope, units, expected):
    unit = units.get(name, {})
    if not (scope == "user" and UNIT.fullmatch(name) and name.endswith("-engine.service")
            and expected.get(name) == "active" and unit.get("Id") == name
            and unit.get("LoadState") == "loaded" and unit.get("ActiveState") == "active"
            and unit.get("Type") != "oneshot"):
        raise ValueError("A planned model engine pause needs its healthy active user service in BEFORE")


def main():
    global USER_MANAGER
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--user", action="store_true", help="Inspect the current user's service manager instead of the system manager")
    parser.add_argument("--baseline", type=Path, help="Previously captured inventory; preserve its required/paused set")
    parser.add_argument("--approved-before-oneshot-evidence", type=Path,
                        help="Bind the original failed writer BEFORE to the owner-approved machine, snapshot and oneshot")
    parser.add_argument("--output", type=Path, help="Create a private inventory; refuses to overwrite an existing file")
    parser.add_argument("--required-unit", action="append", default=[])
    parser.add_argument("--paused-unit", action="append", default=[], help="Explicitly paused, disabled unit; checked inactive")
    parser.add_argument("--planned-engine-pause", metavar="UNIT",
                        help="Record a user model engine that must be healthy in BEFORE and disabled/inactive in AFTER")
    args = parser.parse_args()
    USER_MANAGER = args.user
    scope = "user" if args.user else "system"
    for name in args.required_unit + args.paused_unit:
        if not UNIT.fullmatch(name):
            parser.error("Invalid OpenMayhem service/timer name")
    if set(args.required_unit) & set(args.paused_unit):
        parser.error("A unit cannot be both required and paused")
    if args.planned_engine_pause and (args.baseline or not args.user or not args.output):
        parser.error("--planned-engine-pause belongs on a new user-manager BEFORE snapshot")
    approved = None
    if args.approved_before_oneshot_evidence and (not args.baseline or args.user):
        parser.error("Approved BEFORE evidence requires a system-manager --baseline")
    old = {}
    if args.baseline:
        original = args.baseline.read_bytes()
        baseline = json.loads(original)
        if args.approved_before_oneshot_evidence:
            approved = json.loads(args.approved_before_oneshot_evidence.read_bytes())
            validate_before_approval(baseline, hashlib.sha256(original).hexdigest(), approved,
                                     local_machine_sha256())
        elif baseline.get("schema_version") != 1 or baseline.get("failures") != []:
            parser.error("Baseline must be a successful version-1 acceptance snapshot")
        if baseline.get("scope") != scope:
            parser.error("Baseline must belong to the same system/user manager scope")
        old = baseline["expected"].copy()
        if "planned_engine_pause" in baseline:
            name = baseline["planned_engine_pause"]
            validate_planned_engine_pause(name, scope, baseline["units"], old)
            old[name] = "inactive"
        if any(not UNIT.fullmatch(n) or v not in {"active", "inactive", "healthy"} for n, v in old.items()):
            parser.error("Invalid baseline expectations")
        if args.paused_unit or args.required_unit:
            parser.error("Do not alter approved expectations during post-maintenance acceptance")
    names = sorted(set(discover()) | set(old) | set(args.required_unit) | set(args.paused_unit))
    if not names:
        parser.error("No OpenMayhem services found; refusing empty acceptance")
    units = inspect(names)
    expected = expectations(units, args.required_unit, args.paused_unit)
    expected.update(old)
    if "inactive" in expected.values():
        expand_pause_dependencies(units, expected)
    failures = problems(units, expected)
    admission = check_admission(units, expected, failures)
    result = {"schema_version": 1, "scope": scope, "at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
              "units": units, "expected": expected, "failures": failures}
    if admission:
        result["admission_contracts"] = admission
    if args.planned_engine_pause:
        validate_planned_engine_pause(args.planned_engine_pause, scope, units, expected)
        result["planned_engine_pause"] = args.planned_engine_pause
    if approved is not None:
        # The original failed observation remains visible. No entry is removed from AFTER failures.
        result["approved_before_oneshot"] = approved
        worker = units.get(PAYOUT_WORKER, {})
        if (worker.get("Type") != "oneshot" or worker.get("Result") != "success"
                or PAYOUT_TIMER not in worker.get("TriggeredBy", "").split()):
            failures.append(f"{PAYOUT_WORKER}: restored oneshot lacks its timer relationship or successful result")
    encoded = json.dumps(result, sort_keys=True, indent=2) + "\n"
    if args.output:
        with os.fdopen(os.open(args.output, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as handle:
            handle.write(encoded)
    print(encoded, end="")
    return 1 if failures else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"Service inventory failed ({type(error).__name__}); no acceptance recorded.", file=sys.stderr)
        sys.exit(2)
