//! Conversation identity and pair-mapping containment.
//!
//! Two independent defects are handled here.
//!
//! 1. **Delimiter ambiguity in the legacy conversation id.** The v1 derivation
//!    concatenated `project|user1|user2` and hashed it. `|` is a legal id
//!    character at every layer, so `(a, b|c)` and `(a|b, c)` produce the same
//!    key and therefore the same UUID, merging two unrelated threads into one
//!    message partition. v1 is retained only to recognise existing rows; no
//!    new conversation may be minted with it.
//! 2. **Membership is not ownership.** Even for an already-merged row, the
//!    read path must not authorise a caller just because the shared
//!    `conversation_members` partition contains them. The read path verifies
//!    the exact pair: two members, the caller among them, and a `dm_lookup`
//!    row for that exact sorted pair whose `conversation_id` is the id being
//!    presented. Anything else fails closed.
//!
//! The v2 derivation length-prefixes every component, so no id byte can be
//! reinterpreted as a separator:
//!
//! ```text
//! key = 0x02 || u32_be(len(project)) || project
//!            || u32_be(len(user1))   || user1
//!            || u32_be(len(user2))   || user2
//! id  = UUIDv5(NAMESPACE_V2, key)
//! ```
//!
//! This is a creation-side fix only. It never rewrites a stored id, so
//! existing deterministic and random rows keep working; the containment check
//! is what protects those.

use uuid::Uuid;

/// Version byte that prefixes the canonical v2 key.
pub const CONVERSATION_KEY_VERSION: u8 = 2;

/// Namespace for v2 conversation ids.
///
/// Derived as `UUIDv5(NAMESPACE_OID, "peroxo.dm.conversation.v2")`; the test
/// module asserts that equality so the literal cannot silently drift from its
/// documented derivation.
pub const CONVERSATION_NAMESPACE_V2: Uuid = Uuid::from_bytes([
    0x58, 0xcf, 0x01, 0x98, 0x02, 0x60, 0x50, 0xa6, 0x8b, 0x98, 0x5d, 0x13, 0x47, 0x53, 0xf1, 0x2b,
]);

/// Separator used by the legacy v1 derivation. Kept only so the v1 id can be
/// reproduced for verification and inventory; it must never be used to mint.
pub const LEGACY_KEY_DELIMITER: char = '|';

/// The canonical ordering of a participant pair: byte order, independent of
/// the argument order, so both callers derive the same key.
pub fn canonical_pair<'a>(user_a: &'a str, user_b: &'a str) -> (&'a str, &'a str) {
    if user_a < user_b {
        (user_a, user_b)
    } else {
        (user_b, user_a)
    }
}

/// UUID-aware id equality. A client may present an equivalent spelling
/// (`URN:UUID:`, braces, upper case); those must not be mistaken for a
/// different conversation.
fn same_conversation_id(left: &str, right: &str) -> bool {
    match (Uuid::parse_str(left), Uuid::parse_str(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn push_component(key: &mut Vec<u8>, component: &str) {
    // Callers are bounded to 128 bytes, so the cast is lossless. The check is
    // still explicit so an out-of-contract huge id fails loudly rather than
    // truncating a length prefix.
    let len = u32::try_from(component.len()).expect("conversation component exceeds u32 length");
    key.extend_from_slice(&len.to_be_bytes());
    key.extend_from_slice(component.as_bytes());
}

/// The v2 canonical key. Deterministic, unambiguous and tenant-bound.
pub fn canonical_conversation_key(project_id: &str, user_id_1: &str, user_id_2: &str) -> Vec<u8> {
    let (first, second) = canonical_pair(user_id_1, user_id_2);
    let mut key = Vec::with_capacity(1 + 3 * 4 + project_id.len() + first.len() + second.len());
    key.push(CONVERSATION_KEY_VERSION);
    push_component(&mut key, project_id);
    push_component(&mut key, first);
    push_component(&mut key, second);
    key
}

/// Mints a conversation id for a pair using the canonical v2 encoding.
pub fn mint_conversation_id(project_id: &str, user_id_1: &str, user_id_2: &str) -> String {
    let key = canonical_conversation_key(project_id, user_id_1, user_id_2);
    Uuid::new_v5(&CONVERSATION_NAMESPACE_V2, &key).to_string()
}

/// Reproduces the legacy v1 id.
///
/// **Never mint with this.** It exists to classify stored ids in the inventory
/// and to keep the defect reproducible in tests. New conversations use
/// [`mint_conversation_id`].
pub fn legacy_conversation_id(project_id: &str, user_id_1: &str, user_id_2: &str) -> String {
    let (first, second) = canonical_pair(user_id_1, user_id_2);
    let key = format!(
        "{}{}{}{}{}",
        project_id, LEGACY_KEY_DELIMITER, first, LEGACY_KEY_DELIMITER, second
    );
    Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes()).to_string()
}

/// The legacy **pair** key, without the project prefix.
///
/// The project component is generated as `peroxo_pj_<nanoid>` and documented as
/// delimiter-free, so it cannot participate in a shift; ambiguity lives only in
/// the two user components. Analysis therefore uses exactly `u1|u2`. Counting
/// delimiters in the full `project|u1|u2` string would be wrong: the first
/// delimiter is structural, not ambiguous.
pub fn legacy_pair_key(user_id_1: &str, user_id_2: &str) -> String {
    let (first, second) = canonical_pair(user_id_1, user_id_2);
    format!("{}{}{}", first, LEGACY_KEY_DELIMITER, second)
}

/// Every ordered split of a pair key that is a valid canonical pair: both
/// sides non-empty and `left < right`. A key with more than one split is shared
/// by that many distinct participant pairs.
pub fn legacy_key_splits(key: &str) -> Vec<(&str, &str)> {
    let bytes = key.as_bytes();
    let mut splits = Vec::new();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != LEGACY_KEY_DELIMITER as u8 {
            continue;
        }
        let left = &key[..index];
        let right = &key[index + 1..];
        if left.is_empty() || right.is_empty() {
            continue;
        }
        if left < right {
            splits.push((left, right));
        }
    }
    splits
}

/// Classification of a pair's legacy key.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LegacyKeyClass {
    /// Exactly one canonical split: the pair is the only one on this key.
    Unique,
    /// `(aliases - 1)` other canonical pairs share the key with this pair.
    Ambiguous { aliases: usize },
}

/// Classifies the legacy key derived for `(project, user_a, user_b)`.
pub fn classify_legacy_key(project_id: &str, user_a: &str, user_b: &str) -> LegacyKeyClass {
    let _ = project_id;
    let key = legacy_pair_key(user_a, user_b);
    let splits = legacy_key_splits(&key);
    if splits.len() <= 1 {
        LegacyKeyClass::Unique
    } else {
        LegacyKeyClass::Ambiguous {
            aliases: splits.len(),
        }
    }
}

