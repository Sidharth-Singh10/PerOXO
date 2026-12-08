# Conversation isolation: containment, canonical identity, and inventory

**Branch:** `fix/conversation-isolation` (baseline `4939530` plus corrective work
on top).
**Status:** containment and creation-side fix implemented; historical data is
not rewritten. No schema change, no rekey, no merge, no delete, no broad
reverse-map migration, no backfill run, no production WAL change. This branch
adds exactly one lightweight transaction: the creation-only `dm_lookup`
`INSERT ... IF NOT EXISTS` in §3.3. Existing message-claim LWTs are unchanged.

**Scope of this guard.** chat-service authenticates the caller it is given and
then enforces exact-pair containment against **persisted** rows. In production
the live routing/fan-out path runs *before* persistence, so this server-side
guard cannot claim that a live frame was never emitted before the row became
durable. It prevents stored history, cursors, list entries, projections, and new
writes from crossing pairs; it is not an end-to-end proof about pre-persistence
delivery. No new WAL work is part of this branch.

**Canonical id spelling.** The pure containment helper compares UUIDs
UUID-aware (`URN:UUID:`, braces, upper case), but storage queries use the
presented text key exactly. A client that presents a non-canonical spelling will
usually get "not a participant"/empty membership, not authorization. Clients
must present the canonical lowercase hyphenated UUID; alternate spellings are
not promised at the storage boundary.

---

## 1. The defect being contained

`getsert_conversation_id` minted `UUIDv5(NAMESPACE_OID, "project|u1|u2")` over
the byte-sorted pair. `|` is legal at every identifier boundary, so two distinct
pairs can produce the same key and therefore the same conversation id:

| project | pair A | pair B | shared id |
| --- | --- | --- | --- |
| `p` | `a`, `b\|c` | `a\|b`, `c` | `e8bc8410-7a7f-5c9b-bf12-7308b742f568` |
| `p` | `a`, `b\|c\|d` | `a\|b`, `c\|d` | `84b3b451-193f-543b-a368-dfcad3514a9d` |
| `p` | `a\|b`, `c\|d` | `a\|b\|c`, `d` | `84b3b451-193f-543b-a368-dfcad3514a9d` |

`dm_lookup` keeps the pairs apart (its key is the pair) but every other table is
keyed by the conversation id, and authorization was `conversation_members`
membership. A merged partition therefore had three or four members and every one
of them passed the check. Message text, sender/recipient ids, timestamps,
client idempotency keys, read cursors, and list projections were all exposed
across pairs.

The full analysis is in `docs/wal/CONVERSATION_IDENTITY_DEFECT.md` on
`feat/custom-wal`. This document records the remediation that is actually
implemented.

---

## 2. Canonical v2 identity for new conversations

`chat-service/src/conversation_isolation.rs`:

```text
key = 0x02 || u32_be(len(project)) || project
           || u32_be(len(user1))   || user1
           || u32_be(len(user2))   || user2
id  = UUIDv5(NAMESPACE_V2, key)
NAMESPACE_V2 = UUIDv5(NAMESPACE_OID, "peroxo.dm.conversation.v2")
             = 58cf0198-0260-50a6-8b98-5d134753f12b
```

Properties, each covered by a unit test:

- **Unambiguous**: every component is length-prefixed, so `("a","b|c")` and
  `("a|b","c")` differ, and `("a","bc")` cannot alias `("ab","c")`.
- **Order-independent**: the pair is byte-sorted before encoding.
- **Tenant-bound**: the project is inside the framed key and the namespace is
  versioned.
- **Stable**: pure function, no clock or randomness.
- **Byte exact**: the golden-key test asserts the version byte, the big-endian
  lengths, and that UTF-8 length is bytes (not characters).
- **No silent change for existing rows**: `getsert` still performs the exact-pair
  `SELECT` first and returns the stored id; only a pair with no mapping is
  minted with v2.

The legacy derivation is retained as `legacy_conversation_id` **for
classification only** and is documented as unsafe to mint with.

---

## 3. Containment on authorization, not just creation

New code alone cannot repair a conversation that already exists, because
`getsert` returns the stored id before it would mint. The containment rule is
therefore enforced on every path that presents a conversation id:

