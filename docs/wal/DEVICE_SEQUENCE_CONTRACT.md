# Device sequence identity contract (v2 proposal)

**Status:** design review only. No v2 protocol, frame layout, schema, client change, or code is
implemented, approved, or implied here. This document is the only file added; nothing else is
modified.
**Scope:** the client-identity proposal called **Option E** in
[IDENTITY_AND_DEDUPLICATION.md](IDENTITY_AND_DEDUPLICATION.md) §9: a per-device monotonic
`client_seq` used as a novelty proof for an identity key that is not resident in the hot index.
**Verified against:** `feat/custom-wal` @ `26518d045440fce6974fc3dc80547ce519ae9141`. The other WAL
documents cite `4646ed2`; every source reference below was re-checked at the current HEAD.
**Failure boundary:** [FAILURE_MODEL.md](FAILURE_MODEL.md) Mode R. `LocallyAccepted` is one complete
kernel-visible append, recoverable after process death on the same kernel. It is not stable storage
and not a Scylla commit.

## 1. The proposal, and the guarantee it replaces

Today a claim is a set-membership test over every scope ever admitted. The key is the exact tuple
`(project_id, sender_id, kind, destination_id, client_message_id)`, the primary key of
`message_identity` (`chat-service/src/migrations/migration.rs:102-116`;
`ClaimScope` at `chat-service/src/queries.rs:974-980`). There is no TTL
(`migration.rs:97-101`). The write is `INSERT ... IF NOT EXISTS` plus a typed read-back
(`queries.rs:1128-1177`), and the stored SHA-256 binds every scope field and the content
(`queries.rs:1023-1041`). A retry therefore does not need a novelty argument: the key is expected to
exist, and the read returns the original canonical identity.

Option E adds `device_id` and `client_seq` to the v2 ADMIT frame (`ADMIT_FIXED` 122 → 146) and keeps
`device_id → high_water` in local RAM, recovered from a mandatory `DEVICE` snapshot section
(IDENTITY §9.4, §9.4.1). If the exact key is not in the hot index and `client_seq > high_water`, the
message is admitted with no authority read.

Two corrections to the framing are needed before anything else:

1. The current design does not rely on "`client_message_id` novelty". It relies on the opposite: the
   key is assumed to exist and the LWT converges on it. E introduces the first novelty assumption.
2. The guarantee changes from unconditional to conditional. §9.5 says so; the §9.3 option table's
   "Verdict" cell does not.

Define the three things this review keeps separate:

```text
S = (project, authenticated_sender, kind, destination, client_message_id)   # exact scope, PK
B = (device_id, client_seq)                                                 # proposed witness
I = S ∪ B                                                                   # proposed "logical identity"
```

`S` is enforced by the primary key, the fingerprint, and the create-or-verify mirror. `B` is stored
nowhere today. `I` is an identity only if `B` is a function of `S`: one `client_message_id` bound to
exactly one `(device_id, client_seq)` for the life of the message. Nothing in the proposal enforces
that function, and §2.4 shows that the v2 format cannot even record it after compaction.

| Contract | Authority read on a new message | Uniqueness statement |
| --- | --- | --- |
| current / option D | one exact-PK read | unconditional, subject to authority reachability |
| E as written | none when `seq > high_water` | conditional on a client promise the server cannot check outside `R_hot` |
| E + structural binding (§2.5) | none when `seq > high_water` | conditional only for a resend that mints a new id |

## 2. What a monotonic device sequence proves

### 2.1 The proposition

Let `H(d)` be the maximum `client_seq` the authority has admitted for device `d`, advanced inside the
same complete ADMIT append that admits the message (IDENTITY §9.4.1). Then:

> **P(d, s).** If `s > H(d)`, no message has previously been admitted with sequence `s` for `d`.

The proof is a maximum over admitted values: `s` is above every admitted value, so it is not one of
them. It is sound only under five conditions:

1. `H(d)` is never lower than the true maximum of admitted sequences for `d` (no lost advance).
2. `H(d)` never regresses, including across crash, compaction, and restore.
3. The sequence space is per device and sequences are never reused for a different message.
4. Compare-and-advance is atomic with admission. The single phase-1 writer supplies this; the
   multi-writer direction (ARCHITECTURE §5) does not.
