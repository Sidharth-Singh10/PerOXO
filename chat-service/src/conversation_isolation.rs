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

use serde::{Deserialize, Serialize};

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
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DmLookupRow {
    pub project_id: String,
    pub user_id_1: String,
    pub user_id_2: String,
    pub conversation_id: String,
}

/// One `conversation_members` row, read-only.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberRow {
    pub project_id: String,
    pub conversation_id: String,
    pub user_id: String,
}

/// One message row's parties, read-only. Content is deliberately not read.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessagePartyRow {
    pub project_id: String,
    pub conversation_id: String,
    pub message_id: String,
    pub sender_id: String,
    pub recipient_id: String,
}

/// One `conversation_read_state` row, read-only. The target id is required so
/// the audit can prove the cursor points into the conversation's exact pair
/// rather than merely recording a reader.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadStateRow {
    pub project_id: String,
    pub conversation_id: String,
    pub reader_id: String,
    pub through_message_id: String,
}

/// One `user_conversations` row (the metadata that backs a user's conversation
/// list), read-only. Message content is deliberately not read.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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

/// Counts of the non-`dm_lookup` evidence that names a conversation. Used by
/// [`InventoryFinding::MissingMapping`] so a metadata-only or cursor-only
/// conversation is quarantined even when it has no messages.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ConversationEvidence {
    pub members: usize,
    pub messages: usize,
    pub read_state: usize,
    pub conversation_rows: usize,
}