> A conversation is authorized only when `conversation_members` contains
> **exactly two distinct users**, the caller is one of them, and the exact sorted
> pair `(caller, other)` has a `dm_lookup` row whose `conversation_id` equals the
> id being presented.

`verify_conversation_pair` implements it with point reads on existing primary
keys (members by conversation; pair by `(project, user1, user2)`), so no new
table, index, or `ALLOW FILTERING` scan is introduced. The member read is
bounded to `LIMIT 3`: `user_id` is the clustering key, so two rows prove exactly
two and three rows prove at least three. This keeps a corrupted partition from
being materialized in full just to count it. The pure decision is
`verify_pair_mapping`, which the unit tests exercise directly.

### 3.1 The ambiguous legacy derivation is denied independently of cardinality

Cardinality is not sufficient. A merged legacy id may contain both pairs'
messages while an interrupted backfill left only **one** pair's member rows, so
the member set looks exactly like a healthy two-person conversation. The
presented id is still the legacy derivation of a key with more than one
canonical split, and exclusivity cannot be proven from that id plus any member
set.

`verify_pair_mapping` therefore takes the `project_id` and rejects
`AmbiguousLegacyPair` whenever:

1. the presented id equals `legacy_conversation_id(project, caller, other)`, and
2. `classify_legacy_key(project, caller, other)` reports `Ambiguous`.

This check runs before the `dm_lookup` mapping match, so it cannot be satisfied
by a pair row that points at the merged id. It is denied even with exactly two
members. A v2 id is not legacy-derived and remains valid for a pair whose ids
contain `|`; a legacy key with a single canonical split remains valid.

### 3.2 Membership is not ownership; missing data is quarantined

`conversation_membership` returns `Participant` only when the exact-pair verdict
is `Exact`. In particular:

- `Unknown` (empty member index) is a **pending** state for receipts, because a
  live message can be visible before its write created the index.
- Member rows **without** a `dm_lookup` row are `Other` (permanent denial), not
  ownership: the message and its member set may look plausible, but nothing
  proves the id belongs to that pair.
- `MappingMissing`, `MappingMismatch`, `AmbiguousLegacyPair`, and
  `MembershipCardinality` are quarantine signals
  (`PairVerdict::requires_operator_quarantine`). The runtime denies and logs;
  it never writes a replacement mapping, rekeys an id, or repairs a row.

### 3.3 Resolution never mutates an existing row; creation is conditional

`getsert_conversation_id` no longer writes membership when it resolves an
existing `dm_lookup` row. Membership is written exactly once when a conversation
is created; a conversation that predates the index is repaired by an explicit
operator backfill, not by a read.

The creation path is a **creation-only LWT**:

```sql
INSERT INTO affinity.dm_lookup (project_id, user_id_1, user_id_2,
                                conversation_id, created_at)
VALUES (?, ?, ?, ?, toTimestamp(now()))
IF NOT EXISTS
```

- The write consistency is the configured business consistency (`LocalQuorum`
  in production, `One` on the single-node test cluster).
- The serial consistency is explicitly `LocalSerial`, which is correct for this
  single-datacenter deployment.
- `[applied]` is inspected directly. A decode failure is not "not applied" and
  fails closed rather than falling back to an upsert.
- A loser reads back the **stored** mapping and returns it. It may be the same
  v2 candidate (another same-pair writer) or a legacy/operator id inserted
  between the SELECT and the LWT. It is never overwritten, reminted, or rekeyed.
- An ambiguous LWT timeout propagates as a transient storage error (the gateway
  sees `Unavailable`); a retry re-resolves the same key. There is no ordinary
  upsert fallback.
- The mapping insert and the membership batch are not atomic. A crash between
  them leaves a mapping with zero members, which is denied by the read/write
  guard and requires operator backfill; it is not self-healed.

Before minting, `getsert` also refuses to rekey a pre-index conversation: if
either the deterministic legacy id or the canonical v2 id for the pair already
holds messages, the call fails closed (`operator backfill required`) and creates
no mapping. It does not touch the existing partition. A **randomly minted**
legacy id cannot be discovered from the pair, so that older shape remains a
documented parallel-thread/backfill gap rather than being guessed at.

A lookup whose result cannot be decoded propagates the error instead of being
treated as "no mapping" and minting a second id.

### 3.4 Every RPC path, and what it returns

