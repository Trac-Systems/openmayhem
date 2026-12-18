# Local shared provider setup

**This is the proxy-provider lane.** Start with
[the native/proxy comparison](../../../PROVIDING.md) if choosing a lane.
A model missing from the signed native catalog may qualify here as a compatible
LLM or decision-model API. Use `mayhem provider proxy setup init`; native
`mayhem up --provider` and top-level buyer `mayhem proxy` are different entry points.

The CLI wizard and the opt-in gateway dashboard use `setup::Flow` and the same
owner-only `Store`. This is a connected setup surface for the existing four
compatible endpoint profiles and reviewed custom profiles. Compatible profiles
calculate their own recipe, endpoint-contract and metering hashes. They do not
require the operator to hand-author a recipe. Discovery lists upstream model IDs;
it never certifies model identity, concurrency, capabilities or readiness.

The current CLI and dashboard support guided first creation, bounded model
listing, canonical family/market browsing, exact create or join selection,
structural checks, explicit bounded probes, admission invoice/status/checkout,
reviewed publication, and persistent Run/recovery. Each external action is
separate. Saving configuration does not pay, publish, start a model server or
establish live availability. The admission service controls fee collection and
permit issuance; the wizard does not invent a fee or issue a permit itself.

Proxy offers have provider-set prices: every unit rate, request fee, minimum
session amount and accepted rail belongs to the exact signed offer. They do not
use the native lane's market-clearing price. Native model startup, defaults and
attestation remain separate. A provider declaration, model-list response, KYB
identity or published offer does not prove the remote model's identity or privacy.

## Before first setup

