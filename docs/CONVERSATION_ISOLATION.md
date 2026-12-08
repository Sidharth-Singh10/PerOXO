# Conversation isolation: containment, canonical identity, and inventory

**Branch:** `fix/conversation-isolation` (baseline `4939530` plus corrective work
on top).
**Status:** containment and creation-side fix implemented; historical data is
not rewritten. No schema change, no lightweight transaction, no rekey, no merge,
no delete, no backfill, no production WAL change.

**Scope of this guard.** chat-service authenticates the caller it is given and
then enforces exact-pair containment against **persisted** rows. In production
the live routing/fan-out path runs *before* persistence, so this server-side
guard cannot claim that a live frame was never emitted before the row became
durable. It prevents stored history, cursors, list entries, and new writes from
crossing pairs; it is not an end-to-end proof about pre-persistence delivery.
No new WAL work is part of this branch.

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
client idempotency keys, and read cursors were all exposed across pairs.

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

`verify_conversation_pair` implements it with two point reads on existing primary
keys (members by conversation; pair by `(project, user1, user2)`), so no new
table, index, or `ALLOW FILTERING` scan is introduced. The pure decision is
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

### 3.3 Resolution never mutates an existing row

`getsert_conversation_id` no longer writes membership when it resolves an
existing `dm_lookup` row. Membership is written exactly once when a conversation
is created; a conversation that predates the index is repaired by an explicit
operator backfill, not by a read.

`getsert` also refuses to rekey a pre-index conversation: before minting a v2 id
it checks whether the deterministic **legacy** id for the pair already holds
messages. If it does, the call fails closed (`operator backfill required`) and
creates no mapping. It does not touch the existing partition. A randomly minted
legacy id cannot be discovered from the pair, so that older shape remains a
documented backfill gap rather than being guessed at.

A lookup whose result cannot be decoded now propagates the error instead of
being treated as "no mapping" and minting a second id.

### 3.4 Every RPC path, and what it returns

| Path | Enforcement |
| --- | --- |
| `fetch_conversation_history` | `authorize_conversation`; rows outside the authorized pair are withheld (no cursor exists to strand, so withholding is safe) |
| `get_paginated_messages` | `authorize_conversation`; a foreign row fails the whole page (see below); read cursors are filtered to the pair |
| `sync_messages` | `authorize_conversation`; a foreign row fails the whole page; read cursors are filtered |
| `mark_conversation_read` | `conversation_membership_pair` requires the exact pair; the cursor message's parties must be that pair |
| `validate_read_receipt` | same, via `validate_read_target`; a cursor row from a third user is rejected, so no foreign user is notified |
| `write_dm` | verifies the resolved id before writing; refuses an ambiguous partition, including an interrupted-backfill merged id |
| `get_sert_conversation` | input-bounded and participant-checked; `getsert` refuses to rekey pre-index legacy history |
| `fetch_user_conversations` | filters each row through `verify_conversation_pair` in the RPC, using bounded keyset pagination |

### 3.5 Pagination and sync fail closed on a foreign row

The raw page's last message id is the `next_cursor`. Returning a filtered page
would either expose a foreign message id through that cursor or trap the client
on a page it can never advance past; filtering sync rows while `has_more` stayed
true would make the client poll the same window forever.

Both `get_paginated_messages` and `sync_messages` therefore inspect the whole
page first. If any row's parties are not the authorized pair they return
`FAILED_PRECONDITION` with a generic message: no messages, no cursor, no foreign
id. History has no cursor, so it withholds foreign rows and logs the count.

Read cursors are filtered to the authorized pair in `read_state_or_empty`, so a
foreign reader's cursor is never returned.

Receipts additionally validate the cursor **message** against the exact pair:
`conversation_membership_pair` returns the peer, and `validate_read_target`
rejects a row whose sender/recipient are not that pair. Without this, a
corrupted partition row addressed to a third user could make a receipt notify
that user.

### 3.6 List filtering, keyset pagination, and explicit truncation

List filtering lives in the `fetch_user_conversations` RPC, not in the storage
helper:

- rows are read one keyset page at a time (`conversation_id > cursor LIMIT n`,
  page size 100, at most 5 pages);
- each row is verified against the exact pair; a hidden row does not consume the
  whole window, so healthy rows behind it are still found;
- a per-row verification error fails the whole RPC rather than silently
  truncating the list;