impl ConversationEvidence {
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    pub fn total(&self) -> usize {
        self.members + self.messages + self.read_state + self.conversation_rows
    }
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
    /// A `dm_lookup` row names the same user twice. The runtime never mints
    /// one, but historical/out-of-band data can contain it.
    SelfPairMapping {
        project_id: String,
        conversation_id: String,
        user_id: String,
    },
    /// A conversation does not have exactly two member rows. With a bounded
    /// `LIMIT 3` read, any value of 3 or more means "at least three".
    MembershipCardinality {
        project_id: String,
        conversation_id: String,
        members: usize,
    },
    /// Exactly two member rows, but they are not the pair stored in
    /// `dm_lookup`. This is distinct from a count mismatch and prevents a
    /// "looks like a pair" result from being accepted.
    MembershipPairMismatch {
        project_id: String,
        conversation_id: String,
        expected: (String, String),
        actual: Vec<String>,
    },
    /// Messages in a conversation whose parties are not the single stored
    /// pair. Aggregated per conversation: a corrupted legacy thread can hold
    /// millions of rows and one finding is enough to require review.
    MessagePartyMismatch {
        project_id: String,
        conversation_id: String,
        messages: usize,
    },
    /// A conversation is named by at least one table but has no `dm_lookup`
    /// row, so its ownership is unknown. Reported even when there are no
    /// messages (members-only, cursor-only, or list-only evidence).
    MissingMapping {
        project_id: String,
        conversation_id: String,
        evidence: ConversationEvidence,
    },
    /// A read cursor belongs to a user who is not one of the conversation's
    /// two stored participants.
    UnexpectedReader {
        project_id: String,
        conversation_id: String,
        reader_id: String,
    },
    /// A member's cursor points at a message whose parties are not the exact
    /// mapped pair. This is the historical-cursor privacy defect: the reader
    /// is a member, but the target id/timestamp belongs to a foreign pair.
    ReadCursorTargetMismatch {
        project_id: String,
        conversation_id: String,
        reader_id: String,
        through_message_id: String,
    },
    /// A member's cursor target is not present in the exported message rows.
    /// The audit cannot prove the binding; it is unknown, not clean.
    ReadCursorTargetMissing {
        project_id: String,
        conversation_id: String,
        reader_id: String,
        through_message_id: String,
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
    /// The export declared a row count for a table that does not match the
    /// rows actually present. A manifest mismatch makes the report incomplete.
    ManifestMismatch {
        table: String,
        declared: usize,
        actual: usize,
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

/// The five tables an export must cover, each with the number of rows the
/// exporter claims to have written.
///
/// The manifest is mandatory and every table must be present, even when it is
/// empty. Omission is a parse error, not an implicit zero, so a partial export
/// cannot look like a complete clean one.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryManifest {
    pub dm_lookup: usize,
    pub members: usize,
    pub messages: usize,
    pub read_state: usize,
    pub user_conversations: usize,
}

impl InventoryManifest {
    pub const TABLES: [&'static str; 5] = [
        "dm_lookup",
        "members",
        "messages",
        "read_state",
        "user_conversations",
    ];

    fn actual(
        dm_lookup: usize,
        members: usize,
        messages: usize,
        read_state: usize,
        user_conversations: usize,
    ) -> Self {
        Self {
            dm_lookup,
            members,
            messages,
            read_state,
            user_conversations,
        }
    }

    /// `(table, declared, actual)` for every table, in a stable order.
    fn checks(&self, actual: &Self) -> [(&'static str, usize, usize); 5] {
        [
            ("dm_lookup", self.dm_lookup, actual.dm_lookup),
            ("members", self.members, actual.members),
            ("messages", self.messages, actual.messages),
            ("read_state", self.read_state, actual.read_state),
            (
                "user_conversations",
                self.user_conversations,
                actual.user_conversations,
            ),
        ]
    }
}

/// A bounded, offline inventory export plus its explicit completeness flag and
/// per-table manifest.
///
/// The supported serialization is JSON. JSON is used instead of raw
/// tab-separated text because ids may legitimately contain tabs, newlines,
/// carriage returns, NUL, Unicode, and the legacy `|` character; escaping is
/// part of the format rather than an assumption about the data. See
/// [`parse_inventory_snapshot`] for the exact schema.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct InventorySnapshot {
    /// The exporter's assertion that the export covers every row the operator
    /// intended. This is **not** verified against production and is not an
    /// authenticated database snapshot.
    pub complete: bool,
    pub manifest: InventoryManifest,
    pub dm_lookup: Vec<DmLookupRow>,
    pub members: Vec<MemberRow>,
    pub messages: Vec<MessagePartyRow>,
    pub read_state: Vec<ReadStateRow>,
    pub conversations: Vec<ConversationListRow>,
}

impl InventorySnapshot {
    /// Audits the snapshot, carrying completeness and the declared manifest
    /// into the report so a partial or misdeclared export can never be clean.
    pub fn audit(&self) -> InventoryReport {
        let declared = self.manifest.clone();
        let actual = self.actual_manifest();
        let checks = declared.checks(&actual);
        let manifest_matches = checks
            .iter()
            .all(|(_, declared, actual)| declared == actual);

        let mut report = InventoryReport {
            complete: self.complete && manifest_matches,
            manifest: declared,
            dm_lookup_rows: self.dm_lookup.len(),
            member_rows: self.members.len(),
            message_rows: self.messages.len(),
            read_state_rows: self.read_state.len(),
            conversation_rows: self.conversations.len(),
            findings: Vec::new(),
        };

        if !manifest_matches {
            for (table, declared, actual) in checks {
                if declared != actual {
                    report.findings.push(InventoryFinding::ManifestMismatch {
                        table: table.to_string(),
                        declared,
                        actual,
                    });
                }
            }
        }

        audit_rows(self, &mut report);
        report
    }

    fn actual_manifest(&self) -> InventoryManifest {
        InventoryManifest::actual(
            self.dm_lookup.len(),
            self.members.len(),
            self.messages.len(),
            self.read_state.len(),
            self.conversations.len(),
        )
    }

    /// Total rows across all five tables.
    pub fn total_rows(&self) -> usize {
        self.dm_lookup.len()
            + self.members.len()
            + self.messages.len()
            + self.read_state.len()
            + self.conversations.len()
    }

    fn validate_with_max_rows(&self, max_rows: usize) -> Result<(), InventoryParseError> {
        let actual = self.actual_manifest();
        for (table, declared, actual) in self.manifest.checks(&actual) {
            if declared != actual {
                return Err(InventoryParseError {
                    line: 0,
                    detail: format!(
                        "manifest declares {declared} row(s) for {table}, export contains {actual}"
                    ),
                });
            }
        }

        if self.total_rows() > max_rows {
            return Err(InventoryParseError {
                line: 0,
                detail: format!("inventory exceeds the {max_rows}-row bound"),
            });
        }

        for row in &self.dm_lookup {
            validate_field(&row.project_id)?;
            validate_field(&row.user_id_1)?;
            validate_field(&row.user_id_2)?;
            validate_field(&row.conversation_id)?;
        }
        for row in &self.members {
            validate_field(&row.project_id)?;
            validate_field(&row.conversation_id)?;
            validate_field(&row.user_id)?;
        }
        for row in &self.messages {
            validate_field(&row.project_id)?;
            validate_field(&row.conversation_id)?;
            validate_field(&row.message_id)?;
            validate_field(&row.sender_id)?;
            validate_field(&row.recipient_id)?;
        }
        for row in &self.read_state {
            validate_field(&row.project_id)?;
            validate_field(&row.conversation_id)?;
            validate_field(&row.reader_id)?;
            validate_field(&row.through_message_id)?;
        }
        for row in &self.conversations {
            validate_field(&row.project_id)?;
            validate_field(&row.conversation_id)?;
            validate_field(&row.user_id)?;
        }

        Ok(())
    }

    /// Serializes this snapshot to the canonical JSON export form. The snapshot
    /// is validated first, so an exporter cannot emit a manifest that disagrees
    /// with its rows.
    pub fn to_inventory_json(&self) -> Result<String, InventoryParseError> {
        self.validate_with_max_rows(MAX_INVENTORY_ROWS)?;
        let export = InventoryExportRef {
            version: INVENTORY_FORMAT_VERSION,
            complete: self.complete,
            manifest: &self.manifest,
            dm_lookup: &self.dm_lookup,
            members: &self.members,
            messages: &self.messages,
            read_state: &self.read_state,
            user_conversations: &self.conversations,
        };
        serde_json::to_string(&export).map_err(|error| InventoryParseError {
            line: 0,
            detail: error.to_string(),
        })
    }
}

/// Totals, declared coverage, and findings. Callers must treat an empty
/// `findings` as "clean for the bounded snapshot that was supplied", never as
/// "no exposure in production". [`InventoryReport::is_clean`] also requires
/// that the snapshot declared itself complete and that its manifest matches the
/// rows actually present.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct InventoryReport {
    /// Whether the export was complete **and** its manifest matched. `false`
    /// means the auditor cannot make any completeness claim.
    pub complete: bool,
    /// The exporter's declared row counts (kept for the operator record).
    pub manifest: InventoryManifest,
    pub dm_lookup_rows: usize,
    pub member_rows: usize,
    pub message_rows: usize,
    pub read_state_rows: usize,
    pub conversation_rows: usize,
    pub findings: Vec<InventoryFinding>,
}

impl InventoryReport {
    /// Clean means: the snapshot was explicitly complete, its manifest matched,
    /// **and** no finding was observed in it. An incomplete or misdeclared scan
    /// is never clean, even with zero findings.
    pub fn is_clean(&self) -> bool {
        self.complete && self.findings.is_empty()
    }