Install one complete matching Core build, including `mayhem`, `mayhemd`,
`mayhem-gateway`, `mayhem-proxy-worker` and its authenticated Intercom assets.
The worker must remain beside `mayhem`; copying the CLI alone is insufficient.
Standard recipes and dashboard pages are compiled in. Node.js 20+ is an existing
Core runtime prerequisite; source builds also need the toolchain described in the
[root README](../../../README.md#what-you-need-installed-first). No development
checkout or Node development dependencies are needed by an installed wizard.

Use an existing private Core home, encrypted wallet, configured trusted peer and
SC-Bridge. Persistent Run also needs the existing running mayhemd with persistent
child support. Setup does not create a second wallet, peer or supervisor. Have
these operator inputs ready:

- A working upstream API and permission to use it, with an exact model ID or an
  explicitly requested model-list read. Setup does not install or restart it.
- A protected upstream credential file, or an explicit no-authentication choice.
  The local dashboard can instead accept a write-only bearer value.
- For LLM endpoints, approved protected local `tokenizer.json` data. Its exact
  bytes are imported and pinned; the tokenizer is used for speed measurement,
  not billing or verification of the remote model. Decisions needs no tokenizer.
- Your concurrency, price, rail, settlement and probe allowance choices. A trusted
  admission origin is needed for enrollment. Official mainnet uses
  `https://api.openmayhem.ai` automatically; other networks need an explicit
  operator-approved origin. The service supplies the actual fee and collection
  instructions. Never substitute a buyer deposit.
- An existing protected wallet password file for unattended restarts, if needed.

The examples use `$MAYHEM_HOME` for that existing home and `$TOKENIZER_FILE`
for the protected tokenizer you selected. Omit the tokenizer option for
Decisions. Add `--api-key-file PATH` for a protected upstream key reference.

```sh
mayhem provider proxy setup init --name llama --home "$MAYHEM_HOME" \
  --tokenizer-file "$TOKENIZER_FILE"
mayhem provider proxy setup wizard --home "$MAYHEM_HOME" \
  --name llama --inspect
mayhem provider proxy setup wizard --home "$MAYHEM_HOME" \
  --name llama
```

`init` opens the wizard after saving the new bundle. Resume its existing
`wizard.json` after interruption; do not initialize a replacement capacity store.
`--inspect` is a local read and performs no upstream request. Use the current
revision returned by each action, rather than assuming how far a lost response
advanced the draft.

## Choosing a named setup

A seller can serve several proxied models from one Core home. Each model has its
own setup, offers, controller and cumulative probe allowance. Names contain
1 to 32 lowercase letters, digits or hyphens. Commands select `default` when
`--name` is omitted. New setups live in `<home>/proxy-setup/<name>`. If
`<home>/proxy-setup/wizard.json` exists, that bundle is the setup named `default`;
Core reads it in place and retains its installed controller identity.

```sh
mayhem provider proxy setup init --name second-model --home "$MAYHEM_HOME"
mayhem provider proxy setup list --home "$MAYHEM_HOME" --limit 16
mayhem provider proxy setup list --home "$MAYHEM_HOME" --after llama --limit 16
mayhem provider proxy setup wizard --name second-model --home "$MAYHEM_HOME"
mayhem provider proxy setup resume --name second-model --home "$MAYHEM_HOME"
mayhem provider proxy setup status --name second-model --home "$MAYHEM_HOME"
mayhem provider proxy setup payment-registration --name second-model \
  --home "$MAYHEM_HOME" --expected-revision <current-revision>
mayhem use --home "$MAYHEM_HOME" --proxy-setup-config --name second-model
```

`list` reads one page of local snapshots and returns `next` when another page is
available. Pass that name as `--after`. It shows the proxied lane, name, upstream
model, market, publication state and retained Run state. It never contacts the
supervisor or creates a draft lock, so its Run state does not prove live health.
`resume` and `status` inspect the saved draft; `wizard` opens the guided flow.
The lower-level draft commands also accept `--name` and `--home` instead of
`--directory`. Existing explicit configuration and draft paths remain valid.
When both `--name` and `--config` are supplied, they must select the same bundle.

Before requesting another invoice, the wizard reads canonical admission for the
provider public key. An admitted provider receives no new invoice or permit.
The ledger verifies each later publication independently. An unavailable or
revoked canonical admission read does not become permission to pay another fee.
The wallet, peer, bridge and payment registration remain shared. Each setup keeps
its own managed child name, runtime and worker directories, locks, journals,
capacity groups, route IDs and cumulative probe budget. Managed controllers use
the shared bridge and do not bind another HTTP port or install another OS service.
If separate dashboard processes are needed, assign each an explicit unused
loopback `--bind` address. Per-model concurrency and probe allowances apply to
that setup, so allocate them with the upstream account's total limits in mind.

The interactive wizard exposes these explicit steps:

| Action | Meaning |
|---|---|
| `c` Connect; `d` Discover; `s` Select/price | Review the saved connection, request bounded listing, or save exact choices. Listing is not a probe. |
| `k` Check; `p` Probe | Check local structure, then separately review and authorize one request within the retained cumulative allowance. |
| `a` Admission facts | Read fresh canonical registration and operation-sequence facts; unavailable is not unpaid. |
| `i` Invoice/create; `t` Status; `f` FIAT checkout | Create/recover the original invoice, reconcile it, or request checkout. The CLI does not send a transfer. |
| `v` Review publication; `u` Publish | Review the exact initial create/join and offers, then explicitly sign/submit it. |
| `e` Review new rates; `z` Publish rate review | Edit USD prices for the existing submarkets, then confirm the retained offer-only plan. Sequence and offer revisions come from fresh canonical reads. |
| `r` Recover probe; `o` Recover publication | Reconcile the original retained work; no new probe or payment identity. |
| `g` Review Run; `b` Begin Run; `h` Reconcile Run | Review the generated controller, explicitly install it, or inspect that original child. |

Payment instructions and a checkout return are not payment confirmation. Status
must reconcile the same invoice, and canonical publication must confirm the exact
operation before Run. An admitted result with a separate financial `review_code`
retains its admission history while exposing the review; do not erase that history
or treat the flag as a new fee or automatic revocation.

## Configuration and identity

`FlowConfig` is an owner-only JSON file (0600, no symlink). Its fields are:

- `schema_version: 1`, `directory`: existing owner-only setup directory (0700).
- `profile`: the full `ProfileInput` accepted by `setup prepare`. Inside that
  object, its own `profile` field is normally
  `{"kind":"standard","endpoint":"openai_chat_completions"}` (or
  `openai_completions`, `openai_responses`, `mayhem_decisions`).
  Network, provider public key, connection reference,
  limits, exact create/join market declaration, capacity group, rails, all prices,
  sequence and settlement policy remain explicit operator choices.
- `probe_plan`: protected existing `ProbePlan` path, or null. It binds the request,
  finite allowance, installed worker and **existing shared** capacity authority.
- `peer_rpc`: configured trusted Core peer RPC base, or null.
- `admission_origin`: trusted admission API **origin**, or null. HTTPS is required
  except explicit literal loopback HTTP fixtures. Null uses the release-bound
  mainnet origin only when the network ID and both bootstrap keys match official
  mainnet. This also applies when opening an existing saved configuration; the
  file is not rewritten. Explicit origins are validated and preserved.
- `run`: optional protected runtime handoff settings, absent/null when disabled.
  `{ "template": "/private/runtime-policy.json", "wallet_password_file": null }`.
  The password field is a protected **file reference**, using the existing wallet
  password file; it defaults to `<home>/secrets/wallet-password` when present.
  The template contains `schema_version:1`, existing managed `bridge`, `health`,
  `limits`, optional `tokenizer`, and explicit `allow_recovery_probes` fields.
  No offers, price maps, adapter/recipe snapshots, routes or budgets are entered
  again: they come from the exact published draft and existing probe plan.
- `declaration_registry`: optional trusted registry origin/settings for signed
  data-handling declarations; see [DATA_HANDLING_SETUP.md](DATA_HANDLING_SETUP.md).
- `timeout_ms`: 1 through 10000 for discovery/admission reads. Probe execution
  retains its separately bounded existing plan timeout.

Relative private paths resolve against the protected configuration file. The
browser cannot choose paths, hosts, credentials, a worker or an arbitrary body
to sign. Configuration loading only reads protected metadata; it does not resolve
upstream credentials or contact services. Payout, wallet custody and managed
runtime configuration stay with their existing components. Do not put secrets in
command arguments or profile/recipe JSON.

```sh
mayhem provider proxy setup wizard --config /private/wizard.json
mayhem provider proxy setup wizard --config /private/wizard.json --inspect
mayhem provider proxy setup wizard --config /private/wizard.json --action-file /private/action.json
```

The interactive path prompts for model, new-market display label/slug, context,
concurrency, membership/offer revisions, accepted rails and every signed price
unit. The simple rail editor narrows each offer's existing rails. First-time
create/join selection is guided as described below. Later changes to
protected endpoint/identity configuration use the explicit profile interface;
neither aliases nor discovered labels become canonical proof.
Unattended actions use strict `FlowAction` JSON in an owner-only bounded file.
Each mutation carries the current retained revision; a stale client fails. The
same wallet locator/cache is used by existing CLI commands. Read/check actions do
not unlock a wallet. Enrollment signs only the existing scoped challenges;
publication signs only the exact acknowledged `plan_digest`.

## Guided first setup without configuration JSON

`mayhem provider proxy setup init --name llama --home <existing-private-home>` creates the
named standard-profile bundle under `<home>/proxy-setup/<name>`. It reuses the saved
Core peer/bridge, canonical network checks, existing wallet and installed worker.
It does not start/reconfigure Core, the supervisor or a model server. The parent
home must already be owner-only. An existing bundle is always retained: resume
its `wizard.json` rather than initialize another capacity store.

The prompts collect an API base directory URL, protocol endpoint, protected
bearer-key reference (or explicit no authentication), upstream model, served
context, shared concurrency, rails and every exact price unit. Canonical family
and compatible market pages support either creating a new market in an enabled
family or joining an exact existing market. Review reads the provider operation
sequence; final save rechecks it and the selected canonical descriptor. A failed
read never becomes an empty catalog. Creating an already-existing exact descriptor
is refused; select that market through join instead.
Public HTTPS is the restricted network choice. Local/private endpoints require
explicit CIDRs and explicit permission for plaintext HTTP; no scanning or
destination inference occurs. The standard profile does not certify that every
claimed upstream operation or optional capability works.

Use `--api-key-file` for an existing protected key reference. There is no raw-key
argument or echoed key prompt. The shared factory additionally accepts a
nonserializable, zeroizing write-only credential from the local dashboard
form. Its output contains only a protected reference. Credentials never enter
recipes, reviews, ledger declarations or diagnostic errors.

LLM profiles require `--tokenizer-file` or an explicitly selected protected local
`tokenizer.json`. The factory validates and imports a digest-pinned private copy;
it never downloads or guesses tokenizer/model identity. The tokenizer measures
generation speed, not billing. Decisions requires no tokenizer. The guided
probe is a short streaming greeting for LLMs or one typed decisions question.
The operator chooses the cumulative attempt/cost allowance, per-attempt upper
estimate, deadline/output bound and whether targeted recovery may use the same
allowance. Creation sends no probe; the existing wizard separately requests
permission for its exact retained probe plan.

Charging outcomes, checkpoints and hold-expiry behavior require explicit choices;
no financial policy, fee, receiver or FX rate is invented. `--admission-origin`
overrides the release-bound mainnet admission service. On other networks,
omission leaves enrollment unavailable. `--restart-password-file` retains an
existing protected wallet password reference (otherwise the existing `<home>/secrets/wallet-password` is
used when available). No new wallet or payout identity is created.

The `bounded_single_connection_v1` resource preset generates runtime policy:
1 MiB request/4 MiB response bounds, 16 choices/64 tools/questions/options,
bounded decoder buffers, one route with the chosen concurrency, a 60-second
health evidence lifetime, existing refresh scheduling and the existing minimum
5 native tokens/second for LLM health. These are local resource/monitoring
settings, not measured upstream capacity or inference-duration limits. The
operator explicitly chooses local completed-journal retention; this makes no
claim about upstream data retention. Exact generated runtime configuration is
reviewed again before Run. Existing expert configuration remains available.

The factory writes a fresh owner-only staging directory, validates the generated
Flow/Profile/Connection/Probe and complete managed configuration, fsyncs, and
renames the whole bundle under a stable parent lock. Invalid input leaves no
published bundle; concurrent creators have at most one winner. It never opens
a capacity database or alters another setup. Tokenizer validation may launch the
contained local worker; this is not an upstream probe or a serving controller.
The shared wizard then handles
discovery, checks, admission, publication and Run with their existing revisions
and explicit confirmations. There is no automatic publication or payment.

### Payment registration after admission

Paying the admission fee and publishing an offer do not themselves create a
provider payment registration or verify payout destinations. A fresh proxy
identity needs these even when the same machine already has a different native
provider wallet. Do not pay a second admission fee or join a native enclave to
solve this prerequisite.

Use the existing protected wizard configuration and the exact admitted wallet:

```sh
mayhem provider proxy setup payment-registration --config /absolute/private/wizard.json --expected-revision 13 --keypair /absolute/private/keypair.json
```

This refreshes authenticated canonical admission and reports the current rules,
selected rails and payout observations. It writes no ledger transaction. Use the
returned draft revision for the next action. After reviewing the rules, repeat
with `--submit --accept-rules-hash <reviewed-hash>` to submit missing consent,
register the admitted identity and enable its selected rails. Existing accepted
rails are retained, including rails used by native offers. Unpaid, revoked,
disabled, mismatched-wallet or stale-configuration requests fail before a ledger
write. The original invoice, entitlement and publication remain intact.

This command never selects or rotates a payout destination. Use the existing
`provider payout` and `provider stripe` commands with a home configured for the
same provider identity to complete or refresh verified payout bindings. Reuse
existing destinations where intended. A readiness observation is not an inference
test; the managed controller still checks canonical payment readiness and real
upstream health before advertising capacity.

On Unix, draft and bundle-creation locks are explicitly released when their
owning operation ends. Merely closing a descriptor can leave a `flock` held by
an inherited child descriptor until exec or exit. The protected lock file and
nonblocking mutual exclusion remain; another active owner still returns Busy.
This release does not add waiting, retries or changes to capacity databases.
The regression test retains a duplicate in a real child, verifies reopening
before that child exits, and checks that the replacement owner stays exclusive.
See the [flock descriptor and release semantics](https://man7.org/linux/man-pages/man2/flock.2.html).

The authenticated dashboard connects its initial form to this same factory.
Start it with `mayhem use --proxy-setup` and the host-only options described in
[SETUP_DASHBOARD.md](SETUP_DASHBOARD.md). Its existing exact-origin/session/CSRF
guards expose no path or credential readback. `--proxy-setup-config` resumes an
existing bundle and is mutually exclusive with first-time `--proxy-setup`.

Focused local checks:

```sh
cargo test -p mayhem-proxy --test setup bootstrap
cargo test -p mayhem-cli --bin mayhem proxy_provider::setup::bootstrap::tests
```

## Existing dashboard integration

```sh
mayhem use --proxy-setup-config /private/wizard.json --bind 127.0.0.1:11435
```

Use the normal printed provider-dashboard session link, then **Open proxy setup
wizard**. This requires the normal loaded wallet to match the profile provider.
It is disabled by default and startup refuses nonloopback binds. The configured
literal IP and port must match the actual listener, Host and mutation Origin;
`localhost` aliases, reverse-proxy origins and wildcard binds are not accepted.
It adds no listener and no second wallet-password prompt. A provider bootstrap
link opened on an alternate hostname redirects to the configured origin before
consuming the one-use session. Already established alternate-host cookies are
not transferred; the page explains the canonical-origin session requirement.

Routes under `/mayhem/dashboard/provider/setup` share the existing per-process
session and no-store/CSP/frame protections. The action route additionally
requires a fresh per-process CSRF token, exact Origin and JSON before consuming
its at-most-64-KiB body within five seconds. There is no cross-origin CORS grant. Restart invalidates
session and CSRF credentials, while the exact retained draft survives.

Invoice display shows the required, verified, missing and excess amounts in the
original rail's units (FIAT minor units; crypto base units), exact receiver,
network/chain/token and quote expiry. It is a **last authenticated snapshot**, not
live confirmation. Explicit status reconciliation recovers the same invoice.
Checkout URLs are returned only to the requesting session and removed from the
retained projection. Browser checkout return never marks a payment successful.
Enrollment actions do not send a fee transfer, issue a permit, register a native
provider or append a ledger operation. The separate Publish action submits only
the exact reviewed proxy registry operations. Existing service/canonical policy remains authoritative. Cached
permits still undergo the original exact provider/network/operation and canonical
validation before publication. Reconcile the original invoice with the admission
service for an expired permit; never create another invoice merely to retry.
Renewal and collection remain service/canonical decisions.

A changed probe file invalidates the reviewed probe-plan digest. The probe always
uses existing shared capacity and the approved monitoring allowance. Exhaustion or uncertain
work cannot become a successful observation or reset the allowance. Publication
requires an explicit review and separate confirmation; recovery reconciles the
original retained operation rather than creating another identity/fee.


## Reviewed managed Run

Run requires a current structurally checked draft, an actual protocol-validated
probe, and the exact publication confirmed by the canonical peer. Its capacity
file must already be the existing managed `state_dir/capacity.redb`. Preview
validates the full generated configuration and protected connection/bridge/
tokenizer references without opening a capacity authority or dispatching work.
The original connection fingerprint, route, group, physical constraints and
cumulative probe policy are retained. A template cannot substitute other offers,
rates or an adapter. Setting `allow_recovery_probes` authorizes only the exact
existing probe request within the same reviewed policy. Recurrence requires an
explicit renewal interval.

The CLI has **Review Run**, **Begin Run**, and **Reconcile Run** actions. The
existing authenticated dashboard has the same controls. Unattended action bodies
are `{"action":"run_plan","expected_revision":N}`,
`{"action":"start_run","expected_revision":N,"plan_digest":"…"}`, and
`{"action":"recover_run"}`. Start requires explicit acknowledgement of the
reviewed plan. The content-addressed owner-only managed configuration and original
Run intent are fsynced before any supervisor installation request.

An existing running mayhemd with authenticated exact-child inspection is a Run
prerequisite; the wizard does not start a second supervisor. The host reuses its
existing wallet locator, password-file reference, normal
wallet helper, fixed local mayhemd origin and authenticated control token. The
stable child name remains one controller per wallet and network, matching
`provider proxy add`. The generated child command uses hidden supervised config
pinning; every restart verifies the full canonical config digest and exact
connection fingerprint before opening any stores. A missing, empty or unrelated
capacity database is rejected instead of re-created. The original database's
exclusive lock prevents two controllers, and its used probe counters/retained
leases are never reset. Fresh health and canonical registration still gate
presence and admission after restart.

Authenticated `POST /children/inspect` accepts only an exact child name and
expected canonical full-child-config hash. It returns `missing`, `nonpersistent`,
`mismatch`, or `matched` plus sanitized process lifecycle. It exports no argv,
environment, paths, credentials, or actual configuration. Its durable exact-name
lookup does not scan other children. Config equality includes all daemon defaults,
fixed binary/wallet/config references and the managed config digest.

A lost installation ACK is reconciled by inspecting that original identity. A
matched persistent child may be stopped, restarting, or running; none of those
states attests capacity. Recovery never installs/replaces a child, changes the
retained plan, reloads the editable runtime template, or creates a new budget.
A missing child requires another explicit Start of the same acknowledged plan;
a conflicting child requires operator reconciliation, not automatic removal.
An edited draft cannot replace a previously retained Run. A confirmed commercial-only publication keeps that original child; other execution changes still require explicit lifecycle reconciliation.

The first Run plan remains immutable for this draft directory. A commercial-only
publication leaves its controller identity, capacity store and probe allowance
unchanged. Provider-owned presence reads follow the latest canonical rates for
that same offer slot; paid requests and accepted jobs retain their exact offer
bindings. Other runtime reconfiguration is not an automatic remove/re-add.

## Change the context of a published setup

Core v0.2.325 adds a CLI action for the same provider, model, endpoint and
market. The context limit covers **input and output together**, including
template tokens. First verify the new limit at the upstream with enough
room for a reply. The wizard runs a short protocol probe, which does not
establish the maximum usable window.

Keep the existing setup directory, wallet, peer and worker paths. Use the same
home and wallet options as before. Update the CLI and configured proxy worker
together. For a manually configured wizard, replace `--name my-model` with
`--config /absolute/path/to/wizard.json` throughout.

1. Preview the change while the current controller is running.

   ```sh
   mayhem provider proxy setup context --name my-model --tokens 65536
   ```

   Review the provider, market, old and new contexts, controller and exact
   operations. The preview checks the current membership, rates, endpoint
   policy and offer revisions. It rejects unsupported brackets, conflicting
   slots or a different published configuration. Only the matching provider
   and market are in scope. An old `ctx8192` slot becomes `ctx65536` while
   any retained smaller slots are reissued for the new membership.
   Registration, settlement policy, payout bindings, rails, rates and
   monitoring usage stay in place. There is no new admission fee.

2. At an idle handoff, replace `DIGEST` with the preview's
   `acceptance_digest` and run the two commands below.

   ```sh
   mayhem provider proxy setup context --name my-model --tokens 65536 --accept DIGEST
   mayhem provider proxy setup wizard --name my-model
   ```

   Acceptance retires only the matching managed controller and saves a
   local draft. This provider will be unavailable until the new Run starts.
   Leave the upstream model server and peer running. Avoid simultaneous
   publications from the same provider wallet.

3. In the wizard choose **p** and confirm with `probe`. Choose **v** and
   check the order **withdraw_offer → update_membership → set_offer**.
   The withdrawal keeps older buyers from pairing an obsolete slot with
   the new membership. Choose **u**, review again and type `publish`.
   Wait for `canonical_operations_confirmed`. Do not use a new join,
   offers-only publication or another checkout.
4. If the preview flagged existing data-handling declarations, review and
   sign them for the new membership with **j**, then **y**. Review the
   replacement Run with **g**, choose **b** and confirm with `run`.
   Check `mayhem provider proxy doctor --name my-model` for fresh throughput
   evidence and an advertised free slot. Refresh the buyer catalog and
   verify the new context. The market ID stays the same. A client pinned
   to the exact old `proxy/offer/…` ID must select the replacement slot.

**Recovery.** Before signing, preview and accept the original token count to
cancel an unsigned edit. Review the probe status and restart the original Run
in the wizard. If a probe was interrupted, use **r** first. After submission,
use **o** in the same wizard to resume the saved signed operations. Never
delete the draft, replay a new join or generate a new permit to recover a
partially published change. After confirmation, reducing context is another
reviewed change with new revisions.

## Recover a missing controller database

Core v0.2.332 adds `mayhem provider proxy setup recover-controller` for a
published, managed setup that has lost its current `capacity.redb`. Use normal
Run reconciliation for a missing supervisor acknowledgement when the database
is intact. If a database exists, even an empty or damaged one, preserve it and
investigate before proceeding. Never delete or rename a database to qualify
for this command. Never copy a stale database into the active location.

### Prepare and verify

- Keep an offline copy of the complete setup and runtime directories, including
  any older databases, journal and monitoring files. Restore the last published
  draft, original wallet, retained Run and its pinned configuration, templates
  and connection references at their original paths. Use the same Core home
  and local supervisor address. Upgrade the CLI, configured worker and
  supervisor together. Keep the peer synced and the supervisor reachable.
- Permanently retire the original controller and disable its automatic restart.
  Establish that the old host cannot use your credentials and that its upstream
  jobs and probes have ended. A dead tunnel, stale heartbeat or expired payment
  alone cannot prove this. If keys could be compromised, stop here.
- Collect the accepted-terms digests from **every** buyer since the last
  trustworthy reconciliation, including direct buyers and older membership
  revisions. Include any earlier unresolved work. A retail gateway can account
  only for its own purchases. If you cannot establish coverage, keep the
  controller stopped and resolve the gap with the relevant buyers.
- Prepare one private JSON file with the exact current provider public key,
  market ID and published membership revision. Replace all example values.
  Use lowercase 64-character hexadecimal digests. Omit duplicates and keep
  the file owner-only (mode 0600 on Unix). No wallet secrets belong in it.

```json
{
  "schema_version": 1,
  "provider_pubkey": "<provider public key>",
  "market_id": "<market ID>",
  "membership_revision": 2,
  "accepted_terms": ["<accepted terms digest>"]
}
```

The list may be empty only after independently establishing there are no
applicable reservations. Core also reads unfinished entries from a disposable
copy of the retained route journal, if present. It handles at most 256 distinct
reservations and a journal up to 512 MiB. Never split the inventory or omit
entries to bypass a limit. Ask for assistance if a bound is exceeded.

### Preview and accept

Use the usual home, keypair and protected wallet password file options on each
command. A custom wizard can use `--config /private/wizard.json` instead of
`--name my-model`.

```sh
mayhem provider proxy setup recover-controller --name my-model \
  --inventory /private/reservations.json
```

Preview checks the provider wallet, retained Run, supervisor state, canonical
offers and payout policy. Core asks the peer for the signed outcome of each
known reservation. Open, missing, mismatched and unverifiable records block
recovery. Reconcile them with the buyer. This command never dispatches, settles
or replays an old request.

Check the context, rates, revision, operations and count of verified closures.
A matching monitoring snapshot supplies a lower bound on cumulative usage.
Without one, only retained probe evidence is available. The exact lost count
cannot be reconstructed. Core withholds the unverified remainder of both
the old attempt allowance and the cost cap. It never credits a new burst.
An approved zero-cost renewal can resume after one interval. For finite or
metered monitoring, include `--new-probes N` on **both** commands and review
the additional attempts and absolute cost ceiling before accepting.

After verifying retirement and inventory completeness, repeat the preview
command with its exact `acceptance_digest` and both confirmations.

```sh
mayhem provider proxy setup recover-controller --name my-model \
  --inventory /private/reservations.json --accept DIGEST \
  --confirm-retired --confirm-inventory
mayhem provider proxy setup wizard --name my-model
```

Acceptance archives the prior draft, retires only the matching stopped child
if present and commits a private replacement directory through the draft.
Old journals stay in place. No publication or payment occurs at this step.
If interrupted, inspect the same setup. If the original draft is still
current, preview again. If the replacement draft is present, continue in the
wizard. Keep all recovery records and avoid concurrent edits.

### Return to service

Wait for the first renewal if indicated. Run a fresh probe with **p** and
preview with **v**. Confirm **withdraw_offer → update_membership → set_offer**
for the existing market, context and rates. A new membership revision fences
the retired Run. The original registration and payout binding remain in place.
Stop on any unexpected join, admission, checkout or price change. Publish
with **u** and wait for `canonical_operations_confirmed`. Use **o** to resume
an interrupted publication. If the preview flagged prior declarations, review
and sign them with **j**, then **y**. Review the replacement Run with **g**
and start with **b**. Check `mayhem provider proxy doctor --name my-model --json`
and have a buyer verify the same market, fresh heartbeat and a free slot.
Never roll back to the previous controller after accepting recovery.

## Change rates without changing the original purchase

Use **e Review new rates** in the resumed CLI wizard, or **Change rates in this
market → Review new rates** in the dashboard. Enter exact USD prices for the
existing billing units, request fee and minimum session. This path preserves the
market, membership, rails, endpoint, metering units, model, connection, resource
limits and settlement policy. It requires the current configuration's completed
publication. Use the separate reconfiguration path for other changes.

Review reads fresh admitted-provider state and the current same-slot offers from
the configured trusted Core peer. It derives the next canonical operation sequence
and each slot's next offer revision, including unequal existing revisions. The
bounded retained proposal shows old and new terms; reviewing it does not alter
the draft, sign, collect a fee, probe or restart inference.

Use **z Publish retained rate review** or **Publish reviewed rates** to confirm.
Before a new submission, setup rechecks the exact sequence and offer baseline. A
concurrent publication invalidates the review; refresh and review the new facts.
Only `set_offer` operations are signed. The existing entitlement is reused: no
replacement market, membership, invoice or permit is created. Original probe
identity, evidence and cumulative accounting survive the commercial-only update.
The running controller adopts canonical rates through its existing presence read;
Run inspection/recovery retains the original immutable installed child.

Unattended actions use the same strict shared flow:

- `rate_plan`: `expected_revision` and `choices` containing each existing `slot_id`,
  exact `rates`, decimal-string `per_request_au` and `min_session_au`. Obtain
  current slots from `rate_choices` in `wizard --inspect`; never invent them.
- `publish_rates`: current `expected_revision` and the retained `plan_digest`.

The action wire uses exact AU strings; the interactive forms convert USD at
18 decimal places without floats or rounding. Sequence, revisions, membership,
rails and private paths are not accepted as rate choices. A pending signed
publication must be recovered before another rate edit. After a lost response,
refresh the existing wizard and use the retained rate confirmation or **Recover
original publication**. If the local draft write completed before submission,
the retained proposal offers the same recovery. Do not create a second invoice,
controller or allowance. Accepted work keeps its original signed prices; native
price-floor commands do not change proxy rates.

The expert `prepare` / `check` / `publication-plan --offers-only` / `publish
--offers-only` interface remains available for explicitly authored profiles. It
requires explicit canonical sequence and offer revisions; the guided rate flow
performs those reads and derivations instead.

## Read health for the correct controller

**Reconcile Run** reports the exact persistent child and its running/restarting/
stopped state. It does not establish fresh upstream readiness or capacity. The
provider controller starts with unknown health and needs current canonical
registration plus fresh route evidence. LLM speed uses the approved tokenizer;
a successful short probe can still have insufficient speed evidence. Only an
explicitly enabled recovery-probe policy can spend more of the existing probe
allowance when evidence expires.

`mayhem provider health` describes the native lane. There is no `provider proxy
health` subcommand or public `/v1/proxy/health` endpoint. The foreground proxy
controller prints one final bounded health summary on exit. In a separately
configured proxy gateway, authenticated `GET /v1/proxy/offers` and exact offer
details expose `availability: {status, observed_at_ms, expires_at_ms}` for that
gateway's own control instance. Another process's catalog or heartbeat does not
make this one ready. A directory read does not subscribe unobserved markets or
reserve capacity; `checking`, `heartbeat_missing`, `stale_evidence` and
`controller_conflict` must remain visible. See [DIRECTORY.md](../DIRECTORY.md)
and [PRESENCE.md](../PRESENCE.md).

`mayhem provider proxy catalog status --config PATH` reads a stopped controller's
cache; it is not live health. Do not open a second owner against the running
controller's database. Native `/v1/models` visibility and a running process are
also insufficient proof of proxy readiness.

## Platform and acceptance limits

Protected setup and managed configuration use platform filesystem checks, not a
permission override. The exercised complete guided CLI/dashboard/Run path is
macOS. Native Linux ARM and x86_64 worker/tokenizer isolation have separate
acceptance evidence; that does not prove complete fresh installation and managed
Run. Linux startup needs supported seccomp and procfs and fails closed when
containment cannot be installed. Emulation alone is not proof.

On Windows 11 x86_64 build 26300, native protected storage and actual bundled
decoder/tokenizer checks pass. Complete installation, mayhemd/Run, other Windows
versions and ARM64 remain separate acceptance requirements. Packaging executable
files or cross-compiling cannot establish those claims. Never fall back to an
uncontained worker or weaken file protection.
See [WORKER_CONTAINMENT.md](WORKER_CONTAINMENT.md) and
[TOKENIZER_ISOLATION.md](TOKENIZER_ISOLATION.md) for the exact boundaries.

Local fixture tests establish the documented state/recovery behavior. They do
not establish live payment collection, issuer activation, production networking,
remote model identity or OS support beyond the host actually tested.

## Local validation

```sh
cargo test -p mayhem-proxy --test setup flow::
cargo test -p mayhem-gateway --lib proxy_setup::tests
cargo check -p mayhem-cli --bin mayhem
cargo test -p mayhem-proxy --test setup 'run::'
cargo test -p mayhemd exact_child_inspection_http_auth_lost_ack_and_restart
# Explicit local binaries, synthetic encrypted wallet and loopback fixtures only:
cargo build -p mayhem-cli --bin mayhem -p mayhemd --bin mayhemd
MAYHEM_SETUP_CLI_BINARY="${CARGO_TARGET_DIR:-target}/debug/mayhem" \
MAYHEM_SETUP_DAEMON_BINARY="${CARGO_TARGET_DIR:-target}/debug/mayhemd" \
cargo test -p mayhem-proxy --test setup run_cli_real_supervisor_publication_restart -- --ignored
```

The focused setup test uses a credential-free loopback model-list endpoint and
actual isolated worker for its one explicitly budgeted probe. Dashboard tests use
a real loopback HTTP listener and synthetic wallet to check session, Host,
Origin/CSRF, pre-body rejection, private projection, CAS and restart boundaries.
An ignored, short-lived `local_browser_and_cli_fixture` test is available for a
local coordinator through `MAYHEM_SETUP_BROWSER_READY`; it has no financial service
or real upstream configuration and is not a deployment entry point.

The opt-in CLI Run acceptance archives the committed Intercom asset source into
its disposable directory, seals that fixture using the existing release-identity
test algorithm, and runs normal startup verification. It does not modify the
shared release seal or disable verification. The actual encrypted synthetic
wallet helper, CLI and mayhemd are exercised; canonical publication is the local
contract fixture and SC-Bridge is a bounded loopback protocol double. This is not
production relay/fee collection evidence.

For a historical contract-version error during first sync, see
[recovery without deleting state](../../../PROVIDING.md#recovering-an-interrupted-first-sync).


## Monitoring recovery

A healthy upstream can still have **zero** advertised slots. Check whether
the latest signed heartbeat is fresh, then look for current health and, for
chat, measured streaming speed. A fresh heartbeat alone cannot grant capacity.
Core 0.2.322 samples the guest's current UTC when signing each heartbeat.
See [signed availability](../PRESENCE.md#evidence-and-timing) for clock checks.

### Live checks

Version 0.2.323 adds bounded, private monitoring snapshots. Use the existing
home and setup name. For explicit wizard files substitute `--config PATH`.
For a direct Serve controller use `--managed-config PATH` and inspect the
`routes` map. No check below starts a probe, opens the live capacity store,
or requires a restart.

```sh
mayhem provider proxy health --name NAME --json
mayhem provider proxy doctor --name NAME --json
mayhem provider proxy setup probe-budget --name NAME
```

A successful read may describe an unhealthy controller. Inspect the returned
status and reason. A snapshot is specific to its Run configuration and expires
after 15 seconds. The controller coalesces updates to one file approximately
every five seconds. Compare local `free_slots` with `advertised_free_slots` from a current signed
publication. Multiple offers sharing a route do not add slots. Compare
`heartbeat_remaining_ms` and `throughput_remaining_ms` to distinguish a
current heartbeat from expired speed evidence. Buyer delivery requires
independent verification.

| Observation | Action |
| --- | --- |
| Missing, stale, future-dated or changed snapshot | Check the active controller, release, setup path, permissions and UTC. Wait for a current report. |
| Disconnected or no fresh local publication | Check peer connectivity, canonical offer, payment binding and clock. Verify buyer receipt independently. |
| Busy or probe running | Wait for that work to complete. Avoid repeated tests. |
| Missing or stale speed | Check actual streaming and tokenizer data. A short completion can leave speed unmeasured. |
| Retained work | Verify the original outcome before any operator recovery. |
| Renewal pending | Check `retry_after_ms` and the next observation. This is eligibility to try, never a guaranteed readiness time. |
| Attempt or cost limit | Review `used_attempts`, `remaining_by_budget`, allocated cost and the operator-approved policy. |
| Ready | Confirm the exact seller and rail from a buyer, including after an idle evidence window. |

### Choosing an allowance

The initial check and recovery share a connection's allowance. Omitting
`renew_every_seconds` preserves the old cumulative limit, including on upgrade.
With five attempts and one check per minute, setup and monitoring together
cover roughly five minutes. Restarts, payments and idle time never refill a
finite grant. A healthy local completion alone does not keep a listing online.

For a **no-charge upstream**, use zero estimated cost and zero cost cap only
after confirming there is no upstream charge. Enable recovery and review
30-second renewal for the usual 60-second evidence lifetime. Renewal also
enables earlier refresh checks while evidence is still valid. The controller
checks for a due refresh at most every two seconds at the standard polling
interval. A 10-second probe deadline normally leaves about 15 seconds of
lead time. Real traffic can refresh the evidence instead. Slow or failed
checks, occupied capacity, backoff and retained work can still cause gaps.

The initial grant remains usable. After it is spent, at most **one** further
reservation becomes eligible per interval (15 to 86,400 seconds) measured
from the last reservation. No missed checks accumulate. The active process
uses elapsed time and persists the reservation timestamp across restarts.
Old exhausted grants without a timestamp permit one immediate check only
after explicit renewal consent. The interval is a rate limit, not a timer
that sends a request regardless of need.

Metered probes reserve the approved per-attempt upper estimate at reservation.
The **absolute** lifetime cost ceiling always applies. For example, 30,000
micro-USD at 5,000 per probe covers six attempts total even with renewal.
A million micro-USD equals one USD. Configure a conservative estimate based
on the upstream's price. An external service bills under its own terms.

### Changing a retained Run

1. Check live health first. Only use `setup probe-budget --name NAME --usage`
   for offline inspection with the matching controller stopped. It opens the
   store exclusively under its restart fence. Keep the same wallet options.
2. With recovery already enabled, preview recurrence without changing the
   initial grant or spending cap.

   ```sh
   mayhem provider proxy setup probe-budget --name NAME --renew-every-seconds 30
   ```

   Use `--renew-every-seconds 0` to disable recurrence. Omitting this option
   preserves the existing setting. To raise a finite limit, preview
   `--max-attempts TOTAL` or `--max-cost-microusd TOTAL`. Both are absolute
   totals. The original per-check estimate remains fixed. No preview sends
   a probe, makes a payment or stops a controller.
3. Review current and proposed terms. Only with approval and at an idle
   handoff, repeat the exact preview with `--accept DIGEST` using the returned
   `acceptance_digest`. This retires only the matching supervised controller.
   A changed draft or stale digest requires fresh review.
4. Open `mayhem provider proxy setup wizard --name NAME`, review the
   replacement Run with **g**, then **b** and confirm with **run**. Keep the
   original template, admission, published offer, payout bindings and state.
   Check live health and buyer visibility again.

For manual Serve, review the existing connection's `probe_budget` and route
recovery configuration. Add `"renew_every_seconds": 30` to the budget only
with consent. Remove the field to disable renewal. Preserve the same group,
store and per-attempt cost. Restart only the affected controller when idle.

A completed synchronous health-check response can fail validation without keeping
its execution slot occupied. Core 0.2.307 retains transport completion separately
from output validity. Invalid output still fails the health check; it does not
certify availability, create a customer receipt or refund monitoring allowance.
The next probe follows the existing backoff and budget.

An incomplete stream, lost connection or asynchronous job acknowledgement is not
proof that upstream execution ended. Retained uncertain probes require independent
verification of the original upstream before operator recovery. Stop only that
proxy controller, inspect `mayhem provider proxy recovery-status --help`, then use
`mayhem provider proxy resolve-recovery-probe --help` for the exact confirmation
fields. Preserve the existing configuration, wallet and state directory. Restarting
alone does not clear a retained probe; never erase a store to clear one.

Set `MAYHEM_PROXY_DIAGNOSTICS=1` in the controller's environment to record bounded
`proxy_probe_failure` metadata. Each process emits at most 64 such records, with
probe/route IDs, fixed failure categories and execution-end status. It records no
prompts, responses, credentials or arbitrary upstream messages. Unset the variable
and restart the controller to disable it. The limit is shared across its routes.

## Settlement policy recovery

A published offer can have no heartbeat even when the upstream model is healthy.
The message **Proxy offer state: settlement policy is not enabled** refers to
the charging terms the running controller requested from its peer. Stripe
registration and payout currency are separate checks. Keep the existing setup,
admission and payment registration. Do not send a second fee.

Install Core v0.2.321 or newer with its matching worker and assets. Check
`mayhem --version` in the same home used for serving. An upgrade never accepts
new charging terms for the operator.

### Named wizard or dashboard setup

1. Run `mayhem provider proxy setup list` and select the name of the affected
   provider. Replace `NAME` in the commands below. Use the same `--home` throughout
   if you have a custom home. An explicit `--config /path/to/wizard.json` can
   replace `--name NAME`.
2. Run `mayhem provider proxy setup settlement-policy --name NAME`. This prints
   the current and platform policies, provider, market and any controller that
   would stop. It sends no payment and starts no model.
3. If the hashes match, leave the policy alone. Confirm which managed file
   the running process actually uses, check its hash as described below, and
   check local peer synchronization. Share only the two policy hashes, Core
   version, public offer ID and UTC error time with support.
4. If they differ, review the terms below and wait until the listed controller
   is idle. Only if you accept, replace `DIGEST` with the exact
   `acceptance_digest` from step 2 and run
   `mayhem provider proxy setup settlement-policy --name NAME --accept DIGEST`.
   Use the same wallet locator as the original wizard. Do not use the platform
   hash in place of the acceptance digest.
5. For a published setup, open `mayhem provider proxy setup wizard --name NAME`.
   Review the new Run with **g**, then choose **b** and confirm the exact
   controller with **run**. Keep the model server and peer running. An
   unpublished setup can continue from its existing step.

For a published setup the repair checks the exact offers and terms against
the original peer before retiring the matching supervised controller. A
different controller, an unfinished publication or a failed check prevents
replacement. The original signed operations, rate schedule, probe allowance
and accounting stores stay intact. If interrupted, repeat the inspection
before taking any further action. A matching policy with a stopped controller
only needs the reviewed Run step.

### Standalone controller

For `mayhem provider proxy serve` or `mayhem provider proxy add`, use the exact
provider configuration passed to that command. Inspect it with
`mayhem provider proxy setup settlement-policy --managed-config PATH`.
This mode is read-only. For an independently managed file, review the terms
and, if accepted, copy the reported `platform_policy` object into only the
affected route's `settlement_policy` field. Preserve private file permissions
and all other settings. Recheck the file and restart only that idle provider
controller through the existing supervisor. Never edit a generated
`wizard-managed-*.json` file. Use the original named wizard for those.

### Current mainnet terms

Verified usage may be payable for complete, partial, cancelled and valid
model-refusal outcomes. Transport and authentication failures do not count as
model refusals. Running financial checkpoints are disabled. Expired uncertain
attempts release only their unfinalized exposure and block a blind retry.
The exact policy is in the
[commercial reference](../../../config/proxy/platform-commercial-policy-v1.json).

Before announcing a listing, check for a fresh heartbeat for that specific
offer and verify a small authorized buyer request through settlement.
