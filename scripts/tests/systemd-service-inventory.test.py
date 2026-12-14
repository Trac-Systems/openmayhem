#!/usr/bin/env python3
"""Exercise acceptance using a fake systemctl, with no live-service mutations."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[1] / "ops/systemd-service-inventory.py"
STACK = "mayhem-stack.service"
TAP = "mayhem-tap-deposit.service"
TIMER = "mayhem-payout-worker.timer"
ONESHOT = "mayhem-payout-worker.service"


def unit(name, state="active", enabled="enabled", kind="simple", **extras):
    return {"Id": name, "LoadState": "loaded", "ActiveState": state,
            "UnitFileState": enabled, "Type": kind, "Result": "success", **extras}


class InventoryTest(unittest.TestCase):
    def test_running_admission_process_must_use_the_live_contract(self):
        spec = importlib.util.spec_from_file_location("inventory", SCRIPT)
        gate = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(gate)
        network = {"contract_version": 32, "network_id": "918",
                   "msb_bootstrap": "a" * 64, "subnet_bootstrap": "b" * 64}
        digest = "f" * 64
        units, bindings = {}, {}
        for i, (name, role) in enumerate(gate.ADMISSION.items(), 20):
            units[name] = unit(name, MainPID=str(i))
            bindings[i] = ({"core_origin": "http://127.0.0.1:49223", "network": network.copy(),
                            "issuer_pubkey": "c" * 64, "fee_policy_hash": "d" * 64,
                            "phase": "issue" if role == "issuer" else "verify",
                            "verification": {"rail": role[7:]}, "secret": "never-record-this"},
                           {"contract_version": 32, "contract_code_sha256": digest})
        def verify(expected_failures):
            errors = []
            with mock.patch.object(gate, "admission_binding", side_effect=bindings.__getitem__), \
                    mock.patch.object(gate, "local_contract", return_value=(network, digest)) as check, \
                    mock.patch.object(gate, "inspect", return_value=units):
                result = gate.check_admission(units, gate.expectations(units), errors)
                self.assertEqual(len(result), 4)
                check.assert_called_once()
            self.assertEqual(len(errors), expected_failures)
            self.assertNotIn("never-record-this", json.dumps([result, errors]))
        verify(0)
        for config, release in bindings.values():
            config["network"]["contract_version"] = 30
        verify(4)
        for config, release in bindings.values():
            config["network"]["contract_version"] = 32
        bindings[21][0]["network"]["network_id"] = "other"
        bindings[22][1]["contract_code_sha256"] = "0" * 64
        bindings[23][0]["verification"]["rail"] = "fiat"
        verify(3)

    def test_admission_fails_closed_and_does_not_log_private_config(self):
        spec = importlib.util.spec_from_file_location("inventory", SCRIPT)
        gate = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(gate)
        for origin in ("http://example.org", "http://secret@localhost", "http://127.0.0.1/redirect"):
            with self.assertRaises(ValueError):
                gate.local_contract(origin)
        name = "openmayhem-proxy-admission-issuer.service"
        units = {name: unit(name, MainPID="24")}
        errors = []
        with mock.patch.object(gate, "admission_binding", side_effect=ValueError("private-path")), \
                mock.patch.object(gate, "inspect", return_value={name: unit(name, MainPID="25")}):
            self.assertFalse(gate.check_admission(units, gate.expectations(units), errors))
        self.assertEqual(len(errors), 2)
        self.assertNotIn("private-path", str(errors))

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="mayhem-inventory-test-")
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.fixture = self.root / "units.json"
        self.baseline = self.root / "baseline.json"
        fake = self.root / "systemctl"
        fake.write_text('''#!/usr/bin/env python3
import json,os,sys
x=json.load(open(os.environ['INVENTORY_TEST_FIXTURE']))
a=sys.argv[1:];a.remove('--no-pager')
if '--user' in a:a.remove('--user')
cmd=a.pop(0)
if cmd in ['list-units','list-unit-files']:
 for name,u in x.items():
  # A sleeping wrapper has no matching process, but remains an installed unit.
  if cmd=='list-unit-files' or u['ActiveState']=='active': print(name,'enabled' if cmd=='list-unit-files' else 'loaded active running')
elif cmd=='show':
 for n in a:
  if n.startswith('--'):continue
  u=x.get(n,{'Id':n,'LoadState':'not-found'})
  print('\\n'.join(k+'='+v for k,v in u.items())+'\\n')
else:
 raise RuntimeError('Unexpected or mutating systemctl operation: '+cmd)
''')
        fake.chmod(0o755)
        self.env = {**os.environ, "PATH": str(self.root) + os.pathsep + os.environ["PATH"],
                    "INVENTORY_TEST_FIXTURE": str(self.fixture)}

    def run_gate(self, units, *args):
        self.fixture.write_text(json.dumps(units))
        r = subprocess.run(["python3", str(SCRIPT), *map(str, args)], env=self.env,
                           text=True, capture_output=True, timeout=10)
        return r, json.loads(r.stdout) if r.stdout else None

    def test_planned_user_engine_pause_keeps_all_other_obligations(self):
        engine = "mayhem-fixture-engine.service"
        running = {engine: unit(engine), TAP: unit(TAP)}
        args = ("--user", "--planned-engine-pause", engine, "--output", self.baseline)
        result, _ = self.run_gate(running, *args)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(json.loads(self.baseline.read_text())["expected"][engine], "active")
        after = {**running, engine: unit(engine, "inactive", "disabled")}
        for units, code in ((after, 0), (running, 1),
                            ({**after, TAP: unit(TAP, "inactive")}, 1),
                            ({**after, TAP: unit(TAP, Wants=engine)}, 1)):
            result, _ = self.run_gate(units, "--user", "--baseline", self.baseline)
            self.assertEqual(result.returncode, code)
        result, _ = self.run_gate(running, "--user", "--planned-engine-pause", TAP,
                                  "--output", self.root / "wrong-unit.json")
        self.assertNotEqual(result.returncode, 0)
        result, _ = self.run_gate(after, "--user", "--planned-engine-pause", engine,
                                  "--output", self.root / "already-stopped.json")
        self.assertNotEqual(result.returncode, 0)

    def test_sleeping_enabled_wrapper_cannot_be_omitted_or_blessed(self):
        r, data = self.run_gate({STACK: unit(STACK), TAP: unit(TAP, "inactive")})
        self.assertEqual(r.returncode, 1)
        self.assertEqual(data["expected"][TAP], "active")
        self.assertIn("found inactive", " ".join(data["failures"]))

    def test_restore_gate_preserves_required_set_even_if_disabled(self):
        units = {STACK: unit(STACK), TAP: unit(TAP)}
        r, _ = self.run_gate(units, "--output", self.baseline)
        self.assertEqual(r.returncode, 0, r.stderr)
        units[TAP] = unit(TAP, "inactive", "disabled")
        r, data = self.run_gate(units, "--baseline", self.baseline)
        self.assertEqual(r.returncode, 1)
        self.assertTrue(any(TAP in f for f in data["failures"]))
        del units[TAP]
        r, data = self.run_gate(units, "--baseline", self.baseline)
        self.assertEqual(r.returncode, 1)
        self.assertIn(TAP + ": missing or not loaded", data["failures"])

    def test_idle_oneshot_is_normal_but_inactive_timer_is_not(self):
        units = {STACK: unit(STACK), TIMER: unit(TIMER, kind=""),
                 ONESHOT: unit(ONESHOT, "inactive", "static", "oneshot", TriggeredBy=TIMER)}
        r, _ = self.run_gate(units)
        self.assertEqual(r.returncode, 0, r.stderr)
        units[TIMER]["ActiveState"] = "inactive"
        r, data = self.run_gate(units)
        self.assertEqual(r.returncode, 1)
        self.assertEqual(len(data["failures"]), 1)

    def test_enabled_timer_does_not_hide_its_failed_worker(self):
        units = {TIMER: unit(TIMER, kind=""), ONESHOT: unit(
            ONESHOT, "failed", "static", "oneshot", TriggeredBy=TIMER, Result="exit-code")}
        r, data = self.run_gate(units)
        self.assertEqual(r.returncode, 1)
        self.assertIn("oneshot unhealthy", " ".join(data["failures"]))

    def test_active_static_worker_is_required_after_restore(self):
        units = {TAP: unit(TAP, enabled="static")}
        r, _ = self.run_gate(units, "--output", self.baseline)
        self.assertEqual(r.returncode, 0)
        units[TAP]["ActiveState"] = "failed"
        r, _ = self.run_gate(units, "--baseline", self.baseline)
        self.assertEqual(r.returncode, 1)

    def test_explicit_pause_must_remain_inactive(self):
        units = {STACK: unit(STACK), TAP: unit(TAP, "inactive", "disabled")}
        r, _ = self.run_gate(units, "--paused-unit", TAP, "--output", self.baseline)
        self.assertEqual(r.returncode, 0, r.stderr)
        units[TAP]["ActiveState"] = "active"
        r, data = self.run_gate(units, "--baseline", self.baseline)
        self.assertEqual(r.returncode, 1)
        self.assertIn("intentionally paused but active", " ".join(data["failures"]))

    def test_pause_exclusion_cannot_hide_an_enabled_or_pulled_in_worker(self):
        units = {STACK: unit(STACK), TAP: unit(TAP, "inactive")}
        r, _ = self.run_gate(units, "--paused-unit", TAP)
        self.assertEqual(r.returncode, 1)
        units[TAP]["UnitFileState"] = "disabled"
        units[STACK]["Wants"] = TAP
        r, _ = self.run_gate(units, "--paused-unit", TAP)
        self.assertEqual(r.returncode, 1)

    def test_empty_inventory_and_broken_baseline_are_rejected(self):
        r, _ = self.run_gate({})
        self.assertEqual(r.returncode, 2)
        r, _ = self.run_gate({TAP: unit(TAP, "inactive")}, "--output", self.baseline)
        self.assertEqual(r.returncode, 1)
        r, _ = self.run_gate({TAP: unit(TAP)}, "--baseline", self.baseline)
        self.assertEqual(r.returncode, 2)

    def test_approved_writer_oneshot_preserves_original_before_and_all_after_checks(self):
        spec = importlib.util.spec_from_file_location("service_inventory", SCRIPT)
        gate = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(gate)
        machine = "1" * 64
        units = {TIMER: unit(TIMER, kind=""), TAP: unit(TAP),
                 ONESHOT: unit(ONESHOT, "failed", "static", "oneshot",
                              TriggeredBy=TIMER, Result="exit-code", SubState="failed")}
        r, before = self.run_gate(units, "--output", self.baseline)
        self.assertEqual(r.returncode, 1, r.stderr)
        raw = self.baseline.read_bytes()
        approval = {"approval": "Owner-approved writer BEFORE", "role": "writer", "scope": "system",
                    "unit": ONESHOT, "failure": before["failures"][0],
                    "baseline_sha256": hashlib.sha256(raw).hexdigest(), "machine_sha256": machine}
        proof = self.root / "approval.json"

        def after(evidence, manager=(), fingerprint=machine):
            proof.write_text(json.dumps(evidence))
            self.fixture.write_text(json.dumps(units))
            argv = [str(SCRIPT), "--baseline", str(self.baseline), "--approved-before-oneshot-evidence", str(proof), *manager]
            output = io.StringIO()
            with mock.patch.dict(os.environ, self.env), mock.patch("sys.argv", argv), \
                    mock.patch.object(gate, "local_machine_sha256", return_value=fingerprint), \
                    contextlib.redirect_stdout(output), contextlib.redirect_stderr(io.StringIO()):
                code = gate.main()
            return code, json.loads(output.getvalue())

        code, unhealthy = after(approval)
        self.assertEqual(code, 1)
        self.assertIn(before["failures"][0], unhealthy["failures"])
        units[ONESHOT].update(ActiveState="inactive", SubState="dead", Result="success")
        code, healthy = after(approval)
        self.assertEqual(code, 0)
        self.assertEqual(healthy["approved_before_oneshot"], approval)
        self.assertEqual(healthy["expected"], before["expected"])
        self.assertEqual(healthy["failures"], [])
        self.assertEqual(self.baseline.read_bytes(), raw)
        units[TAP]["ActiveState"] = "inactive"
        self.assertNotEqual(after(approval)[0], 0)
        units[TAP]["ActiveState"] = "active"
        units[ONESHOT]["Result"] = "exit-code"
        self.assertNotEqual(after(approval)[0], 0)
        for modified in [dict(approval, baseline_sha256="0" * 64), dict(approval, role="helper"),
                         dict(approval, unit=TAP), dict(approval, failure="unrelated failure")]:
            with self.assertRaises(ValueError):
                after(modified)
        with self.assertRaises(ValueError):
            after(approval, fingerprint="2" * 64)
        with self.assertRaises(SystemExit):
            after(approval, manager=("--user",))
        # Even an approval bound to the bytes cannot hide a second actual BEFORE failure.
        before["units"][TAP]["ActiveState"] = "inactive"
        altered = json.dumps(before).encode()
        self.baseline.write_bytes(altered)
        with self.assertRaises(ValueError):
            after(dict(approval, baseline_sha256=hashlib.sha256(altered).hexdigest()))

    def test_pause_checks_transitive_dependencies_outside_mayhem_names(self):
        helper = "custom-worker-group.target"
        units = {STACK: unit(STACK, Wants=helper), TAP: unit(TAP, "inactive", "disabled"),
                 helper: unit(helper, "inactive", "static", kind="", Wants=TAP)}
        r, data = self.run_gate(units, "--paused-unit", TAP)
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertIn(helper, data["units"])
        self.assertIn("no required-unit pull-in", " ".join(data["failures"]))

    def test_named_required_missing_unit_is_rejected(self):
        r, data = self.run_gate({STACK: unit(STACK)}, "--required-unit", TAP)
        self.assertEqual(r.returncode, 1)
        self.assertIn(TAP + ": missing or not loaded", data["failures"])

    def test_user_scope_is_explicit_and_cannot_reuse_system_baseline(self):
        units = {STACK: unit(STACK)}
        r, data = self.run_gate(units, "--user", "--output", self.baseline)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(data["scope"], "user")
        r, _ = self.run_gate(units, "--baseline", self.baseline)
        self.assertEqual(r.returncode, 2)
        r, _ = self.run_gate(units, "--user", "--baseline", self.baseline)
        self.assertEqual(r.returncode, 0, r.stderr)


if __name__ == "__main__":
    unittest.main()