- if the scan stops while rows may be unexamined, the response sets
  `truncated = true`. A full page on the last allowed iteration, or reaching the
  50-row target before the end of a page, is explicitly incomplete. A short page
  is treated as partition exhaustion.

`truncated` is an honesty flag, not a continuation token: it tells the caller the
list is a verified prefix, but this branch has no separate list cursor to resume
from. The previous behaviour (a raw `LIMIT 50` with per-row filtering inside the
helper) could return fewer than 50 rows and still look complete.

---

## 4. Availability and rollout

**Pre-fix merged conversations become unreadable to all four members.** This is
deliberate: the alternative is serving foreign content. The deny is logged at
`warn` with `project_id`, `conversation_id`, `caller_user_id`, and the verdict.
Operators must treat such a log line as an inventory hit and schedule the split
in §5; it is not a transient error.

Other consequences:

- A conversation that predates the membership index and has zero rows was already
  fail-closed; it remains so (`Unknown` for receipts, denial for reads) and must
  be backfilled before use. This branch does not run a backfill.
- A legitimate legacy random id with two correct members and a correct pair row
  verifies exactly and is unaffected (unit and integration tests).
- `write_dm` performs an extra verification after resolution. On a healthy
  conversation it is two point reads; on a merged one it returns
  `failed_precondition` and writes no message row. The identity claim is created
  earlier in the send path and remains, as it always has; the guard is not
  described as all-or-nothing.
- No busy loop or new LWT is added to the send path. Phase 3's stored reverse
  map (with `IF NOT EXISTS`) is still the durable enforcement and is not
  implemented here.

Deployment order is contain first, then measure, then split:

1. Deploy this branch. Every new pair gets a v2 id; every merged id stops
   serving.
2. Produce a bounded offline inventory export (§5) and retain it.
3. For each finding, record a disposition (split, quarantine with a named owner,
   or explicit acceptance). Only then run the split runbook.
4. The Phase 3 reverse map and the WAL import gate remain separate approvals.

---

## 5. Historical inventory: bounded, offline, read-only

The previous `#[ignore]` runner is **removed**. It called
`test_session()` (which runs migrations), performed three unbounded
`query_unpaged` scans, and applied `PROJECT_FILTER` only after reading every
row. That is not a safe inventory: it can miss rows across token ranges, has no
completeness proof, and mutates a cluster that was meant to be read-only.

Until a genuinely paged CQL reader exists, the supported input is a bounded,
offline export parsed by `parse_inventory_snapshot`. It performs no I/O and
never touches a database. The `inventory_queries::*` constants document the
columns to export; **no test or binary executes them**, and they are not a
scanner.

### 5.1 Export format

Tab-separated, because ids may legally contain `|` and other punctuation. Blank
lines and lines starting with `#` are ignored.

```text
version<TAB>1
complete<TAB>true|false
dm_lookup<TAB>project<TAB>user1<TAB>user2<TAB>conversation
members<TAB>project<TAB>conversation<TAB>user
messages<TAB>project<TAB>conversation<TAB>message<TAB>sender<TAB>recipient
read_state<TAB>project<TAB>conversation<TAB>reader
user_conversations<TAB>project<TAB>conversation<TAB>user
```

Rules:

- `version` and `complete` are mandatory. An export without an explicit
  completeness flag is rejected, not assumed clean.
- At most 100,000 rows and 4,096 bytes per line. A larger export is rejected,
  never silently truncated.