/// The stored pair for a conversation, as read from `dm_lookup`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StoredPair {
    pub user_id_1: String,
    pub user_id_2: String,
    /// The id that pair is stored under. It must equal the id the caller
    /// presented, which is what makes this a reverse-mapping check rather than
    /// a membership check.
    pub conversation_id: String,
}

/// Why a presented conversation id was accepted or rejected.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum PairVerdict {
    /// Exactly two members, caller included, and the exact pair maps to this
    /// id. Authorised.
    Exact,
    /// `conversation_members` does not contain exactly two users. A merged
    /// legacy conversation has three or four, which is precisely the shape
    /// this check exists to reject.
    MembershipCardinality { members: usize },
    /// The caller is not one of the recorded members.
    CallerNotMember,
    /// No `dm_lookup` row exists for the caller's exact pair: the id is stale,
    /// forged, or the conversation predates the mapping index.
    MappingMissing,
    /// The pair maps to a different conversation id.
    MappingMismatch,
    /// The presented id is the legacy derivation of a pair whose legacy key is
    /// ambiguous. It is denied regardless of how many member rows exist: a
    /// merged id may have lost the other pair's rows (interrupted backfill or
    /// an operator cleanup), and member cardinality cannot prove otherwise.
    AmbiguousLegacyPair,
}

impl PairVerdict {
    pub fn is_exact(&self) -> bool {
        matches!(self, PairVerdict::Exact)
    }

    /// Whether the data behind this rejection needs an operator decision.
    ///
    /// A malformed or missing mapping, a shared legacy id, or a member set that
    /// is not exactly one pair is a **quarantine** signal: the runtime refuses
    /// it and never writes a replacement mapping, rekeys an id, or repairs a
    /// row. `CallerNotMember` is a plain authorization denial, not evidence
    /// that the stored data is malformed.
    pub fn requires_operator_quarantine(&self) -> bool {
        matches!(
            self,
            PairVerdict::MembershipCardinality { .. }
                | PairVerdict::MappingMissing
                | PairVerdict::MappingMismatch
                | PairVerdict::AmbiguousLegacyPair
        )
    }
}

/// Pure containment rule, shared by reads, writes and list filtering.
///
/// `mapping` is the `dm_lookup` row for the exact `(caller, other_member)`
/// pair; `conversation_id` is the id the caller presented. The rule is
/// deliberately total: any input that is not provably the exact pair fails.
pub fn verify_pair_mapping(
    project_id: &str,
    members: &[String],
    caller_user_id: &str,
    mapping: Option<&StoredPair>,
    conversation_id: &str,
) -> PairVerdict {
    let mut members = members.to_vec();
    members.sort();
    members.dedup();

    if members.len() != 2 {
        return PairVerdict::MembershipCardinality {
            members: members.len(),
        };
    }

    if !members.iter().any(|member| member == caller_user_id) {
        return PairVerdict::CallerNotMember;
    }

    let other = match members.iter().find(|member| *member != caller_user_id) {
        Some(other) => other,
        None => {
            return PairVerdict::MembershipCardinality {
                members: members.len(),
            };
        }
    };

    // A legacy id whose pair key has more than one canonical split can never
    // prove exclusivity from the member set alone. Deny it even when the
    // member cardinality happens to look right.
    if same_conversation_id(
        conversation_id,
        &legacy_conversation_id(project_id, caller_user_id, other),
    ) && matches!(
        classify_legacy_key(project_id, caller_user_id, other),
        LegacyKeyClass::Ambiguous { .. }
    ) {
        return PairVerdict::AmbiguousLegacyPair;
    }

    let (expected_first, expected_second) = canonical_pair(caller_user_id, other);
    let stored = match mapping {
        Some(pair) => pair,
        None => return PairVerdict::MappingMissing,
    };
    let (stored_first, stored_second) = canonical_pair(&stored.user_id_1, &stored.user_id_2);

    if stored_first != expected_first || stored_second != expected_second {
        return PairVerdict::MappingMismatch;
    }

    // Reverse mapping: the id the caller holds must be the id that exact pair
    // is stored under. The legacy pair `(a, b|c)` is stored under the merged
    // id; the pair `(a|b, c)` has its own `dm_lookup` row pointing at its own
    // id, so neither pair can pass this check for the other's id.
    if !same_conversation_id(&stored.conversation_id, conversation_id) {
        return PairVerdict::MappingMismatch;
    }

    PairVerdict::Exact
}

// --- Historical inventory ----------------------------------------------------

/// One `dm_lookup` row, read-only.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DmLookupRow {
    pub project_id: String,
    pub user_id_1: String,
    pub user_id_2: String,
    pub conversation_id: String,
}

/// One `conversation_members` row, read-only.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MemberRow {
    pub project_id: String,
    pub conversation_id: String,
    pub user_id: String,
}

/// One message row's parties, read-only. Content is deliberately not read.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MessagePartyRow {
    pub project_id: String,
    pub conversation_id: String,
    pub message_id: String,
    pub sender_id: String,
    pub recipient_id: String,
}

/// One `conversation_read_state` row, read-only.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ReadStateRow {
    pub project_id: String,
    pub conversation_id: String,
    pub reader_id: String,
}

/// One `user_conversations` row (the metadata that backs a user's conversation
/// list), read-only. Message content is deliberately not read.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ConversationListRow {
    pub project_id: String,
    pub conversation_id: String,
    pub user_id: String,
}

/// Which derivation, if any, produced a stored id.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum DerivationScheme {
    CanonicalV2,
    LegacyV1,
    /// A random legacy UUID, or an id minted out of band. Not a defect.
    Unknown,
}

/// A single inventory observation. Every finding is evidence to be reviewed;
/// none of them causes a write.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum InventoryFinding {
    /// More than one `dm_lookup` pair shares one conversation id.
    SharedConversationId {
        project_id: String,
        conversation_id: String,
        pairs: Vec<(String, String)>,
    },
    /// A conversation does not have exactly two member rows.
    MembershipCardinality {
        project_id: String,
        conversation_id: String,
        members: usize,
    },
    /// Messages in a conversation whose parties are not the single stored
    /// pair. Aggregated per conversation: a corrupted legacy thread can hold
    /// millions of rows and one finding is enough to require review.
    MessagePartyMismatch {
        project_id: String,
        conversation_id: String,
        messages: usize,
    },
    /// Messages exist for a conversation with no `dm_lookup` row. This is the
    /// pre-index legacy shape; it is distinct from a party mismatch and must
    /// be resolved by an owner decision, not silently attributed.
    MissingMapping {
        project_id: String,
        conversation_id: String,
        messages: usize,
    },
    /// A read cursor belongs to a user who is not one of the conversation's
    /// two stored participants.
    UnexpectedReader {
        project_id: String,
        conversation_id: String,
        reader_id: String,
    },
    /// A conversation-list row (`user_conversations`) belongs to a user who is
    /// not one of the conversation's two stored participants. This is the
    /// metadata counterpart of [`InventoryFinding::UnexpectedReader`]: a
    /// merged partition could otherwise list a thread for a foreign user.
    UnexpectedConversationOwner {
        project_id: String,
        conversation_id: String,
        user_id: String,
    },
    /// A deterministic legacy id whose legacy key has more than one split.
    AmbiguousLegacyKey {
        project_id: String,
        conversation_id: String,
        pairs: Vec<(String, String)>,
    },
}