| Path | Enforcement |
| --- | --- |
| `fetch_conversation_history` | `authorize_conversation`; rows outside the authorized pair are withheld (no cursor exists to strand, so withholding is safe) |
| `get_paginated_messages` | `authorize_conversation`; a foreign row fails the whole page; returned read cursors are target-validated |
| `sync_messages` | `authorize_conversation`; a foreign row fails the whole page; returned read cursors are target-validated |
| `mark_conversation_read` | `conversation_membership_pair` requires the exact pair; the cursor message's parties must be that pair |
| `validate_read_receipt` | same, via `validate_read_target`; a cursor row from a third user is rejected, so no foreign user is notified |
| `write_dm` | verifies the resolved id **and requires the verified peer to equal `receiver_id`** before writing; refuses a corrupted shared id, an ambiguous partition, or an interrupted-backfill merged id |
| `get_sert_conversation` | input-bounded and participant-checked; `getsert` refuses to rekey pre-index legacy history |
| `fetch_user_conversations` | filters each row through `verify_conversation_pair` in the RPC, uses bounded keyset pagination, and validates each exposed projection |

### 3.5 Pagination and sync fail closed on a foreign row

The raw page's last message id is the `next_cursor`. Returning a filtered page
would either expose a foreign message id through that cursor or trap the client
on a page it can never advance past; filtering sync rows while `has_more` stayed
true would make the client poll the same window forever.

Both `get_paginated_messages` and `sync_messages` therefore inspect the whole
page first. If any row's parties are not the authorized pair they return
`FAILED_PRECONDITION` with a generic message: no messages, no cursor, no foreign
id. History has no cursor, so it withholds foreign rows and logs the count.

### 3.6 Historical read cursors are target-validated

A cursor row records a reader; it does **not** prove the target message belongs
to that reader's pair. A member's historical cursor can point at a foreign
message in the same corrupted partition, and that target may be older than the
current page, so the page filter never sees it.

`read_state_or_empty` therefore validates **each returned cursor** before
serializing it:

- the cursor's target is fetched by `(project, conversation, message_id)`;
- the target's sender/recipient must be exactly the authorized pair;
- a missing target, a foreign target, or a lookup error withholds that cursor
  (logged; no id or timestamp is returned);
- only then is `through_message_id`, `through_timestamp`, and `read_at`
  serialized.

The read cursor fetch is bounded to ten rows (a healthy conversation has two).
The target check adds at most two point reads per page for a healthy pair.
`mark_conversation_read` also target-validates the stored cursor it reads back:
an older foreign row that won last-write-wins is withheld (retryable, empty id)
instead of being acknowledged.

### 3.7 List filtering, projection validation, and explicit truncation

List filtering lives in the `fetch_user_conversations` RPC, not in the storage
helper:

- rows are read one keyset page at a time (`conversation_id > cursor LIMIT n`,
  page size 100, at most 5 pages);
- each row is verified against the exact pair; a hidden row does not consume the
  whole window, so healthy rows behind it are still found;
- a per-row verification error fails the whole RPC rather than silently
  truncating the list;
- the projected `last_message` is **not** trusted from storage. `last_message_id`
  is looked up and its parties must be the exact pair; a foreign, missing,
  non-timeuuid, or unreadable target omits the projection (`0`). A legacy frozen
  `last_message` with no id is unprovable and is omitted. The conversation id may
  remain listed; only the unverified timestamp is withheld;
- if the scan stops while rows may be unexamined, the response sets
  `truncated = true`. A full page on the last allowed iteration, or reaching the
  50-row target before the end of a page, is explicitly incomplete. A short page
  is treated as partition exhaustion.

`truncated` is an honesty flag, not a continuation token: it tells the caller the
list is a verified prefix, but this branch has no separate list cursor to resume
from. The previous behaviour (a raw `LIMIT 50` with per-row filtering inside the
helper) could return fewer than 50 rows and still look complete.

**Mixed-server note.** The field is additive and wire-safe. A server that
predates it leaves `truncated` false; false is therefore "not signalled", not a
proof of completeness. Clients must not infer completeness from absence.

**Cost.** One list call can perform up to `5 × 100 × 2` pair-verification point
reads plus up to 50 projection reads, i.e. roughly 1000+ point reads. This is a
known cost/abuse surface; no rate-limiter or new list feature is added in this
branch. Pagination/sync each add at most two cursor-target reads for a healthy
pair, bounded by ten cursors fetched.

