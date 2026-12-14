# Service maintenance acceptance

Inventory installed and loaded services and timers before maintenance. Process
searches alone miss sleeping shell wrappers and stopped required workers.

Run `python3 scripts/ops/systemd-service-inventory.py --output /private/path/before.json`
before stopping anything. The command must exit zero. Enabled long-running
services and enabled timers must be active; idle timer-driven oneshots are normal.
The default scope is the system manager. Run it separately with `--user` as each
service-owning user for user-managed services. Keep a distinct baseline per host
and manager; a system snapshot does not cover user services or Windows tasks.
Use `--required-unit NAME` for required services that must exist independently of
the discovered installation. An already-broken baseline must be repaired first.

After restoration, run the same command with
`--baseline /private/path/before.json --output /private/path/after.json`.
Acceptance requires a zero exit code. Missing or stopped required workers fail
even if their enablement changed during maintenance. The tool is read-only and
collects no environment variables or process arguments.

For a deliberate pause, record `--paused-unit NAME` before maintenance and remove
its activation links. A pause must remain inactive after restoration and have no
incoming dependency from a required unit. Disabling enablement does not override
an explicit `Wants=` in another unit. Full cutovers must hold every dependent
worker before starting its parent; remove each hold and explicitly start that
worker only after the cutover gate passes. The complete inventory is the input
to these holds, restoration and acceptance.

When an approved placement change retires a running user model engine, declare
`--planned-engine-pause NAME-engine.service` on its BEFORE capture. BEFORE
checks that the engine is active. The ordinary AFTER comparison requires that
same installed unit to be disabled and inactive, with no pull-in from a required
unit. The other services and existing pauses retain their original checks.

## Contract alignment

Before any contract cutover, inventory every native and proxy peer, helper,
gateway, worker, timer and Windows task. Stage the target contract version and
digest from the approved release. Include the external operator JSON selected
by each admission unit's `PROXY_ADMISSION_WORKER_CONFIG`. Stage the new network
version for the issuer and every verifier. Preserve the network identity,
credentials and policy bindings. Never edit signed invoices, receipts, pending
work or payout records to make a version check pass.

Run the current inventory with sufficient permission to inspect the worker
processes. It checks each active admission worker's loaded configuration path,
file age, role, release and local Core health and network. Missing evidence
fails acceptance. A changed file requires restarting that worker. Require
the issuer and all configured rails explicitly on the writer's BEFORE capture.
The same expectations apply to AFTER. The reference for AFTER is the running
target contract, which may have changed since BEFORE.

Independently require the target contract version and digest on all peers and
a matching authenticated applied prefix across the fleet. Verify that every
service uses the approved release bindings, including inactive timer jobs.
Check the queues for verification, issuance, final receipts and each payout
rail. Confirm later work advances even if individual outputs lack funds. Never
release a hold or replay a transfer on the basis of elapsed time alone.

The gate deliberately refuses masked/unloaded units rather than assuming their
configuration can be inspected. Resolve or explicitly inventory those holds
before capturing acceptance; never turn a failed gate into a healthy baseline.

For the owner-approved writer payout incident, keep the original unsuccessful
BEFORE intact. On the writer system manager only, supply its explicit approval
file with `--baseline BEFORE.json --approved-before-oneshot-evidence APPROVAL.json`.
The approval records the writer machine-ID SHA-256, the exact BEFORE file
SHA-256, the payout unit and its failed exit-code result. The flag accepts
only that sole timer-driven oneshot BEFORE failure. AFTER retains every original
expectation, includes the approval for audit and must report zero failures.

The TAP deposit watcher is wanted by `mayhem-stack.service` when enabled. This
restores it on stack startup after its existing `Requires=` relationship stopped
it. After installing its unit, run `systemctl daemon-reload` and
`systemctl enable mayhem-tap-deposit.service` to create the activation link.
Do not restart the stack merely to install this link.

The backup command refuses an active-stack/stopped-TAP baseline before stopping
anything. This avoids briefly activating an intentionally paused watcher while
restoring the stack. Restore the watcher or explicitly quiesce the stack before
running that backup.