    /// Whether an operator must review this report before any follow-up data
    /// change. A partial or misdeclared scan requires review even when it found
    /// nothing.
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
    // UUID-aware, matching the runtime containment check. A stored id may be
    // the canonical UUID in a different spelling; treating it as `Unknown`
    // here would make the audit miss an ambiguous legacy row that the runtime
    // denies.
    if same_conversation_id(
        conversation_id,
        &mint_conversation_id(project_id, user_id_1, user_id_2),
    ) {
        DerivationScheme::CanonicalV2
    } else if same_conversation_id(
        conversation_id,
        &legacy_conversation_id(project_id, user_id_1, user_id_2),
    ) {
        DerivationScheme::LegacyV1
    } else {
        DerivationScheme::Unknown
    }
}

/// Pure audit over a complete, bounded read-only snapshot.
///
/// Every conversation named by **any** of the five tables is inspected. A
/// conversation with no `dm_lookup` row is `MissingMapping` even when it has no
/// messages, so a members-only, cursor-only, or list-only row cannot be treated
/// as an empty/unknown success. A conversation with exactly one mapped pair is
/// checked for a zero or wrong member set, message parties, cursor targets,
/// readers, and list owners.
fn audit_rows(snapshot: &InventorySnapshot, report: &mut InventoryReport) {
    use std::collections::{BTreeMap, BTreeSet};

    let mut pairs_by_conversation: BTreeMap<(&str, &str), BTreeSet<(String, String)>> =
        BTreeMap::new();
    let mut members_by_conversation: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    let mut messages_by_conversation: BTreeMap<(&str, &str), Vec<&MessagePartyRow>> =
        BTreeMap::new();
    let mut messages_by_id: BTreeMap<(&str, &str, &str), &MessagePartyRow> = BTreeMap::new();
    let mut readers_by_conversation: BTreeMap<(&str, &str), Vec<&ReadStateRow>> = BTreeMap::new();
    let mut owners_by_conversation: BTreeMap<(&str, &str), Vec<&ConversationListRow>> =
        BTreeMap::new();
    let mut conversation_keys: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut self_pairs: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut ambiguous_seen: BTreeSet<(&str, &str)> = BTreeSet::new();

    for row in &snapshot.dm_lookup {
        let key = (row.project_id.as_str(), row.conversation_id.as_str());
        conversation_keys.insert(key);
        pairs_by_conversation
            .entry(key)
            .or_default()
            .insert(sorted_pair(&row.user_id_1, &row.user_id_2));
        if row.user_id_1 == row.user_id_2 && self_pairs.insert(key) {
            report.findings.push(InventoryFinding::SelfPairMapping {
                project_id: row.project_id.clone(),
                conversation_id: row.conversation_id.clone(),
                user_id: row.user_id_1.clone(),
            });
        }
    }
    for row in &snapshot.members {
        let key = (row.project_id.as_str(), row.conversation_id.as_str());
        conversation_keys.insert(key);
        members_by_conversation
            .entry(key)
            .or_default()
            .insert(row.user_id.as_str());
    }
    for row in &snapshot.messages {
        let key = (row.project_id.as_str(), row.conversation_id.as_str());
        conversation_keys.insert(key);
        messages_by_conversation.entry(key).or_default().push(row);
        messages_by_id.insert(
            (
                row.project_id.as_str(),
                row.conversation_id.as_str(),
                row.message_id.as_str(),
            ),
            row,
        );
    }
    for row in &snapshot.read_state {
        let key = (row.project_id.as_str(), row.conversation_id.as_str());
        conversation_keys.insert(key);
        readers_by_conversation.entry(key).or_default().push(row);
    }
    for row in &snapshot.conversations {
        let key = (row.project_id.as_str(), row.conversation_id.as_str());
        conversation_keys.insert(key);
        owners_by_conversation.entry(key).or_default().push(row);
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
    // unambiguous by construction and must not be reported. Dedup with a
    // BTreeSet, not a linear `Vec::contains`, so a large alias set is O(n log n).
    for row in &snapshot.dm_lookup {
        if row.user_id_1 == row.user_id_2 {
            continue;
        }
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
            let key = (row.project_id.as_str(), row.conversation_id.as_str());
            if !ambiguous_seen.insert(key) {
                continue;
            }
            let pairs: Vec<(String, String)> = {
                let pair_key = legacy_pair_key(&row.user_id_1, &row.user_id_2);
                let mut pairs: Vec<(String, String)> = legacy_key_splits(&pair_key)
                    .into_iter()
                    .map(|(left, right)| sorted_pair(left, right))
                    .collect();
                pairs.sort();
                pairs.dedup();
                pairs
            };
            report.findings.push(InventoryFinding::AmbiguousLegacyKey {
                project_id: row.project_id.clone(),
                conversation_id: row.conversation_id.clone(),
                pairs,
            });
        }
    }

    // Union of every conversation named by any table. This is what makes a
    // members-only, cursor-only, or list-only row visible instead of being
    // dropped because it has no messages.
    for (project_id, conversation_id) in conversation_keys {
        let key = (project_id, conversation_id);
        let members = members_by_conversation.get(&key);
        let member_count = members.map_or(0, |members| members.len());
        let messages = messages_by_conversation.get(&key);
        let readers = readers_by_conversation.get(&key);
        let owners = owners_by_conversation.get(&key);

        let evidence = ConversationEvidence {
            members: member_count,
            messages: messages.map_or(0, |rows| rows.len()),
            read_state: readers.map_or(0, |rows| rows.len()),
            conversation_rows: owners.map_or(0, |rows| rows.len()),
        };

        let pairs = pairs_by_conversation.get(&key);
        match pairs.map(|pairs| pairs.len()) {
            None | Some(0) => {
                // No mapping: ownership is unknown, so quarantine the whole
                // conversation regardless of whether it has messages.
                report.findings.push(InventoryFinding::MissingMapping {
                    project_id: project_id.to_string(),
                    conversation_id: conversation_id.to_string(),
                    evidence,
                });
                if member_count != 2 {
                    report
                        .findings
                        .push(InventoryFinding::MembershipCardinality {
                            project_id: project_id.to_string(),
                            conversation_id: conversation_id.to_string(),
                            members: member_count,
                        });
                }
                continue;
            }
            Some(1) => {
                let pair = pairs
                    .and_then(|pairs| pairs.iter().next())
                    .expect("one mapped pair");
                match members {
                    Some(members) if members.len() == 2 => {
                        let actual: Vec<String> =
                            members.iter().map(|member| member.to_string()).collect();
                        let expected = (pair.0.clone(), pair.1.clone());
                        if actual != vec![pair.0.clone(), pair.1.clone()] {
                            report
                                .findings
                                .push(InventoryFinding::MembershipPairMismatch {
                                    project_id: project_id.to_string(),
                                    conversation_id: conversation_id.to_string(),
                                    expected,
                                    actual,
                                });
                        }
                    }
                    _ => {
                        // Zero members (mapping-only) and any count other than
                        // two are both cardinality findings.
                        report
                            .findings
                            .push(InventoryFinding::MembershipCardinality {
                                project_id: project_id.to_string(),
                                conversation_id: conversation_id.to_string(),
                                members: member_count,
                            });
                    }
                }

                if let Some(rows) = messages {
                    let mismatched = rows
                        .iter()
                        .filter(|message| {
                            &sorted_pair(&message.sender_id, &message.recipient_id) != pair
                        })
                        .count();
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

                if let Some(rows) = readers {
                    for row in rows {
                        if pair.0 != row.reader_id && pair.1 != row.reader_id {
                            report.findings.push(InventoryFinding::UnexpectedReader {
                                project_id: project_id.to_string(),
                                conversation_id: conversation_id.to_string(),
                                reader_id: row.reader_id.clone(),
                            });
                        }

                        // Validate every member cursor's target against the
                        // same exact pair. A cursor row records a reader, not
                        // proof that the target message belongs to them.
                        match messages_by_id.get(&(
                            row.project_id.as_str(),
                            row.conversation_id.as_str(),
                            row.through_message_id.as_str(),
                        )) {
                            Some(target) => {
                                if &sorted_pair(&target.sender_id, &target.recipient_id) != pair {
                                    report.findings.push(
                                        InventoryFinding::ReadCursorTargetMismatch {
                                            project_id: row.project_id.clone(),
                                            conversation_id: row.conversation_id.clone(),
                                            reader_id: row.reader_id.clone(),
                                            through_message_id: row.through_message_id.clone(),
                                        },
                                    );
                                }
                            }
                            None => {
                                // The export cannot prove the target; do not
                                // fabricate a clean binding.
                                report
                                    .findings
                                    .push(InventoryFinding::ReadCursorTargetMissing {
                                        project_id: row.project_id.clone(),
                                        conversation_id: row.conversation_id.clone(),
                                        reader_id: row.reader_id.clone(),
                                        through_message_id: row.through_message_id.clone(),
                                    });
                            }
                        }
                    }
                }

                if let Some(rows) = owners {
                    for row in rows {
                        if pair.0 != row.user_id && pair.1 != row.user_id {
                            report
                                .findings
                                .push(InventoryFinding::UnexpectedConversationOwner {
                                    project_id: project_id.to_string(),
                                    conversation_id: conversation_id.to_string(),
                                    user_id: row.user_id.clone(),
                                });
                        }
                    }
                }
            }
            Some(_) => {
                // Shared id: no single owner, so only the shared-id and
                // cardinality findings are meaningful. Parties, readers,
                // cursor targets, and list owners cannot be attributed to one
                // pair.
                if member_count != 2 {
                    report
                        .findings
                        .push(InventoryFinding::MembershipCardinality {
                            project_id: project_id.to_string(),
                            conversation_id: conversation_id.to_string(),
                            members: member_count,
                        });
                }
            }
        }
    }
}

/// Hard bound on the input text, checked **before** any JSON allocation. A
/// 16 MiB export can still hold the 100k-row bound for normal ids, but it keeps
/// a hostile or accidental file from forcing an unbounded parse.
pub const MAX_INVENTORY_EXPORT_BYTES: usize = 16 * 1024 * 1024;

/// Version line expected by [`parse_inventory_snapshot`].
pub const INVENTORY_FORMAT_VERSION: u32 = 1;

/// Hard bound on rows accepted from one export. A larger export is rejected
/// rather than truncated: a silently truncated inventory could be mistaken for
/// a complete one.
pub const MAX_INVENTORY_ROWS: usize = 100_000;

/// Hard bound on one string field. Tabs, newlines, carriage returns, NUL,
/// Unicode, and `|` are preserved by JSON; only their length is bounded.
pub const MAX_INVENTORY_FIELD_LEN: usize = 4_096;

/// A malformed inventory export. The line number is 1-based when the error came
/// from the JSON parser; validation errors use 0.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InventoryParseError {
    pub line: usize,
    pub detail: String,
}

impl std::fmt::Display for InventoryParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line == 0 {
            write!(formatter, "inventory export: {}", self.detail)
        } else {
            write!(
                formatter,
                "inventory export line {}: {}",
                self.line, self.detail
            )
        }
    }
}