5. `d` denotes the same client installation across every message that uses it.

### 2.2 What it does not prove

`P(d, s)` is a statement about the pair `(d, s)`. Admission is a statement about `S`. Unless the two
are bound, the sequence says nothing about the message. Specifically, it does **not** prove:

- that `client_message_id` was never used, in this scope or any other;
- that the payload is new, or that the sender is the device's owner;
- that `s` was issued by the device rather than chosen by whoever holds the token;
- that `(d, s)` was not used for a different scope;
- that the message will not also arrive from a second device with a new id;
- that the scope is absent from the authority — the authority is exactly what the fast path skips.

The precise statement is the one this review must not soften: **a monotonic device sequence proves
novelty only relative to the server's known high-water for that authenticated device.** It does not
prove novelty of the `client_message_id`. An arbitrary historical `clientMessageId` can still be
replayed with a higher `seq`, and will be admitted, unless the binding
`clientMessageId ↔ (device_id, client_seq)` is stored, resident, or structurally enforced.

### 2.3 The binding gap, concretely

Take a message admitted last week on device `D` with id `X`, `seq = 5`; the authority holds
`(S_X → id_1)` and `H(D) ≥ 5`. `X` has long left `R_hot`. A client sends `S_X` again with `seq = 6`.
The hot index misses. `6 > H(D)` is true. E admits, mints `id_2`, sends a live frame, and only then
does the mirror see `(S_X → id_1)` and disagree. A correct server has no local fact that says `X`
was sequence 5; the fact was never written down.

The hot index covers this only while `X` is resident: `R_hot` is 40.97 min at 1,000 msg/s in the
546 B configuration (§9.1). Everything older is exposed.

### 2.4 Compaction destroys the only place the binding could live

The v1 `IDENTITY` payload carries the exact scope, both ids, tick, time, fingerprint, and state, and
no device field (RECORD_FORMAT §6.3). The `DEVICE` section carries only an aggregate `high_water`
per device, so after a message is sealed and its ADMIT dropped the pair
`(client_message_id, seq)` is unrecoverable even with a perfect `DEVICE` section.

The binding is durable only if the v2 `IDENTITY` payload also carries `device_id` and `client_seq`:
**+24 B per retained identity**, not per pending record. At 1,000 msg/s that is **62.2 GB per 30
days**, `IDENTITY_MAX` 482 → 506, RAM 546 → 570, and the identity budget 2,458,049 → **2,354,552**
entries (**39.2 min** at 1,000 msg/s instead of 40.97). That price is why §2.5 matters.

### 2.5 Derivation: the zero-storage binding

The binding can be made structural instead of stored:

```text
client_message_id = UUIDv5(NS_DEVICE_SEQ, device_id[16] || u64_be(client_seq))
```

The server recomputes it in O(1). A v2 frame whose id does not equal the derivation is not a
v2-bound send; it takes the authority path, where `S` is resolved exactly. Consequences:

- An old id `X = f(D, 5)` cannot be presented with `seq = 6`: the recomputation yields `f(D, 6) ≠ X`,
  so the frame is routed to the authority and deduplicated. Re-sequencing stops being possible
  without any stored mapping.
- An old id cannot be replayed from a different device either: `f(D2, s) ≠ X`.
- A v1-origin id never matches the derivation, so it can never be admitted by novelty. The
  migration hazard in §4.13 closes without a client flag.
- The id becomes a structured value, so v2 clients must derive it rather than mint random v4. That
  is a protocol requirement, not a server check the client can ignore: a random id simply never
  takes the fast path.
- The repository already mints v5 (`chat-service/src/queries.rs:960-963`), so no new dependency is
  introduced. [CONVERSATION_IDENTITY_DEFECT.md](CONVERSATION_IDENTITY_DEFECT.md) §9.3 makes the
  analogous point: a new namespace alone binds nothing, the structure in the plaintext does.

Derivation does not fix an honest resend that mints a **new** id on a new device; that is §4.7 and
it is unfixable without a per-sender authority lookup. It fixes the replay class, which is the
class an attacker controls.