- `read_state` uses `reader_id` (the table's actual key), not the legacy
  `user_id` shape.
- `user_conversations` is included so conversation-list metadata is audited
  alongside receipts.

### 5.2 Findings and disposition

| Finding | Meaning |
| --- | --- |
| `SharedConversationId` | more than one `dm_lookup` pair shares one id (the proven defect) |
| `MembershipCardinality` | a conversation does not have exactly two members |
| `MessagePartyMismatch` | messages whose parties are not the single stored pair (count aggregated per conversation) |
| `MissingMapping` | messages exist for a conversation with no `dm_lookup` row; distinct from a party mismatch and not attributed to an invented owner |
| `UnexpectedReader` | a read cursor belongs to a user outside the conversation's single pair |
| `UnexpectedConversationOwner` | a conversation-list row belongs to a user outside the single pair |
| `AmbiguousLegacyKey` | a `dm_lookup` pair's legacy key has more than one canonical split |

Every finding reports `InventoryDisposition::Quarantine`. The auditor never
splits, deletes, merges, rekeys, backfills, or auto-repairs, and no finding
authorises a write. An operator records the disposition outside the tool.

`InventoryReport::is_clean` requires **both** `complete == true` and an empty
finding list. A partial export is never clean; `requires_operator_review`
returns true for any partial scan even when it observed no finding.

### 5.3 Limitations, stated so an empty report is not over-read

- It is **snapshot-scoped**: only the rows in the export are classified, and
  completeness is the producer's claim. Record snapshot time, node, keyspace,
  row counts, and who produced it.
- It does not read message content, only parties and metadata.
- An id created out of band with **no** `dm_lookup` row is reported through
  `MissingMapping` for its messages, not attributed to an owner. A randomly
  minted legacy id with no messages and no mapping remains undetectable from the
  pair alone.
- It has **not** been run against production data. Production exposure is
  unknown and requires explicit authorization and a snapshot.

---

## 6. Tests

### Unit (`cargo test`, no database): 63 passed

Covering:

- legacy collision reproduces the documented ids (the defect stays proven);
- v2 separates every colliding pair, is order-independent, tenant-bound,
  length-framing safe, and byte-exact (golden key, version byte, UTF-8 byte
  length);
- UUID-aware id equality for `URN:UUID:`, braces, and upper case;
- `legacy_key_splits` table (unique, ambiguous, three-way, leading delimiter);
- derivation scheme classification (v2 / v1 / unknown random);
- containment: exact pair accepted; four members, three, one, zero, caller not a
  member, missing mapping, wrong mapping, duplicate member row;
- reverse mapping rejects the same pair under a different id;
- `AmbiguousLegacyPair` denied with exactly two members; v2 and unique legacy
  unaffected; random ids are not mislabelled as ambiguous legacy;
- quarantine verdict classification;
- inventory flags a seeded alias, clears a clean project, separates
  `MissingMapping` from `MessagePartyMismatch`, flags an unexpected reader and an
  unexpected conversation owner, and never treats an incomplete scan as clean;
- the offline export parser: healthy export audited clean, missing `complete`
  rejected, partial export never clean, malformed/unknown/oversized input
  rejected, row bound enforced;
- list truncation is explicit (target mid-page, target at a full-page boundary,
  target at a short-page end, budget ending on a full page).

### Integration (`#[ignore]`, disposable node): 43 passed

Run with:

```text
SCYLLA_TEST_HOST=127.0.0.1:19043 \
SCYLLA_CONSISTENCY=One \
SCYLLA_REPLICATION_FACTOR=1 \
    cargo test -- --ignored --test-threads=4
```

Covering:

- colliding pairs receive distinct canonical ids and separate membership;
- a fully merged legacy id (four members) is denied to all four callers and is
  hidden from the list **through the RPC**;
- the interrupted-backfill merged id (only one pair's members) is denied by
  `AmbiguousLegacyPair` at every RPC: history, pagination, sync, receipts,
  cursor write, list, and write; membership stays at two rows and no message is
  added by the rejected write;
- a unique legacy conversation verifies and its history reads; the canonical v2
  conversation reads, pages, and syncs;
- existing-row resolution writes no membership; `getsert` refuses to rekey a
  pre-index legacy conversation and leaves no new mapping;
- concurrent `getsert` for one pair converges on one id and one mapping;
- a foreign row fails pagination and sync closed without leaking its id, while
  history withholds it; a foreign reader's cursor is not returned;
- a receipt or cursor write pointing at a message whose parties are outside the
  exact pair is rejected, with no notification to the foreign user.

Test cleanup deletes only the exact partitions and keys each test created
(`dm_lookup` by full pair, members by `(project, conversation, user)`, messages by
`(project, conversation)`, list rows by `(project, user, conversation)`, read
state by `(project, conversation, reader)`, claims by full scope) and asserts
every delete. A project-only `DELETE` is invalid for these tables and is not
used.

---

## 7. Unresolved defects and non-claims

Not fixed or not claimed here:

- **Live routing precedes persistence.** This guard covers authorization and
  storage access; it cannot prove a pre-persistence live frame was never
  emitted. That path needs its own containment decision.
- **Random legacy ids without a mapping.** A randomly minted legacy id cannot be
  derived from the pair, so `getsert` cannot detect it; it remains a backfill
  item and an inventory gap.
- **`truncated` is not resumable.** The list RPC reports incompleteness but has
  no continuation token; a future change needs a stable list cursor.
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