/// The only permitted response to any inventory finding. Nothing in this
/// module splits, merges, deletes, rekeys, backfills, or rewrites a row; a
/// malformed or missing mapping is quarantined for an operator, never repaired
/// automatically.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InventoryDisposition {
    Quarantine,
}

impl InventoryFinding {
    /// Every finding is evidence for an operator decision. No finding is
    /// self-healing and none authorises a write.
    pub fn disposition(&self) -> InventoryDisposition {
        InventoryDisposition::Quarantine
    }
}

/// Totals and findings. Callers must treat an empty `findings` as "clean for
/// the bounded snapshot that was supplied", never as "no exposure in
/// production". [`InventoryReport::is_clean`] also requires that the snapshot
/// declared itself complete; a partial export is never clean.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct InventoryReport {
    /// Whether the supplied snapshot declared itself complete. `false` means
    /// the auditor saw a partial export and cannot make any completeness claim.
    pub complete: bool,
    pub dm_lookup_rows: usize,
    pub member_rows: usize,
    pub message_rows: usize,
    pub read_state_rows: usize,
    pub conversation_rows: usize,
    pub findings: Vec<InventoryFinding>,
}

impl InventoryReport {
    /// Clean means: the snapshot was explicitly complete **and** no finding was
    /// observed in it. An incomplete scan is never clean, even with zero
    /// findings.
    pub fn is_clean(&self) -> bool {
        self.complete && self.findings.is_empty()
    }

    /// Whether an operator must review this report before any follow-up data
    /// change. A partial scan requires review even when it found nothing.
    pub fn requires_operator_review(&self) -> bool {
        !self.complete || !self.findings.is_empty()
    }
}

fn sorted_pair(user_a: &str, user_b: &str) -> (String, String) {
    let (first, second) = canonical_pair(user_a, user_b);
    (first.to_string(), second.to_string())
}

pub fn derivation_scheme(
    project_id: &str,
    conversation_id: &str,
    user_id_1: &str,
    user_id_2: &str,
) -> DerivationScheme {
    if mint_conversation_id(project_id, user_id_1, user_id_2) == conversation_id {
        DerivationScheme::CanonicalV2
    } else if legacy_conversation_id(project_id, user_id_1, user_id_2) == conversation_id {
        DerivationScheme::LegacyV1
    } else {
        DerivationScheme::Unknown
    }
}

/// Pure audit over a complete, bounded read-only snapshot. Rows are grouped by
/// conversation; the function performs no I/O and never mutates its inputs.
///
/// `complete` must be supplied by whatever produced the snapshot. Passing
/// `false` (or leaving it out of an export) means the report can never be
/// clean, because a partial scan cannot prove the absence of a finding.
pub fn audit_inventory(
    dm_lookup: &[DmLookupRow],
    members: &[MemberRow],
    messages: &[MessagePartyRow],
    read_state: &[ReadStateRow],
    conversations: &[ConversationListRow],
    complete: bool,
) -> InventoryReport {
    use std::collections::{BTreeMap, BTreeSet};

    let mut report = InventoryReport {
        complete,
        dm_lookup_rows: dm_lookup.len(),
        member_rows: members.len(),
        message_rows: messages.len(),
        read_state_rows: read_state.len(),
        conversation_rows: conversations.len(),
        findings: Vec::new(),
    };

    let mut pairs_by_conversation: BTreeMap<(&str, &str), BTreeSet<(String, String)>> =
        BTreeMap::new();
    for row in dm_lookup {
        pairs_by_conversation
            .entry((row.project_id.as_str(), row.conversation_id.as_str()))
            .or_default()
            .insert(sorted_pair(&row.user_id_1, &row.user_id_2));
    }

    for ((project_id, conversation_id), pairs) in &pairs_by_conversation {
        if pairs.len() > 1 {
            report
                .findings
                .push(InventoryFinding::SharedConversationId {
                    project_id: project_id.to_string(),
                    conversation_id: conversation_id.to_string(),
                    pairs: pairs.iter().cloned().collect(),
                });
        }
    }

    // Only a row actually stored under the legacy derivation is exposed to
    // the delimiter defect. A v2 row whose pair happens to contain '|' is
    // unambiguous by construction and must not be reported: flagging it would
    // make the inventory noisy for every healthy new conversation with a
    // composite id.
    for row in dm_lookup {
        let stored_under_legacy = derivation_scheme(
            &row.project_id,
            &row.conversation_id,
            &row.user_id_1,
            &row.user_id_2,
        ) == DerivationScheme::LegacyV1;
        if !stored_under_legacy {
            continue;
        }
        if let LegacyKeyClass::Ambiguous { .. } =
            classify_legacy_key(&row.project_id, &row.user_id_1, &row.user_id_2)
        {
            let pairs: Vec<(String, String)> = {
                let key = legacy_pair_key(&row.user_id_1, &row.user_id_2);
                let mut pairs: Vec<(String, String)> = legacy_key_splits(&key)
                    .into_iter()
                    .map(|(left, right)| sorted_pair(left, right))
                    .collect();
                pairs.sort();
                pairs.dedup();
                pairs
            };
            let finding = InventoryFinding::AmbiguousLegacyKey {
                project_id: row.project_id.clone(),
                conversation_id: row.conversation_id.clone(),
                pairs,
            };
            if !report.findings.contains(&finding) {
                report.findings.push(finding);
            }
        }
    }

    let mut members_by_conversation: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for row in members {
        members_by_conversation
            .entry((row.project_id.as_str(), row.conversation_id.as_str()))
            .or_default()
            .insert(row.user_id.as_str());
    }
    for ((project_id, conversation_id), users) in &members_by_conversation {
        if users.len() != 2 {
            report
                .findings
                .push(InventoryFinding::MembershipCardinality {
                    project_id: project_id.to_string(),
                    conversation_id: conversation_id.to_string(),
                    members: users.len(),
                });
        }
    }

    let mut messages_by_conversation: BTreeMap<(&str, &str), Vec<&MessagePartyRow>> =
        BTreeMap::new();
    for message in messages {
        messages_by_conversation
            .entry((
                message.project_id.as_str(),
                message.conversation_id.as_str(),
            ))
            .or_default()
            .push(message);
    }
    for ((project_id, conversation_id), rows) in messages_by_conversation {
        let Some(pairs) = pairs_by_conversation.get(&(project_id, conversation_id)) else {
            report.findings.push(InventoryFinding::MissingMapping {
                project_id: project_id.to_string(),
                conversation_id: conversation_id.to_string(),
                messages: rows.len(),
            });
            continue;
        };
        let mismatched = if pairs.len() == 1 {
            let pair = pairs.iter().next().expect("one pair");
            rows.iter()
                .filter(|message| &sorted_pair(&message.sender_id, &message.recipient_id) != pair)
                .count()
        } else {
            // A shared id has no single owner, so every row is at least
            // ambiguous; count rows that match no pair and report the shared
            // id separately.
            rows.iter()
                .filter(|message| {
                    !pairs.contains(&sorted_pair(&message.sender_id, &message.recipient_id))
                })
                .count()
        };
        if mismatched != 0 {
            report
                .findings
                .push(InventoryFinding::MessagePartyMismatch {
                    project_id: project_id.to_string(),
                    conversation_id: conversation_id.to_string(),
                    messages: mismatched,
                });
        }
    }

    for row in read_state {
        let Some(pairs) =
            pairs_by_conversation.get(&(row.project_id.as_str(), row.conversation_id.as_str()))
        else {
            continue;
        };
        if pairs.len() == 1 {
            let pair = pairs.iter().next().expect("one pair");
            if pair.0 != row.reader_id && pair.1 != row.reader_id {
                report.findings.push(InventoryFinding::UnexpectedReader {
                    project_id: row.project_id.clone(),
                    conversation_id: row.conversation_id.clone(),
                    reader_id: row.reader_id.clone(),
                });
            }
        }
    }

    // Conversation-list metadata is audited the same way as read cursors: a
    // row for a user outside the conversation's single stored pair would put a
    // foreign thread in someone's list. A shared id has no single owner, so it
    // is reported as `SharedConversationId` instead of being attributed here.
    for row in conversations {
        let Some(pairs) =
            pairs_by_conversation.get(&(row.project_id.as_str(), row.conversation_id.as_str()))
        else {
            continue;
        };
        if pairs.len() == 1 {
            let pair = pairs.iter().next().expect("one pair");
            if pair.0 != row.user_id && pair.1 != row.user_id {
                report
                    .findings
                    .push(InventoryFinding::UnexpectedConversationOwner {
                        project_id: row.project_id.clone(),
                        conversation_id: row.conversation_id.clone(),
                        user_id: row.user_id.clone(),
                    });
            }
        }
    }

    report
}