### 3.8 Write recipient binding

`write_dm` resolves the conversation, verifies the exact pair, and then requires
the verified peer to equal the requested `receiver_id`. A corrupted shared
random id can map `(sender, receiver)` to an id whose member rows are
`(sender, victim)`; the old "some exact pair containing the sender" check would
have written the receiver's message into the victim's thread. The peer check
refuses it with `FAILED_PRECONDITION`; the identity claim may remain, but no
message or list row is written.

---

## 4. Availability and rollout

**Pre-fix merged conversations become unreadable to all members on this
version.** This is deliberate: the alternative is serving foreign content. The
deny is logged at `warn` with `project_id`, `conversation_id`, `caller_user_id`,
and the verdict. Operators must treat such a log line as an inventory hit and
schedule the split in §5; it is not a transient error.

Rollout constraints, stated as non-claims:

- **Old pods still perform membership-only reads.** Until every chat-service pod
  is replaced, a merged id remains readable by an old reader. This branch makes
  no mixed-version safety claim. Replace all readers before considering the
  containment complete.
- **Old writers still perform an unconditional `dm_lookup` upsert.** An old pod
  can overwrite a mapping written by the new conditional create. Quiesce/replace
  all old writers before enabling this version; the LWT protects against
  concurrent new code, not against old code mutation.
- **Zero-member conversations do not self-heal.** The old read-time membership
  write is removed. An existing conversation with a mapping but no member rows is
  denied for reads and writes. `BACKFILL_CONVERSATION_MEMBERS=1` copies members
  from existing `dm_lookup` rows; it **cannot** create a missing `dm_lookup` or
  restore a lost mapping. Operator reconciliation is required.
- **Random legacy conversations without a mapping.** `getsert` cannot derive a
  random id from the pair. It may mint a new v2 thread for the pair while the old
  random partition remains orphaned and denied. This is a documented
  parallel-thread gap, not a "no-rekey all history" guarantee.
- A legitimate legacy random id with two correct members and a correct pair row
  verifies exactly and is unaffected (unit and integration tests).
- `write_dm` performs an extra verification and projection validation after
  resolution. On a healthy conversation these are point reads; on a corrupted one
  the write is refused and no message row is written. The identity claim is
  created earlier in the send path and remains, as it always has; the guard is
  not described as all-or-nothing.
- No deployment/configuration changes are part of this branch.

Deployment order is quiesce old writers, replace all pods, then measure and
split:

1. Quiesce old writers (no mixed-version mapping writes), then deploy this
   version to every pod.
2. Produce a bounded offline inventory export (§5) and retain it.
3. For each finding, record a disposition (split, quarantine with a named owner,
   or explicit acceptance). Only then run the split runbook.
4. The WAL import gate remains a separate approval.

---

## 5. Historical inventory: bounded, offline, read-only

The previous `#[ignore]` runner is **removed**. It called `test_session()` (which
runs migrations), performed unbounded `query_unpaged` scans, and applied
`PROJECT_FILTER` only after reading every row. That is not a safe inventory: it
can miss rows across token ranges, has no completeness proof, and mutates a
cluster that was meant to be read-only. This branch executes **no live scan and
no migration** for inventory.

The supported input is a bounded, offline JSON export parsed by
`parse_inventory_snapshot`. It performs no I/O. `InventorySnapshot::to_inventory_json`
emits the canonical form for a trusted exporter. The `inventory_queries::*`
constants document the columns to export; no test or binary executes them.

### 5.1 Export contract

JSON is used instead of raw tab-separated text because ids may legitimately
contain tabs, newlines, carriage returns, NUL, Unicode, and the legacy `|`
character. Escaping is part of the format, not an assumption about the data.

```json
{
  "version": 1,
  "complete": true,
  "manifest": {
    "dm_lookup": 0, "members": 0, "messages": 0,
    "read_state": 0, "user_conversations": 0
  },
  "dm_lookup": [
    {"project_id":"p","user_id_1":"a","user_id_2":"b","conversation_id":"c"}
  ],
  "members": [
    {"project_id":"p","conversation_id":"c","user_id":"a"}
  ],
  "messages": [
    {"project_id":"p","conversation_id":"c","message_id":"m",
     "sender_id":"a","recipient_id":"b"}
  ],
  "read_state": [
    {"project_id":"p","conversation_id":"c","reader_id":"a",
     "through_message_id":"m"}
  ],
  "user_conversations": [
    {"project_id":"p","conversation_id":"c","user_id":"a"}
  ]
}
```

