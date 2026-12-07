# DM conversation identity: delimiter ambiguity defect

**Status: proven defect, unquantified exposure. No fix is included in this branch.**
This document is a read-only investigation at `848c4ca` (`feat/custom-wal`). It asserts only what
was executed or read in this tree. The *code* consequence is proven; the *production data*
consequence cannot be stated until the inventory in §8 is run against a snapshot.

Related documents state the same risk in passing: `ARCHITECTURE.md` §2 ("Additional baseline
risk"), `MIGRATION.md` §2c. This document is the independent verification, the exact collision
algebra, the isolation trace, and the remediation options. It does not authorise a production fix,
a rekey, or a WAL cutover.

---

## 1. The defect in one paragraph

`getsert_conversation_id` resolves a DM thread from an exact pair, and for a pair with no existing
row it mints `conversation_id = UUIDv5(NAMESPACE_OID, "project|user1|user2")` with the two user
ids sorted. The delimiter is not escaped and is not part of any validation alphabet: `|` (0x7C) is
ASCII graphic, so it passes `peroxo::validate::validate_id`, and the auth boundary accepts any
non-empty string up to 128 bytes with no charset check at all. Two distinct, individually valid
pairs can therefore produce the *same byte string* and hence the *same UUID*. `dm_lookup` keeps
them apart because its primary key is the pair; every other table is keyed by the conversation id.
The result is two unrelated DM threads sharing one message partition, one membership index, and one
entry per user in the conversation list. Reads are authorised against that shared membership, so a
member of either pair can read the other pair's messages. This is an encoding ambiguity, not a hash
collision: SHA-1 preimage resistance is irrelevant, and the outcome is deterministic.

---

## 2. Affected code paths

| Step | Location |
| --- | --- |
| Token issuance accepts arbitrary ids | `auth-service/src/handlers.rs:145-160` (`generate_user_token_handler`); only `is_empty` and `len() > 128` are checked. No charset, no `\|` rejection, no normalisation. |
| Gateway admits a literal delimiter | `peroxo/src/validate.rs:67-83` — `validate_id` requires `is_ascii_graphic()`, i.e. **0x21-0x7E inclusive**, which contains `\|`. Used for DM recipients and room ids at `peroxo/src/actors/user_session/session.rs:306,529` and for claim identity at `peroxo/src/actors/user_session/identity.rs:113-115`. |
| HTTP conversation-resolution endpoint | `peroxo/src/handlers/conversation.rs:26-117`; the only id check is `is_empty`/`len() > 128` at lines 62-76. `project_id` is compared to the token tenant (lines 33-44); the caller must be `user_id_1` or `user_id_2` (lines 47-58). |
| Sort + lookup + mint | `chat-service/src/queries.rs:773-836`: sort at 779-783, exact-pair `SELECT` at 785-793, mint at 812, `dm_lookup` insert at 814-824, membership insert at 826-833, `created_new = true` at 835. |
| The derivation itself | `chat-service/src/queries.rs:960-963` — `format!("{}\|{}\|{}", project_id, user_id_1, user_id_2)` then `Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes())`. |
| Membership write | `chat-service/src/queries.rs:843-865` — two plain `INSERT`s, no uniqueness or cardinality check. |
| Membership read / authorisation | `chat-service/src/queries.rs:902-943`; enforcement at `chat-service/src/chat_services.rs:95-115` (`authorize_conversation`), reached from `get_paginated_messages` (`:663`), `sync_messages` (`:840`), `fetch_conversation_history` (`:604`). |
| Send path mints the pair, no existence check | `chat-service/src/chat_services.rs:467-564` (`write_dm`): only length, self-pair and v1 message-id checks (472-508), then the claim (513-525), then `getsert_conversation_id` unconditionally (532-540). `peroxo` rejects only self and cross-tenant peers (`peroxo/src/actors/user_session/session.rs:21-46`, used at `:325`); there is no user registry anywhere. |
| Service-side id bound | `chat-service/src/chat_services.rs:78-80` — `within_id_bound` is length only, so it cannot reject `\|` either. |
| `created_new` consumed by callers | `chat-service/src/chat_services.rs:452-457`; `peroxo/src/handlers/conversation.rs:79-113`. |

The deterministic id was introduced to stop a *race* splitting one pair across two ids (comment at
`queries.rs:955-959`). It succeeds at that and introduces the inverse defect: two pairs collapsing
onto one id. There is no rekey or backfill that rewrites legacy ids — `chat-service/src/migrations/migration.rs:78-90`
creates tables only.

---

## 3. Permitted identifier alphabet (what the layers actually allow)

| Layer | Check | Does `\|` pass? | Does `b\|c` pass? |
| --- | --- | --- | --- |
| `auth-service` token issuance | non-empty, `len() <= 128` bytes | yes | yes |
| `peroxo` `validate_id` (WS recipient, room id, claim) | `is_ascii_graphic()` | yes (0x7C) | yes |
| `peroxo` `GET /conversations` | non-empty, `len() <= 128` | yes | yes |
| `chat-service` `within_id_bound` | non-empty, `len() <= 128` | yes | yes |

Effective alphabet at the point of collision: **any non-empty UTF-8 string of at most 128 bytes**,
because the auth boundary and `chat-service` do not restrict characters at all, and the only
graphic-ASCII gate (`peroxo`) includes the delimiter. The narrowest *proven* collision alphabet is
the 94-character graphic ASCII set (0x21-0x7E); the actual one is wider. Any remediation that
assumes the current alphabet is ASCII-graphic would be wrong for ids minted through auth-service.

`project_id` is generated as `peroxo_pj_<nanoid>` (`auth-service/src/tenant.rs:42-44`), so the
project component contains no `|` through the supported API. Collisions are therefore confined to
the two user components (see §4.3 for the cross-project variant and why it is not reachable).

---

## 4. Collision conditions

### 4.1 The equivalence

With `project_id` fixed and `|`-free (guaranteed by §3), the id depends only on
`R = u1 + "|" + u2` where `(u1, u2)` is the byte-sorted pair. Two pairs collide **iff their `R`
strings are equal**, i.e. iff the same string admits more than one split into an *ordered* pair.

For a string `R`, a split at a `|` position is valid when both sides are non-empty and
`left < right` (byte order, which `str` ordering uses). Define

```
splits(R) = { (R[..i), R[i+1..]) : R[i] == '|', both non-empty, R[..i) < R[i+1..] }
```

`getsert_conversation_id` chooses exactly one member of `splits(R)` (the one implied by the input).
A collision exists iff `|splits(R)| > 1`, and `|splits(R)|` pairs share the key. Consequently:

- The class is **not** "any id containing `|`". (`R = "a|b|a"` has one valid split.) It is any pair
  whose sorted concatenation admits a second monotone split.
- The number of aliased pairs on one key is the number of monotone splits: an `R` with *p*
  delimiters admits at most *p* ordered splits and therefore at most *p* distinct pairs sharing that
  key. A three-way merge is reachable (`a|b|c|d`), not just a pair.
- Placement matters: a leading `|` usually fails order (`"|"` = 0x7C sorts **after** every
  alphanumeric), a trailing `|` on the left component usually succeeds.

The common shape is a structured id: `org|user`, `tenant:1|alice`, `a|b` as a composite key. These
are exactly the ids a tenant backend plausibly mints.

### 4.2 Verified examples

Computed with the crate, not by hand (`Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes())`,
`uuid` 1.x as used by `chat-service`):

| project | pair | sorted key | UUIDv5 |
| --- | --- | --- | --- |
| `p` | `a`, `b\|c` | `p\|a\|b\|c` | `e8bc8410-7a7f-5c9b-bf12-7308b742f568` |
| `p` | `a\|b`, `c` | `p\|a\|b\|c` | `e8bc8410-7a7f-5c9b-bf12-7308b742f568` |
| `p` | `a`, `b\|c\|d` | `p\|a\|b\|c\|d` | `84b3b451-193f-543b-a368-dfcad3514a9d` |
| `p` | `a\|b`, `c\|d` | `p\|a\|b\|c\|d` | `84b3b451-193f-543b-a368-dfcad3514a9d` |
| `p` | `a\|b\|c`, `d` | `p\|a\|b\|c\|d` | `84b3b451-193f-543b-a368-dfcad3514a9d` |
| `p` | `a`, `b` | `p\|a\|b` | `4896b5c0-fc35-50c0-93f2-2338174b796f` (unique) |

The same input string is the whole mechanism; the last three rows show that one key can be shared by
three independent pairs, i.e. six member rows across three threads.

### 4.3 Project-boundary shift (reachable only out of band)

`"p"` + users `("a","b|c")`, and `"p|a"` + users `("b","c")`, also both key `p|a|b|c`. This requires
a `project_id` containing `|`, which the tenant API cannot mint (`tenant.rs:42-44`). It would become
reachable if project ids were ever imported or edited directly. Even then it is *aliasing*, not
merge: `direct_messages`, `user_conversations`, `conversation_members` and
`conversation_read_state` all include `project_id` in the partition key, so the partitions do not
coalesce. Recorded here so the invariant "conversation id is not globally unique" is not assumed
away by a future global inventory keyed on `conversation_id` alone.

### 4.4 Random legacy UUIDs

Not affected by this defect. Legacy conversations carry `Uuid::new_v4()` values; the derivation is
only consulted **after** the exact-pair `SELECT` misses (`queries.rs:785-812`), and the stored id is
never recomputed. Sequence: pair A has legacy random `R_A`; pair B (aliasing under the deterministic
scheme) mints `U_B ≠ R_A`; the `dm_lookup` primary keys differ, so nothing merges. Later `getsert`
for A returns `R_A` from the `SELECT`, and never consults the derivation. Two legacy random ids
cannot collide.

Two side notes that are *not* this defect: (a) if a pair has messages but no `dm_lookup` row, a
later `getsert` mints a deterministic id and splits the thread — pre-existing, documented at
`docs/CHAT_ORDERING_AND_IDENTITY.md`; (b) an already-aliased deterministic pair stays aliased
regardless of what happens to legacy rows.

---

## 5. End-to-end consequence (traced and reproduced)

Traced through the real schema (`chat-service/src/migrations/migration.rs:159-175, 370-386`,
`schema.txt:9-29`), and reproduced live against the disposable Scylla node on
`127.0.0.1:19043` with the real table definitions. Repro rows were deleted and the deletion
verified; no repository file and no production data was touched. Observed output, abridged:

```
A key=...|a|b|c uuid=e0647fa7-5c6f-591a-918d-209441e88821
B key=...|a|b|c uuid=e0647fa7-5c6f-591a-918d-209441e88821
lookup miss for (a,b|c) -> insert
lookup miss for (a|b,c) -> insert
--- dm_lookup rows
pair=(a,b|c) conversation=e0647fa7-...
pair=(a|b,c) conversation=e0647fa7-...
--- conversation_members count=4 members=["a", "a|b", "b|c", "c"]
--- direct_messages in one partition
a -> b|c: secret from pair 0: a->b|c
a|b -> c: secret from pair 1: a|b->c
caller "a" authorized on shared conversation: true
caller "a|b" authorized on shared conversation: true
```

Step by step, assuming pair A `(a, b|c)` resolves first and pair B `(a|b, c)` second, same project:

1. **`dm_lookup`** — primary key `(project_id, user_id_1, user_id_2)`
   (`migration.rs:370-386`). Two independent rows, each with the *same* `conversation_id`. The
   lookup remains correctly pair-scoped, which is why nothing detects the collision.
2. **`conversation_members`** — primary key `(project_id, conversation_id, user_id)`
   (`migration.rs:159-175`). Both calls write into partition `(p, U)`. The partition becomes the
   **union** `{a, b|c, a|b, c}`. The table comment (`queries.rs:838-842`) says these rows are what
   make authorization answerable "from a conversation id alone"; after the merge they answer *yes*
   for four principals across two threads.
3. **`direct_messages`** — primary key `((project_id, conversation_id), message_id)`
   (`schema.txt:9-18`). One partition. Both pairs' messages interleave by `timeuuid`; pagination,
   `next_cursor` (`chat_services.rs:705-708`) and `fetch_messages_after` (`queries.rs:305-345`)
   all operate on the union. Message *content* is not overwritten: `message_id` is minted server-side
   inside `claim_message_identity` (`chat-service/src/queries.rs:1136`, `Uuid::now_v1(&node_id())`),
   and the client supplies only `client_message_id`. That key is itself returned to every reader of
   the partition (`direct_message_to_proto`, `chat_services.rs:366-378`; proto `DirectMessage`
   field 7, `chat_service.proto:151`), so pair A also receives pair B's client-side idempotency
   keys. That is cross-pair data, though not by itself a privilege.
4. **`user_conversations`** — primary key `((project_id, user_id), conversation_id)`
   (`schema.txt:23-29`; writes at `queries.rs:397-440`). Each of the four users gets one row for
   `U`, and `last_message_id` is whichever pair wrote most recently. A member of pair A therefore
   sees the merged thread in their conversation list, with the latest activity possibly coming from
   pair B. That is a metadata disclosure before any message is opened.
5. **`conversation_read_state`** — primary key `((project_id, conversation_id), reader_id)`
   (`migration.rs:132-143`). One partition, up to four reader rows. `fetch_read_cursors`
   (`queries.rs:651-691`) selects **every** reader row in the partition, and both
   `GetPaginatedMessages` and `SyncMessages` return them as `read_state`
   (`chat_services.rs:346-353, 391-398`; proto `ReadCursor` carries `user_id`,
   `through_message_id`, `through_timestamp`, `read_at`, `chat_service.proto:231-238`, included at
   `:138` and `:206`). A member of pair A therefore learns pair B's **reader identities, the
   message each has read through, that message's timestamp and `read_at`** — a metadata disclosure
   independent of message text. The rows remain keyed by the authenticated reader, so one pair
   cannot *write* another reader's cursor; the leak is disclosure, not forgery.
6. **Authorisation** — the only check is membership in `(p, U)`
   (`chat_services.rs:95-115` → `queries.rs:902-912`). Every member row passes (four after a
   two-pair merge). `get_paginated_messages`, `sync_messages`, and `fetch_conversation_history`
   then return the whole partition.
7. **Proof of read** — which conversation id does a member of one pair hold? They do not need to
   know or guess it: `fetch_user_conversations` (`queries.rs:31-60`, RPC at
   `chat_services.rs:566-600`) returns `U` for every member, and the client passes that `U` back.

**Answer to the isolation question:** yes. After `GetSertConversation` hands both pairs the same
`U`, a member of pair A can read pair B's messages through `GetPaginatedMessages`,
`SyncMessages` / `fetch_messages_after`, and `FetchConversationHistory`, because membership in the
merged partition is the entire authorisation rule. The same responses also carry the other pair's
read cursors and, with each message, its `client_message_id` (step 5 and §7), so the disclosure is
not limited to message text. The reverse holds symmetrically, and with a 3-way key, for six
principals. This is a read-path consequence of the merge and does not depend on anything else in
the gateway.

**Write direction:** a member of pair A can send to their own peer and the message lands in the
shared partition, so pair B sees it. They cannot send *as* a pair-B user: `sender_id` comes from the
verified token (`peroxo/src/actors/user_session/session.rs` `tenant_user_id_clone`), and the claim
gate is scoped by sender (`queries.rs:974-981`). This is cross-pair injection into a thread, not
impersonation.

**What stays intact:** `message_identity` claims are keyed by the explicit scope
`(project, sender, kind, destination, client_message_id)`, not by conversation id
(`queries.rs:974-981`; `migration.rs:92-97`), so claims do not alias. Read-receipt notification
rejects a reader who is neither endpoint of the target message
(`chat_services.rs:271-291`), so a merged partition does not produce cross-pair receipt
notifications. Room messages are unaffected.

---

## 6. Severity and preconditions

**Defect severity: High as a data-isolation defect, with conditional exploitability.** Deterministic,
silent, bidirectional cross-user message *and metadata* disclosure within a project. The primitive
is reachable by an **ordinary authenticated end user** — not only by the tenant backend — with no
special privilege and without knowing the conversation UUID. It also violates the stated
authorization invariant ("conversation id alone determines membership"). Conditioning factors: a
pair whose ids carry the delimiter must exist or be manufacturable, and a *targeted* merge
additionally needs the victim pair's two ids.

**Exposure severity: unknown, cannot exceed the aliased set.** Proven code defect ≠ proven
production disclosure.

Preconditions, all required:

1. Same project (guaranteed merge scope; `project_id` is in every partition key and in the token).
2. Two distinct ordered pairs in that project whose sorted concatenations admit more than one
   monotone split (§4.1). At least one id in *each* pair must contain the delimiter; the other id in
   either pair may be an ordinary clean id. In a two-pair merge at most two of the four principals
   need a delimiter, and one or both of those may be fabricated.
3. **Both pairs are created, not provisioned.** No layer checks that a peer id exists: `write_dm`
   validates only length, self-pair and the message id, then resolves and mints the pair
   (`chat_services.rs:472-540`), and `GET /conversations` mints it directly
   (`peroxo/src/handlers/conversation.rs:26-117`). Sending a DM to a fabricated `|`-composite peer
   creates that half; `GET /conversations` creates it with no claim and no message when the caller's
   token id is one of the two ids. No `generate_user_token` call for the fabricated peer is needed,
   and there is no user registry to check against.
4. **Neither pair already has a `dm_lookup` row with a different (legacy random) id.** This is the
   `SELECT`-before-mint ordering; a legacy row for either pair prevents the merge (§4.4).
5. At least one side reaches the mint path; the second side is the one that joins silently and is
   told `created_new = true`.

Who can cause it:

- **An ordinary end user, with no tenant secret and no user directory.** Given a token for their own
  id, a user creates an aliasing half in either of two ways: (a) `WriteDM` to any `|`-composite peer
  that does not exist — the claim accepts any graphic id and the resolution that follows is
  unconditional; or (b) `GET /conversations` naming themselves plus any peer, which mints the pair
  with no claim and no message. They do not need a token for the fabricated peer, because nothing
  ever checks that the peer exists. Targeting a *specific* victim pair still requires knowing or
  guessing its two ids (at least one of which carries the delimiter); the accidental variant needs
  no attacker at all.
- **The tenant's own backend** can do the same deliberately, or blindly by deriving ids from
  upstream input (SSO subject, customer-chosen handle). It is trusted for that project, so for it
  this is a silent integrity failure rather than escalation — but it is not a required actor.
- **Never cross-tenant**: the project is in every partition key, the gateway rejects a
  cross-project recipient (`peroxo/src/actors/user_session/session.rs:29-31`), and
  `project_id` is compared to the token tenant
  (`peroxo/src/handlers/conversation.rs:33-44`).

Pre-seeding follows from the same primitive: the fabricated half is a durable `dm_lookup` row, so a
collision can be staged before either real victim id is provisioned, and the merge completes the
moment a real user whose id is the colliding string first sends or opens a conversation. "Those ids
are not in use yet" is therefore not a mitigation.

Practical likelihood: low if user ids are UUIDs or opaque subject strings; material if any tenant
uses composite ids (`org|user`, `tenant:1|user:7`), which is the exact shape this defect breaks.
Because a user can name a fabricated peer, a delimiter-shaped id can be exercised without any
provisioning step — which makes the "ids are opaque UUIDs" assumption the only real constraint. The
incidence cannot be estimated from the code.

---

## 7. Blast radius

If a collision exists, for that conversation in that project:

- **All history**, both directions, unbounded in time. Not only messages written after the merge.
- **Up to four (or 2n) member rows**, and every *real* principal among them can read the merged
  thread and inject into it. A fabricated member row cannot authenticate, so fabrication only
  serves to create the pair (§6 precondition 3); the exposure is carried by the real principals.
- **Conversation-list metadata** (`last_message_id`) leaks activity from the other pair to all four.
  Ordering and unread semantics are merged and cannot be reconstructed after the fact.
- **Read-state disclosure**: `GetPaginatedMessages` and `SyncMessages` return every reader row in
  the partition, so each pair learns the other pair's reader identities, the message each has read
  through, that message's timestamp and `read_at` (§5 step 5). One pair's cursor can also advance
  past the other pair's messages, so unread state is not attributable to the right thread.
- **Client-key disclosure**: every returned message carries `client_message_id`, so pair A receives
  pair B's client-side idempotency keys. No privilege, but cross-pair data.
- **Not** affected: other projects, room messages, message-identity claims, receipt recipients,
  legacy random-UUID threads, and row *overwrites* (clients cannot choose `message_id`; a holder of
  the chat-service service secret already has broader power and is outside this trust boundary).
- **Operational amplifier:** `BACKFILL_CONVERSATION_MEMBERS=1` (`migration.rs:439-470`) re-derives
  membership from `dm_lookup` and would *write* the 4-member union into any already-aliased
  conversation. On a project with a detected collision, backfill must not run before the split
  (§10), or it makes the widened authorisation explicit and persistent.

---

## 8. Historical inventory (read-only; run before any claim about data)

CQL has no `GROUP BY`/`HAVING`, so these are full scans with client-side grouping. `dm_lookup` is
one row per pair and is the cheap source; `conversation_members` is one row per member; the message
check is scoped to the candidates the first two find.

### 8.1 Exact-pair aliasing (sufficient proof)

```
SELECT project_id, user_id_1, user_id_2, conversation_id FROM affinity.dm_lookup;
```

Group by `(project_id, conversation_id)`; flag groups with `count(distinct (user_id_1, user_id_2)) > 1`.
This is exact and needs no message scan: two rows with the same conversation id and different pairs
*is* the defect, independent of whether any message has been written.

### 8.2 Classification without trusting the id (cross-check)

For each `dm_lookup` row recompute `uuid5(NAMESPACE_OID, f"{p}|{u1}|{u2}")`:

- equal → derived row, include in 8.1's grouping;
- not equal → legacy random (or a future v2 scheme, which must be recomputed separately);
- derived rows that fall into a group of size 1 are healthy.

This distinguishes "same id by construction" from "same id by accident" and is the check that
survives a future re-derivation.

### 8.3 Membership cardinality

```
SELECT project_id, conversation_id, user_id FROM affinity.conversation_members;
```

Flag `(project_id, conversation_id)` groups with `count(distinct user_id) > 2`. A healthy DM has
exactly 2 (1 indicates a partial backfill). A two-way merge yields 4, a three-way merge 6. This is
positive evidence the union was actually written, which is what widens authorisation.

### 8.4 Message party mismatch (proves content interleaving, not just authorisation)

For each candidate from 8.1/8.3:

```
SELECT sender_id, recipient_id FROM affinity.direct_messages
WHERE project_id = ? AND conversation_id = ?;
```

Distinct unordered `{sender, recipient}` pairs > 1 ⇒ messages from more than one pair are physically
in the partition. This is the difference between "authorisation is widened" and "foreign *content* is
present": 8.3 can prove the widened membership and (where cursors exist) the reader-identity
disclosure, but only this query supports a statement that another pair's message text was stored in
a thread this user can read.

### 8.5 Delimiter inventory (scope of the population, not the defect)

```
SELECT project_id, user_id_1, user_id_2 FROM affinity.dm_lookup WHERE user_id_1 LIKE '%|%' ALLOW FILTERING;
SELECT project_id, user_id_1, user_id_2 FROM affinity.dm_lookup WHERE user_id_2 LIKE '%|%' ALLOW FILTERING;
SELECT project_id, conversation_id, user_id FROM affinity.conversation_members WHERE user_id LIKE '%|%' ALLOW FILTERING;
```

Counts the pairs that can participate in an alias. This is the complete *population* for today's
encoding — a pair with no literal delimiter cannot alias at all — but it over-counts *actual*
aliases, because most such pairs admit exactly one valid split.

### 8.6 Result handling

- 8.1 empty and 8.3 has no group > 2 ⇒ no proven aliasing in the scanned data. State the scan
  boundary (snapshot time, keyspaces/nodes) with the result.
- 8.1 non-empty ⇒ **incident**, not a bug fix. 8.4 decides whether content exposure is proven.
  Preserve the two `dm_lookup` rows and both pairs before any split; they are the evidence.
- 8.3 > 2 with 8.1 empty ⇒ investigate: stale/manual rows, or a defect path not covered here.

**I cannot state whether current production data is affected.** Nothing in this repository records
it, the cluster on this host is a disposable development node, and no tenant inventory was run.
Anyone asserting "no data was exposed" or "data was exposed" without 8.1-8.4 is guessing.

---

## 9. Remediation options

Each option is scoped to this defect. None of them is a general security programme.

### 9.1 Option 1 — boundary hardening (reject `|` / restrict the alphabet)

Reject `|` (or restrict to `[A-Za-z0-9._:-]`) in: `auth-service/src/handlers.rs:153-160`,
`peroxo/src/validate.rs:67-83`, the length check at `peroxo/src/handlers/conversation.rs:62-76`, and
`chat-service/src/chat_services.rs:78-80`.

- **Compatibility cost is real and asymmetric.** `auth-service` performs no charset validation
  today, so any tenant using a space, a slash, a colon sequence, unicode, or `|` in an id is
  affected. Ids already issued live in Redis tokens and in `dm_lookup`/`conversation_members`; a
  check at issuance does not revoke them.
- **Must be creation-only.** Applying it to reads/history would make existing threads unreadable,
  converting a data-integrity bug into an outage. Therefore the enforcement point that actually
  matters is pair creation (`getsert_conversation_id`), not the token endpoint.
- Does not fix existing collisions, and only closes today's delimiter. A future change of separator
  reopens the class.

**Narrow variant, recommended as the immediate stopgap:** do not touch the alphabet. At mint time,
compute `splits(R)` (§4.1) and return a typed error if `|splits(R)| > 1`. Precision on "writes
nothing": no `dm_lookup`, `conversation_members` or `direct_messages` row is written, but the
identity claim is **already** written before resolution (`chat_services.rs:513-525`, and the
gateway claims even earlier at `peroxo/src/actors/user_session/identity.rs:280`), so a rejected
send leaves a claim and its canonical message id behind. That is existing claim semantics; the
guard is not atomic with it and must not be described as all-or-nothing.

The guard must derive `R` with the **same delimiter constant** as
`deterministic_conversation_id` — today an inline `"|"` at `queries.rs:961`. Extract a shared
constant and use it in both, or the two encodings can drift and the guard protects a different key
from the one hashed.

No schema, no compatibility break for non-ambiguous ids, and complete for new **deterministic**
pairs *provided every mint path is guarded*: if every created key has exactly one valid split, no
two created pairs can share a key. It does not cover a collision with a legacy random v4 UUID
(about 2^-122), and it does not fix existing aliases; Phase 3 adds the stored reverse-map
invariant. Cost: legitimate `|`-containing ids cannot *start* new conversations until Option 3
lands; existing threads keep working because the `SELECT` runs first. ~30 lines plus a typed error,
unit-testable if the mint is extracted from the DB call. It is a DB-side guard where the pair is
resolved, **not** the pre-append WAL guard (§9.5).

### 9.2 Option 2 — collision-rejecting reverse map before insert

New table:

```
conversation_pair (project_id text, conversation_id text, user_id_1 text, user_id_2 text,
                   created_at timestamp, PRIMARY KEY ((project_id, conversation_id)))
```

On mint: `INSERT ... IF NOT EXISTS`, read `[applied]` and the stored row. Same exact pair ⇒
idempotent/racing writer, proceed. Different pair ⇒ typed `ConversationIdConflict`, write nothing to
`dm_lookup` or `conversation_members`. Backfill the table from `dm_lookup` with `IF NOT EXISTS`;
conflicts found during backfill are precisely the historical collisions and go to quarantine.

- **Benefit:** the invariant becomes stored and enforced, not recomputed; it survives any future
  encoding change (v2/legacy accidental collision), and it catches history on first touch.
- **Cost:** an LWT on the conversation-creation path — roughly 2-4× a normal write and quorum
  availability coupling, on a path that today is a plain `INSERT`. Needs a second table, a backfill
  job, and an explicit rule that an LWT timeout is retried and never downgraded to a plain insert
  (that would silently take the last writer). Ordering with the existing `dm_lookup` insert must be
  specified; the LWT is the only "first writer wins" primitive available here because a plain
  upsert overwrites.

### 9.3 Option 3 — versioned canonical encoding for new pairs

Length-prefix the components and hash under a v2 namespace:

```
key = 0x02 || u32_be(len(p)) || p || u32_be(len(u1)) || u1 || u32_be(len(u2)) || u2
conversation_id = UUIDv5(NAMESPACE_OID_V2, key)
```

- **A new namespace alone does nothing** — the collision is in the plaintext, so the length prefix is
  the fix; the namespace is only for auditability. (NUL delimiting is not safe: ids may contain any
  UTF-8.)
- Applies to minting only; stored ids stay authoritative and the `SELECT`-first flow is unchanged,
  so legacy random and legacy deterministic rows keep working.
- **Cost:** two derivations coexist. No client-side re-derivation exists in this tree (the gateway
  always calls GetSert and clients receive the id), but a future verifier or migration must not
  assume a single scheme. Either record the scheme in a `derivation tinyint` column on `dm_lookup`,
  or recompute both schemes and compare (exactly one matches for a healthy row).
- **Benefit:** removes the defect for all new conversations without rejecting ids, without an LWT,
  and without an alphabet break. Does not detect history — that is Option 2 + §8.

### 9.4 Option 4 — historical split migration (approval required, not silent rekey)

For each conversation proven aliased (§8) with pairs P (keep) and Q (move):

1. Choose a new id `N` for Q (v2 derivation or random); never reuse `U`.
2. **Quiesce writes for the project** (or fence the conversation). Copying a live partition loses or
   duplicates concurrent writes.
3. Copy Q's `direct_messages` rows to partition `(p, N)`, rewriting only `conversation_id`;
   `message_id`, sender, recipient, text and timestamps are unchanged. Idempotent on
   `(p, N, message_id)`.
4. Copy Q's two `conversation_members` rows to `N`, Q's `conversation_read_state` rows to `N`, and
   rewrite Q's `user_conversations` rows to `conversation_id = N` with `last_message_id` recomputed
   from Q's rows in the new partition.
5. Verify: message count and a per-partition digest before/after, membership cardinality 2 for both
   `U` and `N`, and no message in `U` whose party is Q.
6. Delete Q's rows from `U` only after verification, then unfreeze. Keep a snapshot for rollback.
7. **Never rekey P.** P keeps `U`, so P's clients are untouched; only Q's clients see a new id and
   must be told (the id they hold now points at a partition that is no longer theirs).

Not silent, and not a security fix for what already happened: splitting removes future access but
cannot un-display content already read. Whether to notify principals is an owner decision, not an
engineering one, and must follow 8.4.

Dual-read is an alternative to downtime, but it means serving `U` and `N` and reinterpreting `U` per
caller — unbounded special-case logic in the authorisation path. Prefer a short quiesce.

### 9.5 Option 5 — WAL migration gate

`docs/wal/RECORD_FORMAT.md` §2 already derives `stream_key` from the exact length-framed
`(project_id, kind, party_a, party_b)`. That design is immune to this defect, and
`IDENTITY_AND_DEDUPLICATION.md` / `MIGRATION.md` §2c already forbid using the conversation UUID as a
stream identity. The gate is on the *mapping*, not the format:

- Block cutover for any project where §8.1 or §8.3 finds an aliased conversation. A legacy
  conversation UUID there maps 1:N to exact pairs, so the importer cannot prove which messages
  belong to which pair, and `stream_seq` per exact pair would be assigned over a partition that
  contains foreign rows.
- Block cutover for any pair that maps to more than one conversation id (legacy random plus
  deterministic orphan); that is a 1:N the other way and would split one thread into two streams.
- Release condition: the inventory is empty for the project, **or** every aliased conversation is
  explicitly quarantined and its messages are excluded from the initial dataset with a written,
  approved disposition. Silent exclusion is not acceptable; neither is silent rekey.
- **Phase 1 is not this control.** The local pair guard required by `MIGRATION.md` §2c and
  invariant I15 (`IDENTITY_AND_DEDUPLICATION.md:625`) must reject with a typed
  `ConversationIdentityCollision` *before append and live*. Phase 1 runs inside
  `getsert_conversation_id`, i.e. inside `WriteDM`, which the WAL design reaches only **after**
  LocallyAccepted. Under that design a collision typed at Phase 1 is a post-append quarantine
  outcome, not a pre-append rejection. Phase 1 reduces the database-side merge; it does not satisfy
  I15, and the pre-append guard remains a separate deliverable.

---

## 10. Recommended sequence (smallest safe)

Ordered by risk removed per unit of change. Each step is independently deployable and reversible.

1. **Phase 0 — measure, freeze (now, no code).** Run §8 against a snapshot; record the scan boundary
   and result. Freeze WAL cutover for any project that is not clean (Option 5). Do not run
   `BACKFILL_CONVERSATION_MEMBERS` on a project with a detected collision (§7).
2. **Phase 1 — creation-time ambiguity guard (small PR, hours).** The narrow variant of Option 1:
   extract the mint into a pure function that shares the delimiter constant with
   `deterministic_conversation_id`, and return a typed error when `|splits(R)| > 1`. It writes no
   `dm_lookup`, `conversation_members` or `direct_messages` row; the identity claim made earlier in
   the send path remains, which is expected. No schema, no alphabet change, no effect on reads.
   This stops new delimiter merges immediately and is complete for new deterministic pairs. It does
   not cover a legacy random-UUID collision (negligible) and does not repair existing aliases;
   those are Phase 3/4. It is **not** the §2c/I15 pre-append guard: a collision typed here arrives
   after LocallyAccepted in the WAL design and is a post-append quarantine, not a pre-append
   rejection (§9.5).
3. **Phase 2 — v2 encoding (small PR).** Option 3 for new pairs, so `|`-containing ids remain
   usable and the class is closed at the root. Keep Phase 1's guard as a defensive assertion on the
   legacy path. Decide and document how a row's derivation scheme is determined.
4. **Phase 3 — reverse map (medium PR).** Option 2. Backfill with `IF NOT EXISTS`; every conflict is
   quarantined, never resolved. Review the LWT availability/latency impact on the creation path
   before enabling.
5. **Phase 4 — split only proven collisions (operational, separate approval).** Option 4, per
   runbook, with quiesce and verification, after Phases 1-3 are live so the split cannot be
   re-merged.
6. **Phase 5 — WAL cutover.** Only after Phase 0 is clean or Phase 4 is complete, or with explicit
   per-conversation quarantine.

Why not start with Option 1's alphabet rejection: it is a product/API break of unknown size, it does
not fix history, and it is not the root cause. Why not start with Option 2: it is the heaviest
operational change (LWT + new table + backfill) and Phase 1 already stops the bleeding for free.
Why Phases 1 and 2 are separate: Phase 1 is deployable today and buys time; Phase 2 is the durable
fix and needs a scheme decision.

---

## 11. Approval gate

No step beyond Phase 1 may proceed without all of the following recorded:

- [ ] §8 inventory run against a stated snapshot, with raw output retained and the scan boundary
      written down.
- [ ] Review by the project owner **and** a second reviewer who did not write the change; the
      review must include the collision test and the compatibility decision for ids containing `|`.
- [ ] A written disposition for every aliased conversation found: split (Option 4), quarantine
      (excluded from WAL with named owner), or explicitly accepted with justification.
- [ ] For Phase 3: measured LWT latency/availability on the target topology, and a rule that an LWT
      timeout never falls back to a plain insert.
- [ ] For Phase 4: quiesce window, verification queries, rollback (pre-split snapshot), and a
      decision on principal notification if §8.4 proves foreign content was present.
- [ ] For Phase 5: the WAL gate conditions in §9.5 satisfied per project.
- [ ] No schema change, no message rewrite, no conversation rekey, and no WAL cutover without this
      gate. A docs-only branch does not carry that authorisation.
- [ ] Phase 1 is not recorded as satisfying the §2c/I15 pre-append requirement, and reviewers
      accept that a rejected mint leaves an identity claim behind (§9.1).

---

## 12. Required tests

Unit (no Scylla, run in `cargo test`):

1. `deterministic_conversation_id("p","a","b|c") == deterministic_conversation_id("p","a|b","c")`
   — documents the defect while it exists and flips to `!=` when Phase 1 changes the behaviour.
   Include the 3-way group from §4.2 and the project-boundary case from §4.3.
2. `splits(R)` table: ambiguous (`a|b|c`, `a|b|c|d`), unique (`a|b|a`, `a|b`, no delimiter), edge
   placement (leading `|` fails order, trailing `|` on the left succeeds), and a 128-byte id at the
   bound.
3. Guard returns the typed error and writes **no `dm_lookup`, `conversation_members` or
   `direct_messages` row**. The identity claim is expected to remain, because it is written earlier
   in `write_dm` (and by the gateway before that); the test must assert the claim row is unchanged
   rather than absent, and the guard must not be documented as all-or-nothing. Requires extracting
   minting from `getsert_conversation_id` so it can be tested without a `Session`. This extraction
   is the main structural change of Phase 1 and should be reviewed as such.
4. The guard and the derivation share one delimiter constant: assert that the key the guard
   classifies is byte-identical to the key hashed by `deterministic_conversation_id` (or that the
   `format!` uses the same `const`), so a future separator change cannot desynchronise them.
5. Legacy compatibility: a pair whose `dm_lookup` row exists is returned unchanged and never
   re-derived (§4.4).

Integration (`#[ignore]`, disposable node on 19043, mirrors `tests_scylla.rs` conventions):

6. Pair A then pair B in one fresh project: B gets the typed conflict (or a different id after
   Phase 2), `dm_lookup` has two rows with *distinct* ids, `conversation_members` has 2+2 rows, and
   `get_paginated_messages` from a member of A with B's id is `permission_denied`.
7. The inverse regression: a legacy random row for pair A plus a mint for the aliasing pair B must
   produce distinct ids and no merge.
8. Membership backfill on a clean project adds exactly two members per conversation.
9. **Ordinary-user creation path (precondition 3).** With a token only for a clean id `c`, send a
   DM to a fabricated `a|b` that has no token and no prior record. Assert `dm_lookup` gains the
   sorted pair (`a|b`, `c`), the message is persisted, and nothing rejected the non-existent peer.
   This is the test that would fail if an existence check were added.
10. **`GET /conversations` creation path.** With a token for `b|c`, request the pair `(a, b|c)`.
    Assert the `dm_lookup` row and membership rows exist with no message and no claim written.
11. **Read-state and client-key disclosure.** After both pairs advance read cursors, call
    `get_paginated_messages` as a member of A and assert the response contains a `ReadCursor` whose
    `user_id` is a member of B, with its `through_message_id`/`through_timestamp`/`read_at`, and
    that a returned message carries pair B's `client_message_id`. This pins the metadata blast
    radius, which is independent of message text.

Inventory fixture (proves the §8 queries before they touch real data):

12. Seed two `dm_lookup` rows sharing a `conversation_id`, four member rows, and one message per
    pair; assert 8.1, 8.3 and 8.4 all flag it. Seed a clean project and assert none do. The live
    reproduction in §5 is exactly this fixture and passed.

---

## 13. What would falsify this document

- A `dm_lookup` write path that rejects or repairs an id already present under another pair. There
  is none at `848c4ca`: `queries.rs:785-835` is a pair-scoped `SELECT` followed by an unconditional
  `INSERT`.
- A charset rule at any layer that excludes `|`. There is none; `is_ascii_graphic` includes it and
  the auth boundary has no charset check.
- A `conversation_members` or message read that re-derives the expected pair from the uuid and
  compares. There is none: authorisation is `membership_contains` over the partition.
- A recipient-existence check or user registry on the send or resolution path. There is none:
  `chat-service` has no user table, the gateway checks only self and project
  (`session.rs:21-46`), and `write_dm` mints the pair unconditionally (`chat_services.rs:532-540`).
- An external client that derives the conversation id locally and would break under Phase 2. None
  found in this tree.