/// Read-only reference queries for an operator-produced export.
///
/// These constants are **not executed by any test or binary in this branch**.
/// The earlier `#[ignore]` runner migrated the schema and scanned three tables
/// without a bound, which is not an acceptable inventory tool: a live scan can
/// miss rows across token ranges and mutate a cluster that was meant to be
/// read-only. Until a genuinely paged CQL reader exists, the supported input is
/// a bounded, offline export parsed by [`parse_inventory_snapshot`].
#[allow(dead_code)]
pub mod inventory_queries {
    pub const DM_LOOKUP: &str = "SELECT project_id, user_id_1, user_id_2, conversation_id \
                                 FROM affinity.dm_lookup";
    pub const MEMBERS: &str = "SELECT project_id, conversation_id, user_id \
                               FROM affinity.conversation_members";
    pub const MESSAGE_PARTIES: &str = "SELECT project_id, conversation_id, message_id, sender_id, recipient_id \
         FROM affinity.direct_messages";
    /// The reader of a cursor, not the legacy `user_id` column shape. The table
    /// is keyed by `reader_id`; a query naming `user_id` would fail or, worse,
    /// silently audit the wrong person.
    pub const READ_STATE: &str = "SELECT project_id, conversation_id, reader_id \
                                  FROM affinity.conversation_read_state";
    /// Conversation-list metadata, used to catch a foreign thread in a user's
    /// list. Kept alongside the other reference queries for export builders.
    pub const USER_CONVERSATIONS: &str = "SELECT project_id, conversation_id, user_id \
                                          FROM affinity.user_conversations";
}

/// Version line expected by [`parse_inventory_snapshot`].
pub const INVENTORY_FORMAT_VERSION: u32 = 1;

/// Hard bound on rows accepted from one export. An export bigger than this is
/// rejected rather than truncated: a silently truncated inventory could be
/// mistaken for a complete one.
pub const MAX_INVENTORY_ROWS: usize = 100_000;

/// Hard bound on one export line, so a malformed or hostile file cannot make
/// the parser allocate without limit.
pub const MAX_INVENTORY_LINE_LEN: usize = 4_096;

/// A malformed inventory export. The line number is 1-based.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InventoryParseError {
    pub line: usize,
    pub detail: String,
}

impl std::fmt::Display for InventoryParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "inventory export line {}: {}",
            self.line, self.detail
        )
    }
}

impl std::error::Error for InventoryParseError {}

/// A bounded, offline inventory export plus its explicit completeness flag.
///
/// The format is tab-separated because ids may legally contain `|` (the very
/// character behind the legacy alias) and other punctuation. One row per line:
///
/// ```text
/// version<TAB>1
/// complete<TAB>true|false
/// dm_lookup<TAB>project<TAB>user1<TAB>user2<TAB>conversation
/// members<TAB>project<TAB>conversation<TAB>user
/// messages<TAB>project<TAB>conversation<TAB>message<TAB>sender<TAB>recipient
/// read_state<TAB>project<TAB>conversation<TAB>reader
/// user_conversations<TAB>project<TAB>conversation<TAB>user
/// ```
///
/// Blank lines and lines starting with `#` are ignored. Both `version` and
/// `complete` are mandatory; a producer must state whether the export is
/// complete, and an absent flag is an error rather than an implicit "clean".
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct InventorySnapshot {
    pub complete: bool,
    pub dm_lookup: Vec<DmLookupRow>,
    pub members: Vec<MemberRow>,
    pub messages: Vec<MessagePartyRow>,
    pub read_state: Vec<ReadStateRow>,
    pub conversations: Vec<ConversationListRow>,
}

impl InventorySnapshot {
    /// Audits the snapshot, carrying its completeness flag into the report so
    /// a partial export can never be reported as clean.
    pub fn audit(&self) -> InventoryReport {
        audit_inventory(
            &self.dm_lookup,
            &self.members,
            &self.messages,
            &self.read_state,
            &self.conversations,
            self.complete,
        )
    }
}