Rules:

- All five top-level arrays and all five manifest keys are mandatory, even when
  empty. Omission is a parse error and can never look like an empty clean result.
- `version` and `complete` are mandatory. Unknown fields and duplicate fields are
  rejected (`deny_unknown_fields`/serde duplicate-field errors).
- The manifest row counts must exactly equal the array lengths; a mismatch is
  rejected and, if constructed directly, is a `ManifestMismatch` finding and
  `complete=false`.
- The total input is capped at **16 MiB before parsing**, so a hostile file cannot
  force unbounded allocation. At most 100,000 rows and 4,096 bytes per field.
  Tabs, newlines, CR, NUL, Unicode, and `|` are preserved, not split or truncated.
- `read_state.through_message_id` is required. A complete export must include
  every message-party row so a cursor target can be proven. A missing target is
  `ReadCursorTargetMissing` (unknown, not clean).
- `complete` is the **trusted exporter's assertion**, not an authenticated
  database snapshot. The parser cannot prove the export matches production.
  Record snapshot time, node, keyspace, row counts, and the exporting operator.

### 5.2 Findings and disposition

The audit builds a conversation universe from **all five tables**, so a
members-only, cursor-only, or list-only row is visible even with no messages.

| Finding | Meaning |
| --- | --- |
| `SharedConversationId` | more than one `dm_lookup` pair shares one id |
| `SelfPairMapping` | a `dm_lookup` row names the same user twice |
| `MembershipCardinality` | zero members, or a count other than two (3 means at least 3 because the fetch is bounded) |
| `MembershipPairMismatch` | exactly two members, but not the mapped pair |
| `MessagePartyMismatch` | message parties not the single stored pair (count aggregated) |
| `MissingMapping` | a conversation named by any table has no `dm_lookup`; evidence counts members/messages/cursors/list rows, so metadata-only and cursor-only cases quarantine |
| `UnexpectedReader` | a cursor belongs to a user outside the single mapped pair |
| `ReadCursorTargetMismatch` | a member's cursor target's parties are not the exact pair |
| `ReadCursorTargetMissing` | the target row is not in the export; the binding is unknown, not clean |
| `UnexpectedConversationOwner` | a conversation-list row belongs to a user outside the pair |
| `AmbiguousLegacyKey` | a `dm_lookup` pair's legacy key has more than one split (UUID-aware derivation classification) |
| `ManifestMismatch` | declared row count differs from the rows present |

Alias findings are deduplicated with a `BTreeSet`, so a large alias set is
`O(n log n)`, not `O(n²)`. Every finding reports
`InventoryDisposition::Quarantine`; the auditor never splits, deletes, merges,
rekeys, backfills, or auto-repairs.

`InventoryReport::is_clean` requires **both** `complete == true` (manifest
matched) and an empty finding list. `requires_operator_review` is true for any
partial or misdeclared scan even with no finding. A clean result is scoped to the
declared export, never a global production-safety claim.

### 5.3 Limitations, stated so an empty report is not over-read

- It is **snapshot-scoped and trust-dependent**: completeness and row counts are
  the exporter's assertion, not verified against the source database.
- It does not read message content, only parties and metadata.
- A randomly minted legacy id with no messages and no mapping remains
  undetectable from the pair alone.
- It has **not** been run against production data. Production exposure is
  unknown and requires explicit authorization and a snapshot.

---

## 6. Tests

### Unit (`cargo test`, no database): 72 passed

Covering the previous algebra and containment tests plus:

- UUID-aware id equality for `URN:UUID:`, braces, and upper case; derivation
  classification is UUID-aware, so an upper-case legacy id is still flagged;
- ambiguous legacy denial for both splits of the same key, with exactly two
  members; v2 and unique legacy unaffected; random ids not mislabelled;
- inventory: shared id, zero/wrong member sets, members-only/cursor-only/list-only
  missing mapping, self-pair mapping, cursor target mismatch/missing, conversation
  owner outside the pair, uppercase ambiguous legacy, manifest mismatch;