impl std::error::Error for InventoryParseError {}

#[derive(Serialize)]
struct InventoryExportRef<'a> {
    version: u32,
    complete: bool,
    manifest: &'a InventoryManifest,
    dm_lookup: &'a [DmLookupRow],
    members: &'a [MemberRow],
    messages: &'a [MessagePartyRow],
    read_state: &'a [ReadStateRow],
    user_conversations: &'a [ConversationListRow],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InventoryExport {
    version: u32,
    complete: bool,
    manifest: InventoryManifest,
    dm_lookup: Vec<DmLookupRow>,
    members: Vec<MemberRow>,
    messages: Vec<MessagePartyRow>,
    read_state: Vec<ReadStateRow>,
    user_conversations: Vec<ConversationListRow>,
}

fn validate_field(field: &str) -> Result<(), InventoryParseError> {
    if field.len() <= MAX_INVENTORY_FIELD_LEN {
        Ok(())
    } else {
        Err(InventoryParseError {
            line: 0,
            detail: format!(
                "field exceeds the {MAX_INVENTORY_FIELD_LEN}-byte bound ({} bytes)",
                field.len()
            ),
        })
    }
}

/// Parses a bounded, offline inventory export. Performs no I/O and never
/// touches a database.
///
/// JSON schema (all top-level and row fields are required; unknown fields and
/// duplicate fields are rejected):
///
/// ```json
/// {
///   "version": 1,
///   "complete": true,
///   "manifest": {
///     "dm_lookup": 0, "members": 0, "messages": 0,
///     "read_state": 0, "user_conversations": 0
///   },
///   "dm_lookup": [
///     {"project_id":"p","user_id_1":"a","user_id_2":"b","conversation_id":"c"}
///   ],
///   "members": [
///     {"project_id":"p","conversation_id":"c","user_id":"a"}
///   ],
///   "messages": [
///     {"project_id":"p","conversation_id":"c","message_id":"m",
///      "sender_id":"a","recipient_id":"b"}
///   ],
///   "read_state": [
///     {"project_id":"p","conversation_id":"c","reader_id":"a",
///      "through_message_id":"m"}
///   ],
///   "user_conversations": [
///     {"project_id":"p","conversation_id":"c","user_id":"a"}
///   ]
/// }
/// ```
///
/// The manifest is mandatory for every table, even an empty one; a missing
/// table is a parse error and can never be treated as an empty clean result.
/// A complete export must include every message-party row so a read cursor's
/// target can be proven; a missing target is reported as unknown, not clean.
/// `complete` is the exporter's assertion, not something this parser can verify
/// against the source database.
pub fn parse_inventory_snapshot(input: &str) -> Result<InventorySnapshot, InventoryParseError> {
    parse_inventory_snapshot_with_limits(input, MAX_INVENTORY_EXPORT_BYTES, MAX_INVENTORY_ROWS)
}