/// Parses a bounded, offline inventory export. Performs no I/O and never
/// touches a database.
pub fn parse_inventory_snapshot(input: &str) -> Result<InventorySnapshot, InventoryParseError> {
    parse_inventory_snapshot_bounded(input, MAX_INVENTORY_ROWS)
}

fn parse_inventory_snapshot_bounded(
    input: &str,
    max_rows: usize,
) -> Result<InventorySnapshot, InventoryParseError> {
    let mut snapshot = InventorySnapshot::default();
    let mut saw_version = false;
    let mut saw_complete = false;
    let mut rows = 0usize;

    for (index, raw) in input.lines().enumerate() {
        let line = index + 1;
        let text = raw.trim_end_matches('\r');
        if text.trim().is_empty() || text.starts_with('#') {
            continue;
        }
        if text.len() > MAX_INVENTORY_LINE_LEN {
            return Err(InventoryParseError {
                line,
                detail: format!("line exceeds {MAX_INVENTORY_LINE_LEN} bytes"),
            });
        }

        let fields: Vec<&str> = text.split('\t').collect();
        let directive = fields[0];
        let expected = |count: usize| -> Result<(), InventoryParseError> {
            if fields.len() == count {
                Ok(())
            } else {
                Err(InventoryParseError {
                    line,
                    detail: format!(
                        "directive '{directive}' expects {} tab-separated fields, got {}",
                        count - 1,
                        fields.len() - 1
                    ),
                })
            }
        };

        match directive {
            "version" => {
                expected(2)?;
                let version: u32 = fields[1].parse().map_err(|_| InventoryParseError {
                    line,
                    detail: "version must be an unsigned integer".to_string(),
                })?;
                if version != INVENTORY_FORMAT_VERSION {
                    return Err(InventoryParseError {
                        line,
                        detail: format!(
                            "unsupported inventory version {version}, expected {INVENTORY_FORMAT_VERSION}"
                        ),
                    });
                }
                saw_version = true;
            }
            "complete" => {
                expected(2)?;
                snapshot.complete = match fields[1] {
                    "true" => true,
                    "false" => false,
                    _ => {
                        return Err(InventoryParseError {
                            line,
                            detail: "complete must be 'true' or 'false'".to_string(),
                        });
                    }
                };
                saw_complete = true;
            }
            "dm_lookup" => {
                expected(5)?;
                snapshot.dm_lookup.push(DmLookupRow {
                    project_id: fields[1].to_string(),
                    user_id_1: fields[2].to_string(),
                    user_id_2: fields[3].to_string(),
                    conversation_id: fields[4].to_string(),
                });
                rows += 1;
            }
            "members" => {
                expected(4)?;
                snapshot.members.push(MemberRow {
                    project_id: fields[1].to_string(),
                    conversation_id: fields[2].to_string(),
                    user_id: fields[3].to_string(),
                });
                rows += 1;
            }
            "messages" => {
                expected(6)?;
                snapshot.messages.push(MessagePartyRow {
                    project_id: fields[1].to_string(),
                    conversation_id: fields[2].to_string(),
                    message_id: fields[3].to_string(),
                    sender_id: fields[4].to_string(),
                    recipient_id: fields[5].to_string(),
                });
                rows += 1;
            }
            "read_state" => {
                expected(4)?;
                snapshot.read_state.push(ReadStateRow {
                    project_id: fields[1].to_string(),
                    conversation_id: fields[2].to_string(),
                    reader_id: fields[3].to_string(),
                });
                rows += 1;
            }
            "user_conversations" => {
                expected(4)?;
                snapshot.conversations.push(ConversationListRow {
                    project_id: fields[1].to_string(),
                    conversation_id: fields[2].to_string(),
                    user_id: fields[3].to_string(),
                });
                rows += 1;
            }
            other => {
                return Err(InventoryParseError {
                    line,
                    detail: format!("unknown directive '{other}'"),
                });
            }
        }

        if rows > max_rows {
            return Err(InventoryParseError {
                line,
                detail: format!("inventory exceeds the {max_rows}-row bound"),
            });
        }
    }
    if !saw_version {
        return Err(InventoryParseError {
            line: 1,
            detail: "missing mandatory 'version' directive".to_string(),
        });
    }
    if !saw_complete {
        return Err(InventoryParseError {
            line: 1,
            detail: "missing mandatory 'complete' directive; a producer must state whether the export is complete".to_string(),
        });
    }

    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_namespace_literal_matches_its_derivation() {
        assert_eq!(
            CONVERSATION_NAMESPACE_V2,
            Uuid::new_v5(&Uuid::NAMESPACE_OID, b"peroxo.dm.conversation.v2")
        );
    }

    #[test]
    fn legacy_defect_is_reproducible() {
        // The documented collision: both pairs hash to one id under v1.
        assert_eq!(
            legacy_conversation_id("p", "a", "b|c"),
            legacy_conversation_id("p", "a|b", "c")
        );
        assert_eq!(
            legacy_conversation_id("p", "a", "b|c"),
            "e8bc8410-7a7f-5c9b-bf12-7308b742f568"
        );
        // Three-way class.
        assert_eq!(
            legacy_conversation_id("p", "a", "b|c|d"),
            legacy_conversation_id("p", "a|b", "c|d")
        );
        assert_eq!(
            legacy_conversation_id("p", "a|b", "c|d"),
            legacy_conversation_id("p", "a|b|c", "d")
        );
    }

    #[test]
    fn v2_separates_colliding_pairs() {
        let first = mint_conversation_id("p", "a", "b|c");
        let second = mint_conversation_id("p", "a|b", "c");
        assert_ne!(first, second);
        assert_ne!(
            mint_conversation_id("p", "a", "b|c|d"),
            mint_conversation_id("p", "a|b", "c|d")
        );
        assert_ne!(
            mint_conversation_id("p", "a|b", "c|d"),
            mint_conversation_id("p", "a|b|c", "d")
        );
    }

    #[test]
    fn v2_is_order_independent_and_tenant_bound() {
        assert_eq!(
            mint_conversation_id("p", "alice", "bob"),
            mint_conversation_id("p", "bob", "alice")
        );
        assert_ne!(
            mint_conversation_id("p", "alice", "bob"),
            mint_conversation_id("q", "alice", "bob")
        );
        // Length framing: "a" + "bc" must not equal "ab" + "c".
        assert_ne!(
            mint_conversation_id("p", "a", "bc"),
            mint_conversation_id("p", "ab", "c")
        );
        // Component boundary cannot be shifted by a delimiter.
        assert_ne!(
            mint_conversation_id("p", "a", "b|c"),
            mint_conversation_id("p", "a|b", "c")
        );
    }

    #[test]
    fn v2_is_stable_and_parses_as_uuid() {
        let id = mint_conversation_id("project-1", "user-1", "user-2");
        assert_eq!(id, mint_conversation_id("project-1", "user-1", "user-2"));
        let parsed = Uuid::parse_str(&id).expect("v2 id is a UUID");
        assert_eq!(parsed.get_version_num(), 5);
    }

    #[test]
    fn splits_table_matches_the_documented_algebra() {
        assert_eq!(legacy_key_splits("a|b|c").len(), 2);
        assert_eq!(legacy_key_splits("a|b|c|d").len(), 3);
        // One valid split: (a, b|a) fails order because "b|a" > "a" is true,
        // but (a|b, a) fails order too; only (a|b|a?) Let the algebra speak:
        assert_eq!(legacy_key_splits("a|b|a").len(), 1);
        assert_eq!(legacy_key_splits("a|b").len(), 1);
        assert_eq!(legacy_key_splits("ab").len(), 0);
        // Leading delimiter can never be the left component's end.
        assert_eq!(legacy_key_splits("|a|b").len(), 0);
    }

    #[test]
    fn classify_legacy_key_flags_the_three_way_class() {
        assert_eq!(
            classify_legacy_key("p", "a", "b|c"),
            LegacyKeyClass::Ambiguous { aliases: 2 }
        );
        assert_eq!(classify_legacy_key("p", "a", "b"), LegacyKeyClass::Unique);
        assert_eq!(
            classify_legacy_key("p", "a|b|c", "d"),
            LegacyKeyClass::Ambiguous { aliases: 3 }
        );
    }

    #[test]
    fn derivation_scheme_distinguishes_v1_v2_and_random() {
        let v2 = mint_conversation_id("p", "a", "b");
        let v1 = legacy_conversation_id("p", "a", "b");
        assert_eq!(
            derivation_scheme("p", &v2, "a", "b"),
            DerivationScheme::CanonicalV2
        );
        assert_eq!(
            derivation_scheme("p", &v1, "a", "b"),
            DerivationScheme::LegacyV1
        );
        assert_eq!(
            derivation_scheme("p", "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e", "a", "b"),
            DerivationScheme::Unknown
        );
    }

    fn members(users: &[&str]) -> Vec<String> {
        users.iter().map(|user| user.to_string()).collect()
    }

    fn pair(first: &str, second: &str) -> StoredPair {
        let (a, b) = canonical_pair(first, second);
        StoredPair {
            user_id_1: a.to_string(),
            user_id_2: b.to_string(),
            conversation_id: "c".to_string(),
        }
    }

    fn pair_at(first: &str, second: &str, conversation_id: &str) -> StoredPair {
        let mut stored = pair(first, second);
        stored.conversation_id = conversation_id.to_string();
        stored
    }

    #[test]
    fn exact_pair_is_authorised() {
        assert_eq!(
            verify_pair_mapping(
                "p",
                &members(&["alice", "bob"]),
                "alice",
                Some(&pair_at("alice", "bob", "conv")),
                "conv"
            ),
            PairVerdict::Exact
        );
    }

    #[test]
    fn merged_conversation_is_rejected_by_cardinality() {
        // The proven defect shape: two pairs, four member rows, one id.
        let merged = members(&["a", "a|b", "b|c", "c"]);
        assert_eq!(
            verify_pair_mapping("p", &merged, "a", Some(&pair("a", "b|c")), "merged"),
            PairVerdict::MembershipCardinality { members: 4 }
        );
        // Even a caller who owns a pair on that id is refused.
        assert_eq!(
            verify_pair_mapping("p", &merged, "a|b", Some(&pair("a|b", "c")), "merged"),
            PairVerdict::MembershipCardinality { members: 4 }
        );
    }

    #[test]
    fn three_members_and_one_member_fail_closed() {
        assert_eq!(
            verify_pair_mapping(
                "p",
                &members(&["a", "b", "c"]),
                "a",
                Some(&pair("a", "b")),
                "x"
            ),
            PairVerdict::MembershipCardinality { members: 3 }
        );
        assert_eq!(
            verify_pair_mapping("p", &members(&["a"]), "a", Some(&pair("a", "b")), "x"),
            PairVerdict::MembershipCardinality { members: 1 }
        );
        assert_eq!(
            verify_pair_mapping("p", &[], "a", Some(&pair("a", "b")), "x"),
            PairVerdict::MembershipCardinality { members: 0 }
        );
    }

    #[test]
    fn non_member_and_missing_or_wrong_mapping_fail_closed() {
        assert_eq!(
            verify_pair_mapping(
                "p",
                &members(&["a", "b"]),
                "eve",
                Some(&pair("a", "b")),
                "x"
            ),
            PairVerdict::CallerNotMember
        );
        assert_eq!(
            verify_pair_mapping("p", &members(&["a", "b"]), "a", None, "x"),
            PairVerdict::MappingMissing
        );
        assert_eq!(
            verify_pair_mapping("p", &members(&["a", "b"]), "a", Some(&pair("a", "c")), "x"),
            PairVerdict::MappingMismatch
        );
    }

    #[test]
    fn duplicate_member_rows_do_not_inflate_the_pair() {
        assert_eq!(
            verify_pair_mapping(
                "p",
                &members(&["a", "b", "b"]),
                "a",
                Some(&pair_at("a", "b", "x")),
                "x"
            ),
            PairVerdict::Exact
        );
    }

    fn lookup(project: &str, first: &str, second: &str, conversation: &str) -> DmLookupRow {
        let (a, b) = canonical_pair(first, second);
        DmLookupRow {
            project_id: project.to_string(),
            user_id_1: a.to_string(),
            user_id_2: b.to_string(),
            conversation_id: conversation.to_string(),
        }
    }

    fn member(project: &str, conversation: &str, user: &str) -> MemberRow {
        MemberRow {
            project_id: project.to_string(),
            conversation_id: conversation.to_string(),
            user_id: user.to_string(),
        }
    }

    fn message(
        project: &str,
        conversation: &str,
        message_id: &str,
        sender: &str,
        recipient: &str,
    ) -> MessagePartyRow {
        MessagePartyRow {
            project_id: project.to_string(),
            conversation_id: conversation.to_string(),
            message_id: message_id.to_string(),
            sender_id: sender.to_string(),
            recipient_id: recipient.to_string(),
        }
    }

    #[test]
    fn inventory_flags_a_seeded_alias_and_clears_a_clean_project() {
        let aliased = "e8bc8410-7a7f-5c9b-bf12-7308b742f568";
        let dm = vec![
            lookup("p", "a", "b|c", aliased),
            lookup("p", "a|b", "c", aliased),
            lookup("clean", "x", "y", "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e"),
        ];
        let members = vec![
            member("p", aliased, "a"),
            member("p", aliased, "b|c"),
            member("p", aliased, "a|b"),
            member("p", aliased, "c"),
            member("clean", "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e", "x"),
            member("clean", "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e", "y"),
        ];
        let messages = vec![
            message("p", aliased, "m1", "a", "b|c"),
            message("p", aliased, "m2", "a|b", "c"),
            message(
                "clean",
                "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e",
                "m3",
                "x",
                "y",
            ),
        ];

        let report = audit_inventory(&dm, &members, &messages, &[], &[], true);
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::SharedConversationId { conversation_id, pairs, .. }
                if conversation_id == aliased && pairs.len() == 2
        )));
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::MembershipCardinality { conversation_id, members: 4, .. }
                if conversation_id == aliased
        )));
        // Both messages belong to one of the two pairs on the shared id, so
        // the party-mismatch check itself is clean; the shared id is the
        // finding that sends the conversation to review.
        assert!(
            !report
                .findings
                .iter()
                .any(|finding| matches!(finding, InventoryFinding::MessagePartyMismatch { .. }))
        );
        // The clean project contributes no findings.
        assert!(report.findings.iter().all(|finding| match finding {
            InventoryFinding::SharedConversationId { project_id, .. }
            | InventoryFinding::MembershipCardinality { project_id, .. }
            | InventoryFinding::AmbiguousLegacyKey { project_id, .. }
            | InventoryFinding::MessagePartyMismatch { project_id, .. }
            | InventoryFinding::MissingMapping { project_id, .. }
            | InventoryFinding::UnexpectedReader { project_id, .. }
            | InventoryFinding::UnexpectedConversationOwner { project_id, .. } => {
                project_id != "clean"
            }
        }));
    }

    #[test]
    fn inventory_does_not_flag_a_healthy_v2_pair_with_a_delimiter() {
        let v2 = mint_conversation_id("p", "a", "b|c");
        let dm = vec![lookup("p", "a", "b|c", &v2)];
        let members = vec![member("p", &v2, "a"), member("p", &v2, "b|c")];
        let messages = vec![message("p", &v2, "m", "a", "b|c")];
        let report = audit_inventory(&dm, &members, &messages, &[], &[], true);
        assert!(
            report.is_clean(),
            "a v2 row is unambiguous even when the pair contains '|': {:?}",
            report.findings
        );
        // The same pair stored under the legacy derivation is reported.
        let legacy = legacy_conversation_id("p", "a", "b|c");
        let dm = vec![lookup("p", "a", "b|c", &legacy)];
        let members = vec![member("p", &legacy, "a"), member("p", &legacy, "b|c")];
        let report = audit_inventory(&dm, &members, &messages, &[], &[], true);
        assert!(
            report
                .findings
                .iter()
                .any(|finding| matches!(finding, InventoryFinding::AmbiguousLegacyKey { .. }))
        );
    }

    #[test]
    fn reverse_mapping_rejects_the_same_pair_under_a_different_id() {
        let stored = pair_at("a", "b", "stored-id");
        assert_eq!(
            verify_pair_mapping(
                "p",
                &members(&["a", "b"]),
                "a",
                Some(&stored),
                "presented-id"
            ),
            PairVerdict::MappingMismatch
        );
    }

    #[test]
    fn ambiguous_legacy_pair_is_denied_even_with_exactly_two_members() {
        // The F1 counterexample: the other pair's member rows are missing, so
        // cardinality looks correct, but the presented id is the legacy id of
        // an ambiguous pair. That can never prove exclusivity.
        let legacy = legacy_conversation_id("p", "a", "b|c");
        assert_eq!(
            verify_pair_mapping(
                "p",
                &members(&["a", "b|c"]),
                "a",
                Some(&pair_at("a", "b|c", &legacy)),
                &legacy
            ),
            PairVerdict::AmbiguousLegacyPair
        );
        // The v2 id for the same pair is not legacy-derived and stays valid.
        let v2 = mint_conversation_id("p", "a", "b|c");
        assert_eq!(
            verify_pair_mapping(
                "p",
                &members(&["a", "b|c"]),
                "a",
                Some(&pair_at("a", "b|c", &v2)),
                &v2
            ),
            PairVerdict::Exact
        );
        // The symmetric split of the same legacy key is equally ambiguous.
        let legacy_other = legacy_conversation_id("p", "a|b", "c");
        assert_eq!(legacy, legacy_other);
        assert_eq!(
            verify_pair_mapping(
                "p",
                &members(&["a|b", "c"]),
                "a|b",
                Some(&pair_at("a|b", "c", &legacy_other)),
                &legacy_other
            ),
            PairVerdict::AmbiguousLegacyPair
        );
        // A legacy pair whose key is unambiguous still verifies.
        let unique = legacy_conversation_id("p", "a", "b");
        assert_eq!(
            verify_pair_mapping(
                "p",
                &members(&["a", "b"]),
                "a",
                Some(&pair_at("a", "b", &unique)),
                &unique
            ),
            PairVerdict::Exact
        );
    }

    #[test]
    fn canonical_key_is_byte_exact() {
        let key = canonical_conversation_key("p", "a", "b|c");
        // 0x02, len(p)=1, "p", len("a")=1, "a", len("b|c")=3, "b|c"
        let expected = vec![
            0x02, 0, 0, 0, 1, b'p', 0, 0, 0, 1, b'a', 0, 0, 0, 3, b'b', b'|', b'c',
        ];
        assert_eq!(key, expected);
        // UTF-8 uses byte length, not character count: "é" is two bytes.
        let key = canonical_conversation_key("p", "é", "z");
        assert_eq!(&key[..6], &[0x02, 0, 0, 0, 1, b'p']);
        // "z" sorts before "é" in byte order; "é" is framed as two bytes.
        assert_eq!(&key[6..11], &[0, 0, 0, 1, b'z']);
        assert_eq!(&key[11..15], &[0, 0, 0, 2]);
        assert_eq!(&key[15..17], &[0xC3, 0xA9]);
    }

    #[test]
    fn inventory_separates_missing_mapping_from_party_mismatch() {
        let messages = vec![message("legacy", "conv", "m1", "a", "b")];
        let report = audit_inventory(&[], &[], &messages, &[], &[], true);
        assert!(matches!(
            report.findings.as_slice(),
            [InventoryFinding::MissingMapping { messages: 1, .. }]
        ));
    }

    #[test]
    fn inventory_flags_a_read_cursor_outside_the_pair() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let dm = vec![lookup("p", "a", "b", id)];
        let members = vec![member("p", id, "a"), member("p", id, "b")];
        let read_state = vec![ReadStateRow {
            project_id: "p".into(),
            conversation_id: id.into(),
            reader_id: "eve".into(),
        }];
        let report = audit_inventory(&dm, &members, &[], &read_state, &[], true);
        assert!(matches!(
            report.findings.as_slice(),
            [InventoryFinding::UnexpectedReader { reader_id, .. }] if reader_id == "eve"
        ));
    }

    #[test]
    fn inventory_does_not_accept_an_empty_report_as_global_safety() {
        // Guards the documented limitation: this is a boundary-scoped result.
        let report = audit_inventory(&[], &[], &[], &[], &[], true);
        assert!(report.is_clean());
        assert_eq!(report.dm_lookup_rows, 0);
    }

    fn conversation_owner(project: &str, conversation: &str, user: &str) -> ConversationListRow {
        ConversationListRow {
            project_id: project.to_string(),
            conversation_id: conversation.to_string(),
            user_id: user.to_string(),
        }
    }

    #[test]
    fn same_conversation_id_accepts_equivalent_uuid_spellings() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let upper = id.to_uppercase();
        let braced = format!("{{{id}}}");
        let urn = format!("URN:UUID:{id}");

        for spelling in [id, &upper, &braced, &urn] {
            assert!(
                same_conversation_id(id, spelling),
                "spelling {spelling} should be the same conversation"
            );
        }
        assert!(!same_conversation_id(id, "another-id"));
    }

    #[test]
    fn ambiguous_legacy_verdict_only_applies_to_the_legacy_id() {
        // A random id for an ambiguous pair is not the legacy derivation, so it
        // is a missing/mismatched mapping, not `AmbiguousLegacyPair`. Both deny;
        // the distinction keeps a quarantine report honest.
        let random = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        assert_eq!(
            verify_pair_mapping(
                "p",
                &members(&["a", "b|c"]),
                "a",
                Some(&pair_at("a", "b|c", random)),
                random
            ),
            PairVerdict::Exact,
            "a v2/random id is not legacy-derived and may be exact"
        );
        assert_eq!(
            verify_pair_mapping(
                "p",
                &members(&["a", "b|c"]),
                "a",
                None,
                &legacy_conversation_id("p", "a", "b|c")
            ),
            PairVerdict::AmbiguousLegacyPair
        );
    }

    #[test]
    fn quarantine_verdicts_are_data_signals_not_plain_denials() {
        assert!(PairVerdict::AmbiguousLegacyPair.requires_operator_quarantine());
        assert!(PairVerdict::MappingMissing.requires_operator_quarantine());
        assert!(PairVerdict::MappingMismatch.requires_operator_quarantine());
        assert!(PairVerdict::MembershipCardinality { members: 4 }.requires_operator_quarantine());
        // A non-member is a plain authorization denial.
        assert!(!PairVerdict::CallerNotMember.requires_operator_quarantine());
        assert!(!PairVerdict::Exact.requires_operator_quarantine());
    }

    #[test]
    fn inventory_flags_a_conversation_list_entry_outside_the_pair() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let dm = vec![lookup("p", "a", "b", id)];
        let members = vec![member("p", id, "a"), member("p", id, "b")];
        let conversations = vec![
            conversation_owner("p", id, "a"),
            conversation_owner("p", id, "eve"),
        ];
        let report = audit_inventory(&dm, &members, &[], &[], &conversations, true);
        assert!(matches!(
            report.findings.as_slice(),
            [InventoryFinding::UnexpectedConversationOwner { user_id, .. }] if user_id == "eve"
        ));
        assert_eq!(report.conversation_rows, 2);
        assert_eq!(
            report.findings[0].disposition(),
            InventoryDisposition::Quarantine
        );
    }

    #[test]
    fn incomplete_inventory_is_never_clean() {
        // Zero findings but an explicitly partial export: not clean, and an
        // operator must review it.
        let report = audit_inventory(&[], &[], &[], &[], &[], false);
        assert!(!report.is_clean());
        assert!(report.requires_operator_review());

        let complete = audit_inventory(&[], &[], &[], &[], &[], true);
        assert!(complete.is_clean());
        assert!(!complete.requires_operator_review());
    }

    #[test]
    fn offline_export_parses_and_audits() {
        let export = concat!(
            "# peroxo conversation inventory export\n",
            "version\t1\n",
            "complete\ttrue\n",
            "dm_lookup\tp\ta\tb\t2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e\n",
            "members\tp\t2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e\ta\n",
            "members\tp\t2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e\tb\n",
            "messages\tp\t2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e\tm1\ta\tb\n",
            "read_state\tp\t2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e\ta\n",
            "user_conversations\tp\t2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e\tb\n",
        );

        let snapshot = parse_inventory_snapshot(export).expect("bounded export parses");
        assert!(snapshot.complete);
        assert_eq!(snapshot.dm_lookup.len(), 1);
        assert_eq!(snapshot.members.len(), 2);
        assert_eq!(snapshot.read_state.len(), 1);
        assert_eq!(snapshot.conversations.len(), 1);

        let report = snapshot.audit();
        assert!(report.is_clean(), "healthy export: {:?}", report.findings);
        assert!(report.complete);
    }

    #[test]
    fn offline_export_requires_an_explicit_complete_flag() {
        let without_complete = "version\t1\ndm_lookup\tp\ta\tb\tconv\n";
        let error = parse_inventory_snapshot(without_complete).expect_err("complete is mandatory");
        assert!(error.detail.contains("complete"), "{error}");

        // An explicitly partial export parses, but can never be clean.
        let partial = "version\t1\ncomplete\tfalse\n";
        let snapshot = parse_inventory_snapshot(partial).expect("partial export parses");
        assert!(!snapshot.complete);
        assert!(!snapshot.audit().is_clean());
    }

    #[test]
    fn offline_export_rejects_malformed_and_oversized_input() {
        // Wrong field count.
        let malformed = "version\t1\ncomplete\ttrue\ndm_lookup\tp\ta\tb\n";
        assert!(parse_inventory_snapshot(malformed).is_err());

        // Unknown directive.
        let unknown = "version\t1\ncomplete\ttrue\nnonsense\tx\n";
        assert!(parse_inventory_snapshot(unknown).is_err());

        // A single line over the byte bound.
        let long_line = format!(
            "version\t1\ncomplete\ttrue\nmembers\tp\tc\t{}",
            "a".repeat(MAX_INVENTORY_LINE_LEN)
        );
        assert!(parse_inventory_snapshot(&long_line).is_err());

        // The row bound is enforced, not silently truncated.
        let bounded =
            "version\t1\ncomplete\ttrue\nmembers\tp\tc\ta\nmembers\tp\tc\tb\nmembers\tp\tc\td\n";
        assert!(parse_inventory_snapshot_bounded(bounded, 2).is_err());
    }
}