- JSON export: all five tables required, manifest counts validated, duplicate and
  unknown fields rejected, 16 MiB byte cap checked before parse, row and field
  bounds enforced, control characters/Unicode/NUL preserved without row splitting,
  partial export never clean, scoped empty complete export is clean;
- list truncation is explicit (target mid-page, target at a full-page boundary,
  target at a short-page end, budget ending on a full page).

### Integration (`#[ignore]`, disposable node): 49 passed

Run with:

```text
SCYLLA_TEST_HOST=127.0.0.1:19043 \
SCYLLA_CONSISTENCY=One \
SCYLLA_REPLICATION_FACTOR=1 \
    cargo test -- --ignored --test-threads=4
```

Covering:

- colliding pairs receive distinct canonical ids and separate membership;
- a fully merged legacy id is denied to all callers (bounded fetch reports 3)
  and is hidden from the list **through the RPC**;
- the interrupted-backfill merged id (only one pair's members) is denied by
  `AmbiguousLegacyPair` at every RPC: history, pagination, sync, receipts,
  cursor write, list, and write; membership stays at two rows and no message is
  added by the rejected write;
- a unique legacy conversation verifies and its history reads; the canonical v2
  conversation reads, pages, and syncs;
- existing-row resolution writes no membership; `getsert` refuses to rekey a
  pre-index legacy conversation and leaves no new mapping;
- a zero-member mapping denies the write and does not self-heal membership;
- the deterministic failpoint race: a legacy/operator insert between the SELECT
  and the conditional create is preserved; the loser returns it and writes no
  membership;
- concurrent `getsert` for one pair converges on one id and one mapping;
- a corrupted shared random id whose verified peer is the victim refuses a write
  to the receiver with no message or list side effects;
- a foreign row fails pagination and sync closed without leaking its id, while
  history withholds it;
- a historical cursor pointing at a foreign older-than-page message is withheld
  from pagination and sync, while a valid peer cursor remains;
- a mark-read read-back withholds an older foreign stored cursor that won
  last-write-wins;
- a foreign or unprovable `last_message` projection is omitted from the list.

Test cleanup deletes only the exact partitions and keys each test created
(`dm_lookup` by full pair, members by `(project, conversation, user)`, messages by
`(project, conversation)`, list rows by `(project, user, conversation)`, read
state by `(project, conversation, reader)`, claims by full scope) and asserts
every delete. A project-only `DELETE` is invalid for these tables and is not
used.

---

## 7. Unresolved defects and non-claims

- **Live routing precedes persistence.** This guard covers authorization and
  storage access; it cannot prove a pre-persistence live frame was never
  emitted. That path needs its own containment decision.
- **Random legacy ids without a mapping.** A randomly minted legacy id cannot be
  derived from the pair, so `getsert` cannot detect it; it may mint a new v2
  thread while the old random partition remains orphaned. This is a
  parallel-thread gap, not a no-rekey-all-history guarantee.
- **Old pods/writers during rollout.** Membership-only old readers still leak
  merged ids until replaced; old unconditional upserts can overwrite a new
  mapping. Mixed-version safety is not claimed. Quiesce/replace all pods.
- **Zero-member history cannot be self-healed.** The backfill copies members from
  `dm_lookup`; it cannot create a missing `dm_lookup`. Operator reconciliation is
  required.
- **`truncated` is not resumable and is mixed-server soft.** Old servers leave it
  false; false is not proof of completeness.
- **Production exposure is unknown.** No production read was performed and no
  production scan is claimed.
- **Gateway follow-ups** (unchanged): `GET /conversations` has no rate limit and
  still accepts ids containing `|`; rejecting the delimiter at creation would
  reduce the legacy surface, while rejecting it on reads would break existing
  threads.
- **Pre-existing unqualified table names.** `fetch_conversation_history`,
  `fetch_paginated_messages`, and `fetch_paginated_room_messages` now qualify
  `affinity.direct_messages` / `affinity.room_messages`. The main session is
  built without a default keyspace, so the unqualified forms were fragile; this
  is a narrow correctness fix, separate from the isolation rule.
- Related findings outside this defect: the feature-gated Mongo path's
  `"{sender}_{receiver}"` i32 key, the `"{project}:{room_id}"` room key, and
  non-ASCII/`validate_id` normalization mismatch.