fn parse_inventory_snapshot_with_limits(
    input: &str,
    max_bytes: usize,
    max_rows: usize,
) -> Result<InventorySnapshot, InventoryParseError> {
    // Check the total size before handing the text to the JSON parser, so a
    // hostile file cannot force allocations proportional to an unbounded input.
    if input.len() > max_bytes {
        return Err(InventoryParseError {
            line: 0,
            detail: format!(
                "export exceeds the {max_bytes}-byte input bound ({} bytes)",
                input.len()
            ),
        });
    }

    let export: InventoryExport =
        serde_json::from_str(input).map_err(|error| InventoryParseError {
            line: error.line(),
            detail: error.to_string(),
        })?;

    if export.version != INVENTORY_FORMAT_VERSION {
        return Err(InventoryParseError {
            line: 0,
            detail: format!(
                "unsupported inventory version {}, expected {INVENTORY_FORMAT_VERSION}",
                export.version
            ),
        });
    }

    let snapshot = InventorySnapshot {
        complete: export.complete,
        manifest: export.manifest,
        dm_lookup: export.dm_lookup,
        members: export.members,
        messages: export.messages,
        read_state: export.read_state,
        conversations: export.user_conversations,
    };
    snapshot.validate_with_max_rows(max_rows)?;
    Ok(snapshot)
}

