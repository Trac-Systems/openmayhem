# Recovering an interrupted proxy monitoring probe

A monitoring deadline marks health failed without abandoning the original
upstream exchange. The controller keeps that exchange, its bounded decoder and
its capacity until verified completion. A late verified result releases only
physical capacity: it does not advertise healthy service or refund monitoring
allowance. A fresh successful probe is required before readiness returns.

Before opening state, configuration validation requires the recovery worker pool
to cover one child and the maximum decoder buffer reservation for every
independent connection with a configured probe. Aliases of one connection count
once. This prevents a stalled backend from blocking other backends' recovery.
Limits are never increased automatically; an insufficient configuration is
rejected with an actionable error. Paid-response and settlement worker pools
remain independent.

Shutdown, transport failure, or invalid output can leave the outcome unknown.
None proves that the upstream stopped working. The controller retains the
probe's capacity and its spent monitoring allowance instead of silently sending
it again. `retained_work` in the bounded recovery diagnostics identifies this
case. Shutdown stops the unresolved network wait; it does not invent completion.

Stop the affected proxy controller before these commands. The existing capacity
store's exclusive lock rejects inspection or resolution while it is open. Keep
the original configuration, state directory and provider wallet; do not delete,
copy over, reset or recreate stores. These commands do not touch ledger state.

```sh
mayhem provider proxy recovery-status --config /private/provider.json \
  --home /private/provider-home
```

This inspects only configured connection groups, prints their probe identifiers,
upstream fingerprints and cumulative monitoring budgets, and applies the normal
restart fence. It does not start models, publish availability, reset allowance,
or resolve customer purchases.

Independently verify that the **original upstream request** completed, was
cancelled, or never executed. A local timeout, an unrelated successful request,
or a locally empty queue is insufficient. Use upstream execution records or
authoritative backend state. Retain that evidence privately, then create an
owner-only confirmation file (mode `0600` inside a private directory):

```json
{
  "schema_version": 1,
  "probe_id": "<exact probe ID from recovery-status>",
  "connection_digest": "<exact upstream fingerprint from recovery-status>",
  "evidence_digest": "<64-character SHA-256 of retained upstream evidence>",
  "upstream_stopped": true
}
```

```sh
mayhem provider proxy resolve-recovery-probe --config /private/provider.json \
  --home /private/provider-home --confirmation /private/probe-confirmation.json \
  --confirm-upstream-stopped
```

Use the normal wallet-selection arguments if the provider uses an explicit
keypair. Never put passwords or upstream API keys in logs or confirmation files.
The command checks the owning wallet, configured upstream, exact retained probe,
route membership and uncertain phase. A different retained probe is rejected;
repeating the completed resolution with no retained probe makes no new release.
The stored completion binds the operator confirmation to its evidence digest.

This releases **only the confirmed-stopped monitoring probe**, not paid requests.
Already allocated monitoring cost and attempt count remain consumed. No healthy
measurement is invented. Restart the controller with its original state and
require a fresh successful configured probe before advertising readiness. Restarting cannot renew a finite grant. Review an explicit increase or
opt in to [rate-limited monitoring](docs/SETUP_WIZARD.md#monitoring-recovery).
Use `mayhem provider proxy doctor --name NAME --json` on a running controller
before considering manual recovery.
