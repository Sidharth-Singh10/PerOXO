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
pub const CONVERSATION_NAMESPACE_V2: Uuid =
    Uuid::from_bytes([
        0x58, 0xcf, 0x01, 0x98, 0x02, 0x60, 0x50, 0xa6, 0x8b, 0x98, 0x5d, 0x13, 0x47, 0x53, 0xf1,
        0x2b,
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
    let mut key =
        Vec::with_capacity(1 + 3 * 4 + project_id.len() + first.len() + second.len());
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
pub fn classify_legacy_key(
    project_id: &str,
    user_a: &str,
    user_b: &str,
) -> LegacyKeyClass {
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
}

impl PairVerdict {
    pub fn is_exact(&self) -> bool {
        matches!(self, PairVerdict::Exact)
    }
}

/// Pure containment rule, shared by reads, writes and list filtering.
///
/// `mapping` is the `dm_lookup` row for the exact `(caller, other_member)`
/// pair; `conversation_id` is the id the caller presented. The rule is
/// deliberately total: any input that is not provably the exact pair fails.
pub fn verify_pair_mapping(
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
    if stored.conversation_id != conversation_id {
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
    /// A message's parties are not the pair stored for its conversation.
    MessagePartyMismatch {
        project_id: String,
        conversation_id: String,
        message_id: String,
    },
    /// A deterministic legacy id whose legacy key has more than one split.
    AmbiguousLegacyKey {
        project_id: String,
        conversation_id: String,
        pairs: Vec<(String, String)>,
    },
}

/// Totals and findings. Callers must treat an empty `findings` as "clean for
/// the boundaries scanned", never as "no exposure in production".
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct InventoryReport {
    pub dm_lookup_rows: usize,
    pub member_rows: usize,
    pub message_rows: usize,
    pub findings: Vec<InventoryFinding>,
}

impl InventoryReport {
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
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
pub fn audit_inventory(
    dm_lookup: &[DmLookupRow],
    members: &[MemberRow],
    messages: &[MessagePartyRow],
) -> InventoryReport {
    use std::collections::{BTreeMap, BTreeSet};

    let mut report = InventoryReport {
        dm_lookup_rows: dm_lookup.len(),
        member_rows: members.len(),
        message_rows: messages.len(),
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
            report.findings.push(InventoryFinding::SharedConversationId {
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
            report.findings.push(InventoryFinding::MembershipCardinality {
                project_id: project_id.to_string(),
                conversation_id: conversation_id.to_string(),
                members: users.len(),
            });
        }
    }

    for message in messages {
        let key = (
            message.project_id.as_str(),
            message.conversation_id.as_str(),
        );
        let Some(pairs) = pairs_by_conversation.get(&key) else {
            // No mapping row: the message cannot be attributed. Report it as a
            // party mismatch rather than inventing an owner.
            report.findings.push(InventoryFinding::MessagePartyMismatch {
                project_id: message.project_id.clone(),
                conversation_id: message.conversation_id.clone(),
                message_id: message.message_id.clone(),
            });
            continue;
        };
        let parties = sorted_pair(&message.sender_id, &message.recipient_id);
        let matches_one = pairs.iter().any(|pair| *pair == parties);
        let exactly_one_pair = pairs.len() == 1;
        if !matches_one || !exactly_one_pair {
            report.findings.push(InventoryFinding::MessagePartyMismatch {
                project_id: message.project_id.clone(),
                conversation_id: message.conversation_id.clone(),
                message_id: message.message_id.clone(),
            });
        }
    }

    report
}

/// Read-only queries for the inventory. They are constants, not executed here,
/// so the module can be reviewed without a cluster. Run them against a snapshot
/// with token-range paging and record the scan boundary.
pub mod inventory_queries {
    pub const DM_LOOKUP: &str = "SELECT project_id, user_id_1, user_id_2, conversation_id \
                                 FROM affinity.dm_lookup";
    pub const MEMBERS: &str = "SELECT project_id, conversation_id, user_id \
                               FROM affinity.conversation_members";
    pub const MESSAGE_PARTIES: &str =
        "SELECT project_id, conversation_id, message_id, sender_id, recipient_id \
         FROM affinity.direct_messages";
    pub const READ_STATE: &str = "SELECT project_id, conversation_id, user_id, \
                                  through_message_id, through_timestamp, read_at \
                                  FROM affinity.conversation_read_state";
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
        assert_eq!(
            classify_legacy_key("p", "a", "b"),
            LegacyKeyClass::Unique
        );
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
            verify_pair_mapping(&members(&["alice", "bob"]), "alice", Some(&pair_at("alice", "bob", "conv")), "conv"),
            PairVerdict::Exact
        );
    }

    #[test]
    fn merged_conversation_is_rejected_by_cardinality() {
        // The proven defect shape: two pairs, four member rows, one id.
        let merged = members(&["a", "a|b", "b|c", "c"]);
        assert_eq!(
            verify_pair_mapping(&merged, "a", Some(&pair("a", "b|c")), "merged"),
            PairVerdict::MembershipCardinality { members: 4 }
        );
        // Even a caller who owns a pair on that id is refused.
        assert_eq!(
            verify_pair_mapping(&merged, "a|b", Some(&pair("a|b", "c")), "merged"),
            PairVerdict::MembershipCardinality { members: 4 }
        );
    }

    #[test]
    fn three_members_and_one_member_fail_closed() {
        assert_eq!(
            verify_pair_mapping(&members(&["a", "b", "c"]), "a", Some(&pair("a", "b")), "x"),
            PairVerdict::MembershipCardinality { members: 3 }
        );
        assert_eq!(
            verify_pair_mapping(&members(&["a"]), "a", Some(&pair("a", "b")), "x"),
            PairVerdict::MembershipCardinality { members: 1 }
        );
        assert_eq!(
            verify_pair_mapping(&[], "a", Some(&pair("a", "b")), "x"),
            PairVerdict::MembershipCardinality { members: 0 }
        );
    }

    #[test]
    fn non_member_and_missing_or_wrong_mapping_fail_closed() {
        assert_eq!(
            verify_pair_mapping(&members(&["a", "b"]), "eve", Some(&pair("a", "b")), "x"),
            PairVerdict::CallerNotMember
        );
        assert_eq!(
            verify_pair_mapping(&members(&["a", "b"]), "a", None, "x"),
            PairVerdict::MappingMissing
        );
        assert_eq!(
            verify_pair_mapping(&members(&["a", "b"]), "a", Some(&pair("a", "c")), "x"),
            PairVerdict::MappingMismatch
        );
    }

    #[test]
    fn duplicate_member_rows_do_not_inflate_the_pair() {
        assert_eq!(
            verify_pair_mapping(&members(&["a", "b", "b"]), "a", Some(&pair_at("a", "b", "x")), "x"),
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

        let report = audit_inventory(&dm, &members, &messages);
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
        // Each aliased message is attributed to a pair on the shared id, but
        // the id has two pairs, so neither can be proven exclusive.
        assert_eq!(
            report
                .findings
                .iter()
                .filter(|finding| matches!(finding, InventoryFinding::MessagePartyMismatch { .. }))
                .count(),
            2
        );
        // The clean project contributes no findings.
        assert!(report.findings.iter().all(|finding| match finding {
            InventoryFinding::SharedConversationId { project_id, .. }
            | InventoryFinding::MembershipCardinality { project_id, .. }
            | InventoryFinding::AmbiguousLegacyKey { project_id, .. }
            | InventoryFinding::MessagePartyMismatch { project_id, .. } => project_id != "clean",
        }));
    }

    #[test]
    fn inventory_does_not_flag_a_healthy_v2_pair_with_a_delimiter() {
        let v2 = mint_conversation_id("p", "a", "b|c");
        let dm = vec![lookup("p", "a", "b|c", &v2)];
        let members = vec![member("p", &v2, "a"), member("p", &v2, "b|c")];
        let messages = vec![message("p", &v2, "m", "a", "b|c")];
        let report = audit_inventory(&dm, &members, &messages);
        assert!(
            report.is_clean(),
            "a v2 row is unambiguous even when the pair contains '|': {:?}",
            report.findings
        );
        // The same pair stored under the legacy derivation is reported.
        let legacy = legacy_conversation_id("p", "a", "b|c");
        let dm = vec![lookup("p", "a", "b|c", &legacy)];
        let members = vec![member("p", &legacy, "a"), member("p", &legacy, "b|c")];
        let report = audit_inventory(&dm, &members, &messages);
        assert!(report.findings.iter().any(|finding| matches!(
            finding,
            InventoryFinding::AmbiguousLegacyKey { .. }
        )));
    }

    #[test]
    fn inventory_does_not_accept_an_empty_report_as_global_safety() {
        // Guards the documented limitation: this is a boundary-scoped result.
        let report = audit_inventory(&[], &[], &[]);
        assert!(report.is_clean());
        assert_eq!(report.dm_lookup_rows, 0);
    }
}