/// Read-only reference queries for an operator-produced export.
///
/// These constants are **not executed by any test or binary in this branch**.
/// The earlier `#[ignore]` runner migrated the schema and scanned tables
/// without a bound, which is not an acceptable inventory tool. Until a
/// genuinely paged CQL reader exists, the supported input is the bounded,
/// offline JSON export parsed by [`parse_inventory_snapshot`].
#[allow(dead_code)]
pub mod inventory_queries {
    pub const DM_LOOKUP: &str = "SELECT project_id, user_id_1, user_id_2, conversation_id \
                                 FROM affinity.dm_lookup";
    pub const MEMBERS: &str = "SELECT project_id, conversation_id, user_id \
                               FROM affinity.conversation_members";
    pub const MESSAGE_PARTIES: &str = "SELECT project_id, conversation_id, message_id, sender_id, recipient_id \
         FROM affinity.direct_messages";
    /// The reader and target of a cursor. The table is keyed by `reader_id`, and
    /// the target id is required so the audit can prove the cursor message
    /// belongs to the exact pair.
    pub const READ_STATE: &str = "SELECT project_id, conversation_id, reader_id, \
                                  through_message_id FROM affinity.conversation_read_state";
    /// Conversation-list metadata, used to catch a foreign thread in a user's
    /// list. Kept alongside the other reference queries for export builders.
    pub const USER_CONVERSATIONS: &str = "SELECT project_id, conversation_id, user_id \
                                          FROM affinity.user_conversations";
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
        // UUID-aware, matching the runtime check: a different spelling of the
        // same UUID is still the same derivation, not `Unknown`.
        assert_eq!(
            derivation_scheme("p", &v1.to_uppercase(), "a", "b"),
            DerivationScheme::LegacyV1
        );
        assert_eq!(
            derivation_scheme("p", &format!("{{{v1}}}"), "a", "b"),
            DerivationScheme::LegacyV1
        );
        assert_eq!(
            derivation_scheme("p", &v2.to_uppercase(), "a", "b"),
            DerivationScheme::CanonicalV2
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

    fn read_state(
        project: &str,
        conversation: &str,
        reader: &str,
        through_message_id: &str,
    ) -> ReadStateRow {
        ReadStateRow {
            project_id: project.to_string(),
            conversation_id: conversation.to_string(),
            reader_id: reader.to_string(),
            through_message_id: through_message_id.to_string(),
        }
    }

    fn conversation_owner(project: &str, conversation: &str, user: &str) -> ConversationListRow {
        ConversationListRow {
            project_id: project.to_string(),
            conversation_id: conversation.to_string(),
            user_id: user.to_string(),
        }
    }

    /// Builds a snapshot whose manifest exactly matches the arrays. The tests
    /// use this to represent a complete export; a misdeclared manifest is
    /// constructed explicitly in its own test.
    fn snapshot(
        complete: bool,
        dm_lookup: Vec<DmLookupRow>,
        members: Vec<MemberRow>,
        messages: Vec<MessagePartyRow>,
        read_state: Vec<ReadStateRow>,
        conversations: Vec<ConversationListRow>,
    ) -> InventorySnapshot {
        let manifest = InventoryManifest {
            dm_lookup: dm_lookup.len(),
            members: members.len(),
            messages: messages.len(),
            read_state: read_state.len(),
            user_conversations: conversations.len(),
        };
        InventorySnapshot {
            complete,
            manifest,
            dm_lookup,
            members,
            messages,
            read_state,
            conversations,
        }
    }

    #[test]
    fn inventory_flags_a_seeded_alias_and_clears_a_clean_project() {
        let aliased = "e8bc8410-7a7f-5c9b-bf12-7308b742f568";
        let clean_id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let dm = vec![
            lookup("p", "a", "b|c", aliased),
            lookup("p", "a|b", "c", aliased),
            lookup("clean", "x", "y", clean_id),
        ];
        let members = vec![
            member("p", aliased, "a"),
            member("p", aliased, "b|c"),
            member("p", aliased, "a|b"),
            member("p", aliased, "c"),
            member("clean", clean_id, "x"),
            member("clean", clean_id, "y"),
        ];
        let messages = vec![
            message("p", aliased, "m1", "a", "b|c"),
            message("p", aliased, "m2", "a|b", "c"),
            message("clean", clean_id, "m3", "x", "y"),
        ];

        let report = snapshot(true, dm, members, messages, vec![], vec![]).audit();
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
            | InventoryFinding::SelfPairMapping { project_id, .. }
            | InventoryFinding::MembershipCardinality { project_id, .. }
            | InventoryFinding::MembershipPairMismatch { project_id, .. }
            | InventoryFinding::AmbiguousLegacyKey { project_id, .. }
            | InventoryFinding::MessagePartyMismatch { project_id, .. }
            | InventoryFinding::MissingMapping { project_id, .. }
            | InventoryFinding::UnexpectedReader { project_id, .. }
            | InventoryFinding::ReadCursorTargetMismatch { project_id, .. }
            | InventoryFinding::ReadCursorTargetMissing { project_id, .. }
            | InventoryFinding::UnexpectedConversationOwner { project_id, .. } => {
                project_id != "clean"
            }
            // A matching manifest cannot produce this finding.
            InventoryFinding::ManifestMismatch { .. } => false,
        }));
        assert!(report.complete);
    }

    #[test]
    fn inventory_does_not_flag_a_healthy_v2_pair_with_a_delimiter() {
        let v2 = mint_conversation_id("p", "a", "b|c");
        let dm = vec![lookup("p", "a", "b|c", &v2)];
        let members = vec![member("p", &v2, "a"), member("p", &v2, "b|c")];
        let messages = vec![message("p", &v2, "m", "a", "b|c")];
        let report = snapshot(true, dm, members, messages, vec![], vec![]).audit();
        assert!(
            report.is_clean(),
            "a v2 row is unambiguous even when the pair contains '|': {:?}",
            report.findings
        );
        // The same pair stored under the legacy derivation is reported.
        let legacy = legacy_conversation_id("p", "a", "b|c");
        let dm = vec![lookup("p", "a", "b|c", &legacy)];
        let members = vec![member("p", &legacy, "a"), member("p", &legacy, "b|c")];
        let messages = vec![message("p", &legacy, "m", "a", "b|c")];
        let report = snapshot(true, dm, members, messages, vec![], vec![]).audit();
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
        let report = snapshot(true, vec![], vec![], messages, vec![], vec![]).audit();
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::MissingMapping { evidence, .. }
                if evidence.messages == 1 && evidence.members == 0
        )));
        // Zero members is also a cardinality finding, even without a mapping.
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::MembershipCardinality { members: 0, .. }
        )));
        assert!(!report.is_clean());
    }

    #[test]
    fn inventory_flags_a_read_cursor_outside_the_pair() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let dm = vec![lookup("p", "a", "b", id)];
        let members = vec![member("p", id, "a"), member("p", id, "b")];
        let messages = vec![message("p", id, "m1", "a", "b")];
        let read_state = vec![read_state("p", id, "eve", "m1")];
        let report = snapshot(true, dm, members, messages, read_state, vec![]).audit();
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::UnexpectedReader { reader_id, .. } if reader_id == "eve"
        )));
        // The cursor target itself is valid for the pair; only the reader is
        // foreign.
        assert!(
            !report.findings.iter().any(|finding| matches!(
                finding,
                InventoryFinding::ReadCursorTargetMismatch { .. }
            ))
        );
    }

    #[test]
    fn read_cursor_target_must_match_the_exact_pair() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let dm = vec![lookup("p", "a", "b", id)];
        let members = vec![member("p", id, "a"), member("p", id, "b")];
        let messages = vec![
            message("p", id, "latest", "a", "b"),
            message("p", id, "foreign", "c", "d"),
        ];
        let read_state = vec![read_state("p", id, "a", "foreign")];
        let report = snapshot(true, dm, members, messages, read_state, vec![]).audit();
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::ReadCursorTargetMismatch { through_message_id, .. }
                if through_message_id == "foreign"
        )));
        assert!(!report.is_clean());
    }

    #[test]
    fn read_cursor_target_missing_is_unknown_not_clean() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let dm = vec![lookup("p", "a", "b", id)];
        let members = vec![member("p", id, "a"), member("p", id, "b")];
        let read_state = vec![read_state("p", id, "a", "absent")];
        let report = snapshot(true, dm, members, vec![], read_state, vec![]).audit();
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::ReadCursorTargetMissing { through_message_id, .. }
                if through_message_id == "absent"
        )));
        assert!(!report.is_clean());
    }

    #[test]
    fn exactly_two_wrong_members_are_not_clean() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let dm = vec![lookup("p", "a", "b", id)];
        let members = vec![member("p", id, "a"), member("p", id, "carol")];
        let report = snapshot(true, dm, members, vec![], vec![], vec![]).audit();
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::MembershipPairMismatch { expected, actual, .. }
                if expected == &("a".to_string(), "b".to_string())
                    && actual == &vec!["a".to_string(), "carol".to_string()]
        )));
        assert!(!report.is_clean());
    }

    #[test]
    fn members_only_missing_mapping_is_quarantined() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let members = vec![member("p", id, "a"), member("p", id, "b")];
        let report = snapshot(true, vec![], members, vec![], vec![], vec![]).audit();
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::MissingMapping { evidence, .. }
                if evidence.members == 2 && evidence.messages == 0
        )));
        assert!(!report.is_clean());
    }

    #[test]
    fn cursor_only_missing_mapping_is_quarantined() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let read_state = vec![read_state("p", id, "a", "m1")];
        let report = snapshot(true, vec![], vec![], vec![], read_state, vec![]).audit();
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::MissingMapping { evidence, .. }
                if evidence.read_state == 1 && evidence.messages == 0
        )));
        assert!(!report.is_clean());
    }

    #[test]
    fn list_only_missing_mapping_is_quarantined() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let conversations = vec![conversation_owner("p", id, "a")];
        let report = snapshot(true, vec![], vec![], vec![], vec![], conversations).audit();
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::MissingMapping { evidence, .. }
                if evidence.conversation_rows == 1
        )));
        assert!(!report.is_clean());
    }

    #[test]
    fn self_pair_mapping_is_quarantined() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let dm = vec![lookup("p", "a", "a", id)];
        let report = snapshot(true, dm, vec![], vec![], vec![], vec![]).audit();
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::SelfPairMapping { user_id, .. } if user_id == "a"
        )));
        assert!(!report.is_clean());
    }

    #[test]
    fn uppercase_and_braced_legacy_spellings_are_still_flagged_ambiguous() {
        let legacy = legacy_conversation_id("p", "a", "b|c");
        for spelling in [legacy.to_uppercase(), format!("{{{legacy}}}")] {
            let dm = vec![lookup("p", "a", "b|c", &spelling)];
            let members = vec![member("p", &spelling, "a"), member("p", &spelling, "b|c")];
            let messages = vec![message("p", &spelling, "m", "a", "b|c")];
            let report = snapshot(true, dm, members, messages, vec![], vec![]).audit();
            assert!(
                report
                    .findings
                    .iter()
                    .any(|finding| matches!(finding, InventoryFinding::AmbiguousLegacyKey { .. })),
                "spelling {spelling} must still be classified as the legacy derivation"
            );
        }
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
        let report = snapshot(true, dm, members, vec![], vec![], conversations).audit();
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::UnexpectedConversationOwner { user_id, .. } if user_id == "eve"
        )));
        assert_eq!(report.conversation_rows, 2);
        assert_eq!(
            report.findings[0].disposition(),
            InventoryDisposition::Quarantine
        );
    }

    #[test]
    fn empty_complete_snapshot_is_scoped_clean_with_manifest() {
        // A complete export with all five tables declared empty is clean **for
        // that declared boundary**, not a global safety claim. The manifest is
        // still present and explicit.
        let snapshot = snapshot(true, vec![], vec![], vec![], vec![], vec![]);
        assert_eq!(snapshot.manifest, InventoryManifest::default());
        assert_eq!(snapshot.total_rows(), 0);
        let report = snapshot.audit();
        assert!(report.is_clean());
        assert!(report.complete);
        assert_eq!(report.manifest, InventoryManifest::default());
    }

    #[test]
    fn incomplete_inventory_is_never_clean() {
        let report = snapshot(false, vec![], vec![], vec![], vec![], vec![]).audit();
        assert!(!report.is_clean());
        assert!(report.requires_operator_review());

        let complete = snapshot(true, vec![], vec![], vec![], vec![], vec![]).audit();
        assert!(complete.is_clean());
        assert!(!complete.requires_operator_review());
    }

    #[test]
    fn manifest_mismatch_is_not_clean() {
        let mut snapshot = snapshot(true, vec![], vec![], vec![], vec![], vec![]);
        snapshot.manifest.dm_lookup = 1;
        let report = snapshot.audit();
        assert!(!report.complete);
        assert!(!report.is_clean());
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::ManifestMismatch { table, declared, actual }
                if table == "dm_lookup" && *declared == 1 && *actual == 0
        )));
    }

    #[test]
    fn offline_json_export_parses_and_audits() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let snapshot = snapshot(
            true,
            vec![lookup("p", "a", "b", id)],
            vec![member("p", id, "a"), member("p", id, "b")],
            vec![message("p", id, "m1", "a", "b")],
            vec![read_state("p", id, "a", "m1")],
            vec![conversation_owner("p", id, "b")],
        );

        let json = snapshot.to_inventory_json().expect("serialize");
        let parsed = parse_inventory_snapshot(&json).expect("bounded export parses");
        assert_eq!(parsed, snapshot);
        let report = parsed.audit();
        assert!(report.is_clean(), "healthy export: {:?}", report.findings);
        assert!(report.complete);
    }

    #[test]
    fn offline_json_preserves_control_characters_without_row_splitting() {
        // Tabs, CR/LF, NUL, Unicode, and '|' are all legal in a stored id and
        // must not be able to split or inject a row.
        let a = "a\tb\nc\r\0é|";
        let b = "zzz";
        let conversation = "conv\tid\n\r\0é|";
        let (first, second) = canonical_pair(a, b);
        let snapshot = snapshot(
            true,
            vec![lookup("p", a, b, conversation)],
            vec![
                member("p", conversation, first),
                member("p", conversation, second),
            ],
            vec![message("p", conversation, "m\t1\n", first, second)],
            vec![read_state("p", conversation, first, "m\t1\n")],
            vec![conversation_owner("p", conversation, second)],
        );

        let json = snapshot.to_inventory_json().expect("serialize");
        // JSON escapes the control characters; the export is one line.
        assert_eq!(json.lines().count(), 1, "control chars must not split rows");
        let parsed = parse_inventory_snapshot(&json).expect("parse");
        assert_eq!(parsed, snapshot);
        assert_eq!(parsed.dm_lookup[0].user_id_1, first);
        assert_eq!(parsed.dm_lookup[0].user_id_2, second);
        assert_eq!(parsed.dm_lookup[0].conversation_id, conversation);
        assert_eq!(parsed.read_state[0].through_message_id, "m\t1\n");
        assert!(parsed.audit().is_clean());
    }

    #[test]
    fn offline_json_requires_every_table_even_when_empty() {
        let snapshot = snapshot(true, vec![], vec![], vec![], vec![], vec![]);
        let json = snapshot.to_inventory_json().expect("serialize");

        let mut value: serde_json::Value = serde_json::from_str(&json).expect("json value");
        value.as_object_mut().unwrap().remove("read_state");
        let missing_table = serde_json::to_string(&value).expect("serialize");
        assert!(parse_inventory_snapshot(&missing_table).is_err());

        let mut value: serde_json::Value = serde_json::from_str(&json).expect("json value");
        value["manifest"]
            .as_object_mut()
            .unwrap()
            .remove("read_state");
        let missing_manifest = serde_json::to_string(&value).expect("serialize");
        assert!(parse_inventory_snapshot(&missing_manifest).is_err());
    }

    #[test]
    fn offline_json_rejects_manifest_mismatch_duplicates_and_bounds() {
        let id = "2f1c1f6e-1b1e-4d1e-9d1e-1e1e1e1e1e1e";
        let snapshot = snapshot(
            true,
            vec![lookup("p", "a", "b", id)],
            vec![member("p", id, "a"), member("p", id, "b")],
            vec![message("p", id, "m1", "a", "b")],
            vec![read_state("p", id, "a", "m1")],
            vec![],
        );
        let json = snapshot.to_inventory_json().expect("serialize");

        // Manifest count disagrees with the array.
        let mut value: serde_json::Value = serde_json::from_str(&json).expect("json value");
        value["manifest"]["dm_lookup"] = serde_json::Value::from(99);
        let mismatched = serde_json::to_string(&value).expect("serialize");
        let error = parse_inventory_snapshot(&mismatched).expect_err("manifest mismatch");
        assert!(error.detail.contains("manifest"), "{error}");

        // Duplicate field is rejected, not last-write-wins.
        let duplicate = json.replace("\"complete\":true", "\"complete\":true,\"complete\":false");
        assert!(parse_inventory_snapshot(&duplicate).is_err());

        // Total byte cap is checked before parsing.
        let error = parse_inventory_snapshot_with_limits(&json, 8, MAX_INVENTORY_ROWS)
            .expect_err("byte cap");
        assert!(error.detail.contains("byte"), "{error}");

        // Row cap is enforced, not silently truncated.
        assert!(
            parse_inventory_snapshot_with_limits(&json, MAX_INVENTORY_EXPORT_BYTES, 2).is_err()
        );
    }

    #[test]
    fn offline_json_rejects_an_overlong_field() {
        let long = "a".repeat(MAX_INVENTORY_FIELD_LEN + 1);
        let snapshot = snapshot(
            true,
            vec![lookup("p", &long, "b", "conv")],
            vec![],
            vec![],
            vec![],
            vec![],
        );
        let error = snapshot
            .to_inventory_json()
            .expect_err("overlong field must be rejected");
        assert!(error.detail.contains("field"), "{error}");
    }

    #[test]
    fn offline_json_partial_export_is_not_clean() {
        let snapshot = snapshot(false, vec![], vec![], vec![], vec![], vec![]);
        let json = snapshot.to_inventory_json().expect("serialize");
        let parsed = parse_inventory_snapshot(&json).expect("partial export parses");
        assert!(!parsed.complete);
        assert!(!parsed.audit().is_clean());
    }
}