## 3. Where the check runs

The smallest decision procedure that keeps `S` authoritative is:

```text
ADMIT(S, d, s, content):
  if resident(S):        exact compare → Existing | Conflict        # sequence never consulted
  else if state(d) == Known and s <= H(d):
                         authority(S)                               # cold, not novel
  else if state(d) == Known and not v2_bound(S, d, s):
                         authority(S)                               # v1-origin, legacy, forged
  else if state(d) == Known:
                         append; H(d) = max(H(d), s)                # the only novelty branch
  else:                  authority(S)                               # unknown device

authority(S): exact read → Existing | Conflict | absent → admit | unreachable → typed retryable
```

Three properties of this ordering matter:

- The sequence is checked **after** the resident compare, so a resident binding always wins
  (IDENTITY §9.4 stage 2 step 1; invariant I24).
- Compare-and-advance is one writer's critical section. Under the future multi-writer direction
  (ARCHITECTURE §5) two authorities could both observe `s > H`; the novelty branch would then be
  unsound. That is a phase-2 requirement, not a detail.
- The mirror is the only backstop for the novelty branch, and its behaviour is not benign. A local
  id that disagrees with an existing row is a mirror conflict, which IDENTITY §4 declares an
  invariant failure and fail-closed for admission; ARCHITECTURE §3 states that an identity breach
  fails new admission closed globally. A single admitted replay is therefore not "a duplicate
  message"; it is a global admission stop until an operator resolves it.

## 4. Case analysis

Each case is classified as: resolved from local state, resolved by the authority, or not
server-detectable.

**4.1 Same-device concurrent sessions.** Two sockets share one device. If the client's allocator is
per connection, two different messages can carry the same `seq`. With one writer the first append
advances `H`; the second sees `s <= H` and takes the authority path, where a different scope is
genuinely absent and is admitted. Result: both messages accepted, one `seq` shared, `H` unchanged.
That is not a duplicate, but it means `seq` is a watermark, not an injective message index. If both
sessions send the same id and payload, the second is `Existing`. The server cannot enforce a
per-device allocator; the contract must require one global counter per device.

**4.2 Out-of-order submissions.** `seq 8` arrives before `7`. `H` jumps to 8; `7` is then cold and
takes the authority path. Correct, but it breaks the option table's "zero authority lookups on the
new-message path": that claim holds only for in-order arrivals from a device with established state.
A `W`-bit gap window cannot help — see 4.3.

**4.3 Sequence gaps.** Legal and unavoidable. A gap is indistinguishable from a message that was
admitted long ago and compacted, so a gap can never authorise novelty; a window that records "not
yet seen" proves nothing and cannot be used to admit. A bit window marks a sequence as seen but
cannot say which id used it. A `seq → id` window at `W=64` costs 1,024 B of id storage plus 24 B
per device (≈1.05 GB per 1 M devices), not the stated 32 B (32 MB). An 8-byte digest per slot would
cost 536 MB per 1 M devices with a 2⁻⁶⁴ false-reject rate. Either the window is sized honestly or it
is dropped and out-of-order arrivals simply go cold.

**4.4 Client retry after a lost acknowledgement.** If the client persisted `(id, seq)` before
sending, the retry is byte-identical: resident → `Existing`; non-resident with `s <= H` → authority →
`Existing`. Correct and unchanged. If the client re-mints on restart, the retry is a new id and a new
message; E does not help, and has never claimed to. The client contract must persist the pair
before the send.

**4.5 Sequence reuse with a different payload.** Same `S`, same `seq`, different content: resident →
`Conflict`; cold with `s <= H` → authority → `Conflict`; cold with `s > H` and the same id is 4.6,
not reuse; cold with `s > H` and a different id is a different scope and is admitted as a new
message. Only the last case creates anything, and it is a new message by definition.

**4.6 Re-sequencing an existing client message id.** The decisive case. Same `S`, higher `seq`,
non-resident. E admits, mints `id_2`, and emits a live frame. Then:

- with the Scylla mirror: the create-or-verify sees `(S → id_1)` and returns a hard conflict. The
  record is quarantined, the stream prefix is blocked, and admission fails closed globally. One
  authenticated client, one request, service-wide denial of service — and an ordinary client bug
  produces the same outcome.
- in `local_only` mode, if no mirror runs: the second identity is durable and published, because
  the local authority that would have caught it is exactly the read E skipped.

The hot index catches this only while the key is resident. §2.5 catches it at any age. A stored
binding (§2.4) catches it only if the cold path is actually taken, which E is defined not to take.

**4.7 Cross-device retries.** An honest client resends an old message from a second device. If it
resends the **same id**, derivation rejects the pairing (`f(D2, s) ≠ X`) and the authority resolves
it to `id_1`: correct dedup, one cold read. If it **mints a new id** on the new device, the scope is
new and the message is duplicated; no server check can distinguish this from a genuinely new
message without a per-sender binding lookup. The IDENTITY §9.5 row reaches the right outcome by the
wrong mechanism: a fresh device is `unknown` and its first message is cold, not novel. The exposure
begins once that first admission establishes a small high-water, and then covers every old id the
client resends with a freshly minted id — a client-contract residual, not a server detection.

**4.8 Device reinstallations.** Same `device_id`, reset `seq`: with derivation, a new message that
reuses an old `seq` collides with the old id and returns `Conflict` (safe-side rejection) rather
than duplicating; without derivation, every new message is cold until `seq > H`, which is a latency
regression only. A fresh `device_id` is the cross-device case in 4.7. Keeping the id and losing the
counter is therefore safer than rotating the id, but both are client choices the server cannot
enforce.

**4.9 Lost device state on the server.** A missing RAM entry, snapshot section, or journal range is
`unknown`, never `0` (IDENTITY §9.4.1). Every message from that device takes the authority path
until the state is re-established by an admission. Correct, and it degrades availability, not
uniqueness. The failure to avoid is a restore that writes `0`: that re-admits every old key.

**4.10 Device authentication and registration.** The current token authenticates
`(project_id, user_id)` only (`peroxo/src/auth.rs:6-27`; `peroxo/src/tenant.rs:15-21`). No device
identity exists in the frame, the token, or the claim. A `device_id` added to the frame is a
client-asserted 16 bytes. Calling it "the authenticated device" is therefore a claim about the
future, not about this tree. Making it real needs enrolment at login, a stored
`(project, sender, device_id)` record, a per-device credential or signature, and revocation. Under
derivation, replay safety survives without enrolment; what enrolment buys is attribution and a
bounded `MAX_DEVICES`, not the novelty proof itself.

**4.11 Unknown device state during Scylla outages.** Device state is local, so a Scylla outage does
not make it unknown. New messages from known devices still admit; cold paths (unknown device,
`s <= H`, derivation mismatch) return a typed retryable error. But an outage also stops `Sealed` and
the eviction watermark, so `N_hot` fills with pending entries and admission eventually rejects at
capacity. And a replay admitted during the outage is only discovered when the mirror resumes, so the
live duplicate and the eventual quarantine are separated in time.

**4.12 Recovery of durable high-water marks.** `H(d) = max(snapshot.DEVICE.high, maximum retained
ADMIT.clients_seq for d)`, local only, never a Scylla read (IDENTITY §9.4.1). Three ordering rules
are not optional: the `DEVICE` section must be complete for every device with a retained admission;
it must be kernel-visible **before** any compaction that drops the ADMITs it summarises; and a
corrupt section must fail the checkpoint rather than silently yield `unknown` for an arbitrary
subset. A snapshot ahead of the journal is safe (too high → cold). A journal that lost an entry must
yield `unknown`, never a lower number.

**4.13 Historical v1 compatibility.** A pre-v2 id has no device or sequence, so it can only take the
authority path (IDENTITY §9.5). Without derivation, a v2 client resending a v1 id with a fabricated
`seq` would be admitted as novel, and the server cannot tell a v1-origin id from a v2 one: the id is
an opaque, unversioned UUID, and only nil is rejected
(`peroxo/src/actors/user_session/identity.rs:102-132`). Derivation fixes this by construction,
because a v1 id cannot equal `f(device, seq)`. Note also the legacy room fallback
`client_message_id.unwrap_or(message_id)` (`peroxo/src/actors/user_session/session.rs:526`): the
same client id can arrive in either field, so v2 capability must be negotiated explicitly, never
inferred from the frame's shape.

