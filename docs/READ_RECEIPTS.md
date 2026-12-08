# Read receipts (one-to-one messages)

A read receipt is a **seen** confirmation: the receiver's client reports that
it displayed messages in an active, visible conversation. The server cannot
prove a human looked at the screen; it can only record what the client
reported and deliver that to the sender.

This is separate from delivery. `MessageAck` already reports whether a message
was delivered (`Persisted`) or not (`NotDelivered`); read receipts add a third,
later state: **seen**.

Scope: direct messages only. Room messages and per-message privacy settings are
not covered by this version.

## Data model

One row per `(project, conversation, reader)`:

```sql
CREATE TABLE conversation_read_state (
    project_id text,
    conversation_id text,
    reader_id text,
    through_message_id timeuuid,
    through_timestamp timestamp,
    updated_at timestamp,
    PRIMARY KEY ((project_id, conversation_id), reader_id)
);
```

The row is a **cursor**, not a per-message flag: "this reader has read the
conversation through `through_message_id`". Updating older messages is
unnecessary, and the cursor cannot regress:

- A receipt is only valid when the cursor message exists in that conversation
  and the reader is one of its two endpoints. The cursor may point at either
  participant's message: reporting the newest displayed message is the natural
  client behaviour, and reading your own message still implies you read
  everything before it. A reader cannot acknowledge a message from another
  conversation or tenant.
- The notification always goes to the **other** participant. The reader cannot
  choose who is notified.
- Writes carry a Scylla write timestamp derived from the message's timeuuid,
  so Scylla's last-write-wins rule keeps the newest cursor. A stale or
  duplicate receipt is a no-op; no read-modify-write or lightweight
  transaction is needed.
- An absent row means "nothing confirmed read yet".
- **An empty membership index is pending, not denied.** If
  `conversation_members` has no rows for the conversation, a receipt is
  answered as `Retryable` and nothing is authorized or notified. A live message
  can be visible before its write created the index. Once rows exist, the
  receipt additionally requires the exact `dm_lookup` pair: member rows without
  a mapping are a permanent quarantine denial, not ownership.
- **Historical cursors are target-validated on read.** Pagination and sync
  return a cursor only when the cursor message's parties are the exact
  authorized pair. A cursor whose target is missing, foreign, or unreadable is
  withheld; its id and timestamp are never serialized. `MarkConversationRead`
  applies the same check to the stored cursor it reads back, so an older foreign
  row that won last-write-wins is not acknowledged. This covers rows written
  before the write-time receipt check existed.
- `BACKFILL_CONVERSATION_MEMBERS=1` copies members from existing `dm_lookup`
  rows. It cannot create a missing `dm_lookup` or restore a lost mapping; those
  require operator reconciliation.

## Wire protocol

Read receipts travel over the **existing WebSocket connection**, as their own
JSON events.

### Receiver reports seen

Client → server:

```json
{
  "MarkConversationRead": {
    "conversation_id": "8f14e45f-ceea-5678-9abc-def012345678",
    "through_message_id": "018f2c1a-...-v1-message-uuid"
  }
}
```

`through_message_id` must be a server-issued message id (a timeuuid) from that
conversation, and the reader must be one of its endpoints. Clients should send
the newest message they have displayed, whether it is inbound or their own.

Server → reporting reader, once the write is durable:

```json
{
  "ReadReceiptAck": {
    "conversation_id": "8f14e45f-ceea-5678-9abc-def012345678",
    "through_message_id": "018f2c1a-...-v1-message-uuid",
    "status": "Persisted"
  }
}
```

`status` is one of:

| Status | Meaning | Client action |
|---|---|---|
| `Persisted` | The cursor is stored. `through_message_id` is the authoritative stored cursor and may be ahead of the request. | Advance local state to at least this cursor; stop retrying. |
| `{"Retryable": "..."}` | The receipt may succeed later (message not persisted yet, database unavailable, timeout). | Keep it queued and retry with backoff. |
| `{"Failed": "..."}` | The receipt is invalid (not a participant, wrong reader, malformed id). | Drop it and report the error. |

### Sender is notified

Server → other participant (the sender of the acknowledged message, or the
peer when the cursor points at the reader's own message):

```json
{
  "ConversationRead": {
    "conversation_id": "8f14e45f-ceea-5678-9abc-def012345678",
    "reader": { "project_id": "project-1", "user_id": "alice" },
    "through_message_id": "018f2c1a-...-v1-message-uuid",
    "through_timestamp": 1763550000123
  }
}
```

The notification recipient is resolved by the server from the conversation's
two members. The reader cannot choose who is notified.

Clients mark their own outgoing messages as seen when
`message.timestamp <= through_timestamp`, and never move the cursor backwards.
Comparing `through_timestamp` avoids parsing or ordering timeuuids in the
client.

### Restoring state after reconnect

`ChatHistoryResponse` and `SyncMessagesResponse` carry the durable cursors for
both participants:

```json
{
  "ChatHistoryResponse": {
    "messages": [],
    "has_more": false,
    "next_cursor": null,
    "read_state": [
      {
        "user_id": "alice",
        "through_message_id": "018f2c1a-...",
        "through_timestamp": 1763550000123,
        "read_at": 1763550005000
      }
    ]
  }
}
```

Arguments:

- Only the **peer's** cursor matters for displaying ticks on own messages.
- Fetching history or syncing never marks anything read. This is what makes
  reopening a conversation safe.
- `SyncMessages` returns read state even when there are no new messages, so a
  sender who missed a live notification recovers the ticks on reconnect.

## End-to-end flow

```text
receiver displays message
        │
        ▼
MarkConversationRead ── WebSocket ──► UserSession
                                        │
                                        ▼
                                   MessageRouter
                                        │ gRPC: validate (read-only)
                                        ▼
                                   chat-service
                             (membership + target message)
                                        │
                          validation succeeded
                                        │
                    ┌───────────────────┴───────────────────┐
                    ▼                                       ▼
        ConversationRead → sender              MarkConversationRead (write)
        (queued immediately, no DB wait)                 │
                                                         ▼
                                                    ScyllaDB
                                                         │
                                                         ▼
                                              ReadReceiptAck → receiver
```

Design rules:

- **Validation comes first.** Nothing is routed or written until the receipt is
  known to be valid.
- **Notification and persistence run concurrently.** The sender is notified as
  soon as the router handles the commit; the database write runs in its own
  task and does not delay the notification.
- **The reader's ack means durability.** `ReadReceiptAck::Persisted` is sent
  only after the write succeeds, so ticks the sender sees are never ahead of
  what the reader was told was saved.
- **Tradeoff:** because the sender is notified before the write is confirmed,
  a write failure can leave the sender showing seen until they reload. The
  reader keeps retrying `Retryable` receipts, which repairs the stored state;
  duplicate notifications are harmless.

## Backend support

Read receipts are implemented on the Scylla persistence backend (the default).
Builds using the Mongo backend return a non-retryable `Failed` status instead
of silently pretending the receipt was stored.
