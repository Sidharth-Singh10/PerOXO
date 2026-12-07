# Conversation isolation: containment, canonical identity, and inventory

**Branch:** `fix/conversation-isolation`, based on the frozen reliability commit
`4646ed2dcc7996c4233ff38c53b1688552cc5736` (the code is byte-identical to
`feat/custom-wal`; that branch adds documentation only).
**Status:** containment and creation-side fix implemented; historical data not
touched. No schema change, no lightweight transaction, no rekey, no merge, no
delete.
**Independent verification:** the defect was reproduced independently against
`4646ed2` (static trace plus a separate UUIDv5 computation) before this change.
The verification confirmed the collision algebra, the missing charset checks,
the absence of any user registry, the membership-only authorization, and the
fact that a creation-only fix leaves existing merged conversations readable.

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

## 2. What this branch changes

### 2.1 Canonical v2 identity for new conversations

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
- **No silent change for existing rows**: `getsert` still performs the exact-pair
  `SELECT` first and returns the stored id; only a new pair is minted with v2.

The legacy derivation is retained as `legacy_conversation_id` **for
classification only** and is documented as unsafe to mint with.

### 2.2 Containment on authorization, not just creation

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

Applied at:

| Path | Enforcement |
| --- | --- |
| `fetch_conversation_history` | `authorize_conversation` |
| `get_paginated_messages` | `authorize_conversation` |
| `sync_messages` | `authorize_conversation` |
| `mark_conversation_read` | `conversation_membership` now returns `Other` unless the pair is exact |
| `validate_read_receipt` | same, via `validate_read_target` |
| `write_dm` | verifies the resolved id before writing; refuses a merged partition |
| `fetch_user_conversations` | hides any row whose mapping is not exact |

Trace of the attack: a merged id has four members, so
`MembershipCardinality { members: 4 }` is returned for **every** caller,
including callers who legitimately own one of the two merged pairs. No read,
write, receipt, cursor, or list entry is served from that id until the data is
split by an approved operational step.

### 2.3 Why cardinality plus reverse mapping

Either check alone is insufficient:

- cardinality alone catches today's merged shape but not a future 1:1 mistake
  where two members remain while the pair-to-id mapping is wrong;
- reverse mapping alone would pass for a caller whose own pair row still points
  at a merged id, because that is precisely what the defect left behind;
- together they require "the id is this pair's id" rather than "the id contains
  a row for me".

Duplicate member rows (the same user inserted twice) are deduplicated, so a
retry is not mistaken for a fourth member.

---

## 3. Availability and rollout

**Pre-fix merged conversations become unreadable to all four members.** This is
deliberate: the alternative is serving foreign content. The deny is logged at
`warn` with `project_id`, `conversation_id`, `caller_user_id`, and the verdict.
Operators must treat such a log line as an inventory hit and schedule the split
in §4; it is not a transient error.

Other consequences:

- A conversation that predates the membership index and has zero rows was already
  fail-closed; it remains so (`Unknown` for receipts, denial for reads) and must
  be backfilled before use. This branch does not run a backfill.
- A legitimate legacy random id with two correct members and a correct pair row
  verifies exactly and is unaffected (unit and integration tests).
- `write_dm` now performs an extra verification after resolution. On a healthy
  conversation it is two point reads; on a merged one it returns
  `failed_precondition` and writes nothing. The identity claim is created
  earlier in the send path and remains, as it always has; the guard is not
  described as all-or-nothing.
- No busy loop or new LWT is added to the send path. Phase 3's stored reverse
  map (with `IF NOT EXISTS`) is still the durable enforcement and is not
  implemented here.

Deployment order is contain first, then measure, then split:

1. Deploy this branch. Every new pair gets a v2 id; every merged id stops
   serving.
2. Run the read-only inventory in §4 against a snapshot and retain the output.
3. For each finding, record a disposition (split, quarantine with a named owner,
   or explicit acceptance). Only then run the split runbook.
4. The Phase 3 reverse map and the WAL import gate remain separate approvals.

---

## 4. Historical inventory (read-only)

`chat-service/src/conversation_isolation.rs` contains the pure auditor and the
queries; `conversation_isolation_tests.rs` contains an `#[ignore]` runner that
executes those queries and prints the findings. It performs `SELECT`s only.

```text
SCYLLA_TEST_HOST=<snapshot node> SCYLLA_CONSISTENCY=One \
PROJECT_FILTER=<project> \
  cargo test inventory_snapshot_reports_findings -- --ignored --nocapture
```

Findings:

| Finding | Meaning |
| --- | --- |
| `SharedConversationId` | more than one `dm_lookup` pair shares one id (the proven defect) |
| `MembershipCardinality` | a conversation does not have exactly two members |
| `MessagePartyMismatch` | a message's parties are not the single pair stored for its id |
| `AmbiguousLegacyKey` | a `dm_lookup` pair's legacy key has more than one canonical split |

Limitations, stated so an empty report is not over-read:

- It is **boundary-scoped**: only the rows read are classified. Without
  `PROJECT_FILTER` the three tables are scanned in full; record the snapshot
  time, node, keyspace, and row counts with the result.
- It relies on `dm_lookup` and `conversation_members` being present. An id
  created out of band with no `dm_lookup` row is reported only through a
  message-party mismatch, not attributed to an owner.
- It does not read message content, receipts, or metadata payloads; it proves
  partition sharing and party mismatch, not what was displayed.
- It never splits, deletes, merges, rekeys, or backfills. Finding handling is an
  owner decision recorded outside this tool.
- It was exercised against synthetic fixtures and the disposable-node tests in
  this branch; it has **not** been run against production data, which requires
  explicit authorization and a snapshot.

---

## 5. Tests

Unit (`cargo test`, no database):

- legacy collision reproduces the documented ids (the defect stays proven);
- v2 separates every colliding pair, is order-independent, tenant-bound, and
  length-framing safe;
- `legacy_key_splits` table (unique, ambiguous, three-way, leading delimiter);
- derivation scheme classification (v2 / v1 / unknown random);
- containment: exact pair accepted; four members, three, one, zero, caller not a
  member, missing mapping, wrong mapping, duplicate member row;
- inventory flags a seeded alias, clears a clean project, and does not treat an
  empty scan as global safety.

Integration (`#[ignore]`, disposable node): colliding pairs receive distinct ids;
a seeded merged id is denied to all four callers, excluded from lists, and still
retains its rows; a legitimate legacy random id verifies; verification is
tenant-scoped.

---

## 6. Remaining work and related findings

Not in this change:

- Phase 3: stored reverse map with `IF NOT EXISTS`, backfill, and a measured LWT
  decision. The current rule recomputes the mapping per call.
- Phase 4: split of proven aliases (quiesce, copy, verify, delete, notify). The
  runbook and approval are required; this branch only stops the bleed.
- WAL cutover gate: any project with a finding remains blocked from import.
- Gateway hardening: `GET /conversations` has no rate limit and still accepts
  ids containing `|`; the defect is closed at the derivation, but rejecting the
  delimiter at creation would reduce the legacy surface. Rejecting it on reads
  would break existing threads and is not done.

Related findings from the independent verification that are outside this
defect's scope:

- the feature-gated Mongo persistence path builds `"{sender}_{receiver}"` with
  an underscore and parses ids as `i32` with `unwrap_or_default` — the same
  alias class with a different delimiter if that feature is enabled;
- the room registry key uses `"{project}:{room_id}"`; it is injective only
  because project ids are generated without `:`;
- non-ASCII ids are accepted by token issuance but rejected by the WebSocket
  `validate_id`, and no Unicode normalization is applied.