## 5. Server-enforceable versus cooperative

| Property | Exact server check | When the client lies |
| --- | --- | --- |
| one identity per exact scope | PK compare + fingerprint + LWT | nothing to lie about; this is the authority |
| sender is the token's user | `TenantUserId` from the verified token; room `from` checked | rejected before claim |
| `seq` is monotone | observed only: `seq <= H` routes to the authority | a forward jump is indistinguishable from a legitimate gap; it is accepted |
| id was first bound to this `(device, seq)` | none, unless derived (§2.5) or stored (§2.4) and read | replay is admitted; mirror conflict, global fail-closed |
| one `seq` per message | none; duplicate `seq` with a different id is not detected | two messages share a watermark; not a duplicate of either |
| one global counter per device | none | per-session or per-conversation counters make `H` meaningless |
| device belongs to the sender | none today | any token holder can assert any `device_id` |
| client persists `(id, seq)` and retries it | none | re-mint duplicates; unchanged from today |
| `device_id` stable across reinstall | none | either a cold device or a duplicate, per 4.8 |

### 5.1 The smallest enforceable contract

> For an exact scope `S`, the authority holds at most one canonical identity, for the life of the
> dataset. This is **unconditional** and is enforced by the exact-scope primary key, the
> create-or-verify mirror, and the retained binding.
>
> Admission may skip the authority read only under a **conditional** rule: `S` is resident, or
> `S` is v2-bound to a registered device with known state, `seq > high_water`, and the id matches
> the structural binding. The last clause is a client/format assumption, not a server proof of
> novelty. When it fails, the authority path is the only correct route.

### 5.2 Forbidden wording

Do not describe the result as "globally unique", "exactly once", "the sequence guarantees no
duplicates", or "duplicates are impossible". The defensible sentence is: *conditional uniqueness
under a persisted client binding and a registered device; unconditional uniqueness only through the
exact authority.* IDENTITY §9.5 already states the invariant with its conditions; the option table
and any client-facing summary must not drop them.

## 6. What must be persisted, and how it recovers

| Datum | Where | Recovery | If lost |
| --- | --- | --- | --- |
| exact scope + canonical id + fingerprint | journal, then `message_identity` | existing import/mirror rules | never deleted; not an E concern |
| `(client_message_id, device_id, seq)` | v2 `IDENTITY` payload, **recommended** | retained binding, exact read | re-sequencing undetectable; 62.2 GB/30 d at 1 k/s |
| or the structural derivation | nowhere (recomputed) | O(1) recompute | none; recommended instead of the row above |
| `device_id → high_water` | `DEVICE` snapshot section, mandatory | `max(snapshot, journal)` | `unknown` → authority path |
| device enrolment `(project, sender, device_id)` | local + optional Scylla mirror (audit only) | reload at start; absent → `unknown` | attribution lost; replay still safe under derivation |
| eviction watermark | snapshot/checkpoint | existing rule (§9.6) | must not resurrect an evicted key as new |

Rules that follow:

- `DEVICE` must be a complete map for retained devices, not a best-effort sample. A missing device
  is `unknown`; a corrupt section fails the checkpoint.
- The section must be durable before compaction drops the ADMITs it summarises, or the high-water
  is lost while the evidence is gone.
- The high-water must never be read from Scylla on the admission path, even as a backup. A mirror
  may exist for cold recovery only, and that handover needs its own approval.
- `MAX_DEVICES` must reject a **new** device with a typed error and never evict an existing device
  to `unknown` to make room (IDENTITY §9.4.1). Without authenticated enrolment this cap is itself a
  flood target; per-sender caps plus a global cap with headroom are the minimum.

**Unknown-device and outage behaviour, stated once:** `unknown` → authority path; authority
unreachable → typed retryable, no mint; never `0`, never a best guess. A known device's in-order new
message is the only case that avoids the authority entirely.

## 7. Attacker and counterexample matrix

| # | Scenario | Server outcome | Residual risk |
| --- | --- | --- | --- |
| A1 | retry, same id, same seq, key resident | `Existing`, no new identity | none |
| A2 | retry, same id, same seq, key aged out | authority → `Existing` | one cold read |
| A3 | same id, higher seq, key resident | `Existing`/`Conflict`; sequence ignored | none |
| A4 | same id, higher seq, key non-resident, **E as written** | admitted as new; live duplicate; mirror conflict; admission fails closed | **global DoS, one authenticated client** |
| A5 | same id, higher seq, key non-resident, **derivation** | id ≠ `f(device, seq)` → authority → `Existing` | none |
| A6 | old id replayed from a fresh, unregistered device | device `unknown` → authority → `Existing` | one cold read |
| A7 | old id replayed from a second registered device | id fails `f(D2, seq)` → authority → `Existing`; a resend that mints a new id is a new scope and duplicates | client-controlled duplicate for re-minted ids |
| A8 | two messages share one seq, different ids | first admits; second is cold and admits as a distinct scope | seq is not an index; not a duplicate |
| A9 | forged `device_id` from a valid token | replay blocked by derivation; new messages are just new messages | account takeover is a different threat |
| A10 | device-id flood | `MAX_DEVICES` typed rejection | new-device denial; per-sender caps required |
| A11 | v1-origin id resent with a fabricated seq | derivation mismatch → authority → `Existing` | none; without derivation, A4 |
| A12 | reinstall, same device, seq reset | derived id collides → `Conflict` (safe) or cold | liveness loss, not duplication |
| A13 | journal lost, Scylla also down | all devices `unknown`; every send needs the authority | total send outage; availability, not correctness |
| A14 | replay during a Scylla outage | admitted locally; conflict discovered after recovery | live duplicate now, quarantine later |

A4 is the row that decides the design. It is not a theoretical attacker: an ordinary retry that
increments `seq` produces it, and its blast radius is the whole service because the mirror conflict
is an invariant breach, not a per-stream error.

## 8. Unresolved questions

1. Is `device_id` authenticated by anything, or is it a client-asserted 16 bytes? The tree has no
   device identity today.
2. Does v2 `IDENTITY` carry `device_id`/`client_seq`? If not, the residual is permanent and must be
   stated, not mitigated.
3. What does the `W`-bit window decide? If it cannot name the id that used a sequence, it cannot
   distinguish a retry from a reuse, and its stated size is wrong by ~16×.
4. Is the sequence global per device, or per conversation? Only a global counter makes `H` a
   watermark.
5. Is the structural derivation (§2.5) acceptable as a client requirement? It converts A4, A7, A11
   and A12 into safe outcomes at the cost of a structured client id.
6. What bounds a legitimate sequence jump? Rejecting one breaks offline queues; accepting one is
   harmless under derivation and unbounded otherwise.
7. Who owns device enrolment, revocation, and the `MAX_DEVICES` policy, and may a device be retired
   without turning its pending retries into duplicates?
8. Does a replay admitted during a Scylla outage become a durable second message, or a quarantine
   after recovery? The answer differs between mirrored and `local_only` deployments and is not
   written down.
9. How does the phase-2 multi-writer direction preserve compare-and-advance atomicity?

## 9. Verdict

Option E is not an identity contract. It is a conditional novelty optimisation whose soundness
depends on a client promise that the server cannot check outside `R_hot`, and whose failure mode is
worse than the duplicate it is meant to prevent. The unconditional guarantee remains the exact
authority and the create-or-verify mirror; E must never be described as replacing them.

The proposal is defensible only with, at minimum: (a) a structural `client_message_id` derivation or
a stored per-message binding, not an aggregate counter alone; (b) `unknown` for every unregistered
or state-less device, never `0`; (c) a durable `DEVICE` section ordered before compaction; (d) an
explicit statement that cross-device resends which mint a new id are the client's residual; and
(e) no claim of unconditional uniqueness anywhere in the option table, approval gate, or client
contract.

**This is design-only.** No v2 protocol, frame, schema, client contract, or code is implemented in
this branch. The only artifact is this review.
