//! Deterministic workload generator shared by both prototypes.
//!
//! The same seed produces the same sequence of requests: same scopes, same
//! content bytes, same client ids, same timestamps. A run is only comparable
//! when both engines consumed an identical fixture; this module is the only
//! place the fixture is defined.

use sha2::{Digest, Sha256};

use crate::journal::{
    AdmissionRequest, GREGORIAN_OFFSET_100NS, KIND_DIRECT, KIND_ROOM, canonical_parties,
    payload_fingerprint,
};

pub const PROJECT_ID: &str = "bench_project";
pub const PRODUCERS: usize = 8;
pub const HOT_STREAMS: usize = 4;
pub const SHORT_STREAMS: usize = 500;

/// Payload-size selector. The evaluation harness must be able to hold one
/// size fixed (64 B / 1 KiB / 16 KiB) as well as run the representative mix.
/// A size mode is fixture identity: it is hashed into the fixture manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeMode {
    Mix,
    Fixed(usize),
}

impl SizeMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "mix" => Some(SizeMode::Mix),
            "64" => Some(SizeMode::Fixed(64)),
            "1024" | "1k" => Some(SizeMode::Fixed(1_024)),
            "4096" | "4k" => Some(SizeMode::Fixed(4_096)),
            "16000" | "16k" => Some(SizeMode::Fixed(16_000)),
            _ => None,
        }
    }

    pub fn as_str(&self) -> String {
        match self {
            SizeMode::Mix => "mix".to_string(),
            SizeMode::Fixed(size) => size.to_string(),
        }
    }
}

/// Knobs that change the deterministic fixture. They are recorded in the run
/// manifest before measurement, and the resulting fixture digest is evidence:
/// a comparison is only valid when both sides consumed the same configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkloadConfig {
    pub seed: u64,
    pub size_mode: SizeMode,
    /// Duplicate retries per 1,000 sends. 20 = the 2 % plan default.
    pub duplicate_per_mille: u64,
    /// How far behind a retry replays. 1 = immediately preceding logical message.
    pub duplicate_lag: u64,
}

impl Default for WorkloadConfig {
    fn default() -> Self {
        Self {
            seed: 42,
            size_mode: SizeMode::Mix,
            duplicate_per_mille: 20,
            duplicate_lag: 1,
        }
    }
}

impl WorkloadConfig {
    pub fn content_len(&self, index: u64) -> usize {
        content_len_for_mode(index, self.size_mode)
    }

    /// Deterministic duplicate injection with a configurable ratio. Unlike the
    /// historical `is_duplicate`, this is not tied to one fixed 2 % cadence, so
    /// heavy-duplicate cells remain a valid fixture rather than every 50th send.
    pub fn is_duplicate(&self, index: u64) -> bool {
        if index < self.duplicate_lag || self.duplicate_per_mille == 0 {
            return false;
        }
        splitmix64(index ^ 0xD00D_5EED_1234_5678) % 1_000 < self.duplicate_per_mille
    }

    pub fn logical_index(&self, index: u64) -> u64 {
        if self.is_duplicate(index) {
            index - self.duplicate_lag
        } else {
            index
        }
    }
}

/// Base event time: 2023-11-14T22:13:20Z in Unix ms.
pub const BASE_UNIX_MS: i64 = 1_700_000_000_000;

/// Deterministic 64-bit hash used to build the fixture without storing it.
pub fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = value;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn bytes_from_hash(seed: u64, index: u64) -> [u8; 16] {
    let first = splitmix64(seed ^ index.wrapping_mul(0x2545_F491_4F6C_DD1D));
    let second = splitmix64(first);
    let mut bytes = [0u8; 16];
    bytes[0..8].copy_from_slice(&first.to_le_bytes());
    bytes[8..16].copy_from_slice(&second.to_le_bytes());
    // Non-nil and version 4 / RFC 4122 variant, matching a real client UUID.
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    bytes
}

/// The exact scope hash. Length-prefixed so `("ab","c")` cannot alias
/// `("a","bc")`; the project and kind are bound in too.
pub fn stream_key(project_id: &str, kind: u8, party_a: &str, party_b: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"peroxo.stream.v1\0");
    for component in [
        project_id.as_bytes(),
        party_a.as_bytes(),
        party_b.as_bytes(),
    ] {
        hasher.update((component.len() as u32).to_be_bytes());
        hasher.update(component);
    }
    hasher.update([kind]);
    hasher.finalize().into()
}

/// Public coordinate derivation used for `stream_seq` bookkeeping inside the
/// engines. Party order is canonical for DIRECT; ROOM uses an empty second
/// party, matching the four-part key in the record format.
pub fn canonical_scope(
    _project_id: &str,
    kind: u8,
    sender_id: &str,
    destination_id: &str,
) -> (String, String) {
    if kind == KIND_DIRECT {
        if sender_id < destination_id {
            (sender_id.to_string(), destination_id.to_string())
        } else {
            (destination_id.to_string(), sender_id.to_string())
        }
    } else {
        (destination_id.to_string(), String::new())
    }
}

/// Size mix from the benchmark plan: 60% 64 B, 25% 1 KiB, 10% 4 KiB, 5% 16 KiB.
pub fn content_len_for(index: u64) -> usize {
    content_len_for_mode(index, SizeMode::Mix)
}

/// Content length for a fixed size or the representative mix. `Fixed(0)` is
/// clamped to one byte because the journal contract rejects empty content.
pub fn content_len_for_mode(index: u64, mode: SizeMode) -> usize {
    match mode {
        SizeMode::Fixed(size) => size.clamp(1, 16_000),
        SizeMode::Mix => {
            let bucket = splitmix64(index.wrapping_mul(31).wrapping_add(7)) % 100;
            match bucket {
                0..=59 => 64,
                60..=84 => 1_024,
                85..=94 => 4_096,
                _ => 16_000,
            }
        }
    }
}

fn content_for(index: u64, len: usize) -> Vec<u8> {
    // The production content gate accepts at most 16,000 UTF-8 bytes *and* at
    // most 4,000 characters. The representative 16 KiB cell must therefore use
    // four-byte characters rather than 16,000 ASCII bytes, which the gateway
    // would reject as too long. Everything remains deterministic and valid.
    let mut content = Vec::with_capacity(len);
    if len > 4_000 {
        while content.len() + 4 <= len && content.len() / 4 < 4_000 {
            content.extend_from_slice("😀".as_bytes());
        }
    }
    let mut state = splitmix64(index ^ 0xA5A5_5A5A_1234_5678);
    while content.len() < len {
        state = splitmix64(state);
        for byte in state.to_le_bytes() {
            content.push(b'a' + (byte % 26));
            if content.len() == len {
                break;
            }
        }
    }
    content
}

/// 2% of sends are retries of the immediately preceding logical message.
pub fn is_duplicate(index: u64) -> bool {
    index > 0 && index % 50 == 25
}

/// The logical message index whose payload a retry replays.
pub fn logical_index(index: u64) -> u64 {
    if is_duplicate(index) {
        index - 1
    } else {
        index
    }
}

fn scope_for(index: u64, seed: u64) -> (u8, String, String, String) {
    let bucket = splitmix64(index ^ seed) % 100;
    if bucket < 40 {
        // Hot streams: 40% of traffic, 70/20/7/3 across four pairs.
        let pick = splitmix64(index.wrapping_add(seed) ^ 0xD1CE) % 100;
        let hot = match pick {
            0..=69 => 0,
            70..=89 => 1,
            90..=96 => 2,
            _ => 3,
        } % HOT_STREAMS;
        (
            KIND_DIRECT,
            format!("hot_s{hot}"),
            format!("hot_p{hot}"),
            String::new(),
        )
    } else if bucket < 65 {
        // Short conversations: 500 streams, sender fixed per stream.
        let stream =
            (splitmix64(index.wrapping_add(seed) ^ 0xBEEF) % SHORT_STREAMS as u64) as usize;
        (
            KIND_DIRECT,
            format!("short_s{stream}"),
            format!("short_p{stream}"),
            String::new(),
        )
    } else if bucket < 95 {
        // One-message streams: a fresh pair for every message.
        (
            KIND_DIRECT,
            format!("one_s{}", index % PRODUCERS as u64),
            format!("one_p{index}"),
            String::new(),
        )
    } else {
        // Rooms: same four-part key form, empty party_b.
        (
            KIND_ROOM,
            format!("room_s{}", index % PRODUCERS as u64),
            format!("room_{}", index % 3),
            String::new(),
        )
    }
}

/// Builds the request for a logical message index. Retries are handled by
/// [`request_for`], which resolves the logical index first.
pub fn build_request(logical: u64, seed: u64) -> AdmissionRequest {
    build_request_with(
        logical,
        &WorkloadConfig {
            seed,
            ..WorkloadConfig::default()
        },
    )
}

pub fn build_request_with(logical: u64, config: &WorkloadConfig) -> AdmissionRequest {
    let (kind, sender_id, destination_id, _) = scope_for(logical, config.seed);
    let client_message_id = bytes_from_hash(config.seed, logical);
    let len = config.content_len(logical);
    let content = content_for(logical, len);
    let tick_100ns = GREGORIAN_OFFSET_100NS + logical * 10_000;
    let created_at_ms = BASE_UNIX_MS + (logical as i64);
    let payload_fingerprint = payload_fingerprint(
        PROJECT_ID,
        &sender_id,
        kind,
        &destination_id,
        &client_message_id,
        &content,
    );

    AdmissionRequest {
        project_id: PROJECT_ID.to_string(),
        sender_id,
        destination_id,
        kind,
        client_message_id,
        tick_100ns,
        received_at_ms: created_at_ms,
        content,
        payload_fingerprint: Some(payload_fingerprint),
    }
}

/// Request for send `index`, including the duplicate injection.
pub fn request_for(index: u64, seed: u64) -> AdmissionRequest {
    request_for_with(
        index,
        &WorkloadConfig {
            seed,
            ..WorkloadConfig::default()
        },
    )
}

pub fn request_for_with(index: u64, config: &WorkloadConfig) -> AdmissionRequest {
    build_request_with(config.logical_index(index), config)
}

/// A conflicting payload for `index`: same client key and scope, different
/// content. Used by the conflict tests, never by the throughput fixture.
pub fn conflicting_request(index: u64, seed: u64) -> AdmissionRequest {
    conflicting_request_with(
        index,
        &WorkloadConfig {
            seed,
            ..WorkloadConfig::default()
        },
    )
}

pub fn conflicting_request_with(index: u64, config: &WorkloadConfig) -> AdmissionRequest {
    let mut request = request_for_with(index, config);
    let len = request.content.len();
    let mut content = content_for(index ^ 0x9E37_79B9_7F4A_7C15, len);
    if content == request.content {
        if len >= 4 {
            let replacement = if content.starts_with("😀".as_bytes()) {
                "😁".as_bytes()
            } else {
                "😀".as_bytes()
            };
            content[0..4].copy_from_slice(replacement);
        } else {
            content[0] = if content[0] == b'z' { b'y' } else { b'z' };
        }
    }
    request.content = content;
    request.payload_fingerprint = Some(payload_fingerprint(
        &request.project_id,
        &request.sender_id,
        request.kind,
        &request.destination_id,
        &request.client_message_id,
        &request.content,
    ));
    request
}

/// Fixture identity. The harness writes this before measurement; a run whose
/// fixture digest is missing or differs from the pre-registered one is not
/// comparable. Duplicate requests are counted explicitly so a heavy-retry cell
/// cannot silently look like a throughput win.
#[derive(Debug, Clone)]
pub struct FixtureManifest {
    pub count: u64,
    pub config: WorkloadConfig,
    pub digest_hex: String,
    pub distinct_streams: usize,
    pub size_counts: std::collections::BTreeMap<usize, u64>,
    pub duplicate_requests: u64,
}

pub fn fixture_manifest(count: u64, config: &WorkloadConfig) -> FixtureManifest {
    let mut hasher = Sha256::new();
    hasher.update(b"peroxo.fixture.v2\0");
    hasher.update(config.seed.to_le_bytes());
    hasher.update(b"size_mode=");
    hasher.update(config.size_mode.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(config.duplicate_per_mille.to_le_bytes());
    hasher.update(config.duplicate_lag.to_le_bytes());

    let mut sizes = std::collections::BTreeMap::new();
    let mut streams = std::collections::HashSet::new();
    let mut duplicates = 0u64;
    for index in 0..count {
        let request = request_for_with(index, config);
        if config.is_duplicate(index) {
            duplicates += 1;
        }
        let (first, second) =
            canonical_parties(&request.sender_id, &request.destination_id, request.kind);
        let key = stream_key(&request.project_id, request.kind, &first, &second);
        streams.insert(key);
        *sizes.entry(request.content.len()).or_insert(0u64) += 1;

        hasher.update(index.to_le_bytes());
        hasher.update((request.content.len() as u32).to_le_bytes());
        hasher.update(request.client_message_id);
        if let Some(fingerprint) = request.payload_fingerprint {
            hasher.update(fingerprint);
        }
        hasher.update((request.sender_id.len() as u32).to_le_bytes());
        hasher.update(request.sender_id.as_bytes());
        hasher.update((request.destination_id.len() as u32).to_le_bytes());
        hasher.update(request.destination_id.as_bytes());
        hasher.update([request.kind]);
        hasher.update(key);
    }
    FixtureManifest {
        count,
        config: *config,
        digest_hex: hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        distinct_streams: streams.len(),
        size_counts: sizes,
        duplicate_requests: duplicates,
    }
}

/// Intended send time in nanoseconds relative to the run start (open loop).
pub fn intended_offset_ns(index: u64, rate: u64) -> u128 {
    (index as u128) * 1_000_000_000 / rate as u128
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workload_is_deterministic_and_valid() {
        let first = build_request(1_234, 42);
        let second = build_request(1_234, 42);
        assert_eq!(first.client_message_id, second.client_message_id);
        assert_eq!(first.content, second.content);
        assert_eq!(first.payload_fingerprint, second.payload_fingerprint);
        assert!(!first.content.is_empty());
        assert!(std::str::from_utf8(&first.content).is_ok());
    }

    #[test]
    fn duplicate_injection_replays_the_exact_payload() {
        let config = WorkloadConfig::default();
        let retry_index = (1..100_000u64)
            .find(|index| config.is_duplicate(*index))
            .expect("the default fixture must contain a duplicate");
        let retry = request_for_with(retry_index, &config);
        let logical = build_request_with(config.logical_index(retry_index), &config);
        assert!(retry_index > config.duplicate_lag);
        assert_eq!(retry.client_message_id, logical.client_message_id);
        assert_eq!(retry.payload_fingerprint, logical.payload_fingerprint);
        assert_eq!(retry.content, logical.content);
    }

    #[test]
    fn conflicting_payload_keeps_the_key_and_changes_the_fingerprint() {
        let original = request_for(75, 42);
        let conflicting = conflicting_request(75, 42);
        assert_eq!(original.client_message_id, conflicting.client_message_id);
        assert_ne!(
            original.payload_fingerprint,
            conflicting.payload_fingerprint
        );
    }

    #[test]
    fn stream_key_is_order_independent_and_framed() {
        let (first, second) = canonical_scope("p", KIND_DIRECT, "a", "b|c");
        let (reversed_first, reversed_second) = canonical_scope("p", KIND_DIRECT, "b|c", "a");
        assert_eq!(
            stream_key("p", KIND_DIRECT, &first, &second),
            stream_key("p", KIND_DIRECT, &reversed_first, &reversed_second)
        );
        assert_ne!(
            stream_key("p", KIND_DIRECT, "ab", "c"),
            stream_key("p", KIND_DIRECT, "a", "bc")
        );
        assert_ne!(
            stream_key("p", KIND_DIRECT, "a", "b"),
            stream_key("q", KIND_DIRECT, "a", "b")
        );
        assert_ne!(
            stream_key("p", KIND_DIRECT, "a", "b"),
            stream_key("p", KIND_ROOM, "a", "b")
        );
    }

    #[test]
    fn content_mix_matches_the_declared_distribution() {
        let counts = (0..10_000u64).map(content_len_for).fold(
            std::collections::BTreeMap::new(),
            |mut map, len| {
                *map.entry(len).or_insert(0usize) += 1;
                map
            },
        );
        assert!(counts.get(&64).unwrap() > &5_500);
        assert!(counts.get(&16_000).unwrap() > &300);
        assert!(counts.get(&16_000).unwrap() < &800);
    }

    #[test]
    fn fixed_size_modes_are_exact_and_clamped() {
        assert_eq!(content_len_for_mode(0, SizeMode::Fixed(64)), 64);
        assert_eq!(content_len_for_mode(9_999, SizeMode::Fixed(1_024)), 1_024);
        assert_eq!(content_len_for_mode(5, SizeMode::Fixed(16_000)), 16_000);
        assert_eq!(content_len_for_mode(5, SizeMode::Fixed(0)), 1);
        assert_eq!(content_len_for_mode(5, SizeMode::Fixed(20_000)), 16_000);
    }

    #[test]
    fn duplicate_ratio_is_deterministic_and_heavy_mode_replays_exactly() {
        let light = WorkloadConfig {
            seed: 7,
            size_mode: SizeMode::Fixed(64),
            duplicate_per_mille: 20,
            duplicate_lag: 1,
        };
        let heavy = WorkloadConfig {
            duplicate_per_mille: 250,
            ..light
        };
        assert_eq!(light.is_duplicate(57), light.is_duplicate(57));
        let light_dups = (1..100_000u64).filter(|i| light.is_duplicate(*i)).count();
        let heavy_dups = (1..100_000u64).filter(|i| heavy.is_duplicate(*i)).count();
        assert!(light_dups > 1_700 && light_dups < 2_300, "{light_dups}");
        assert!(heavy_dups > 23_000 && heavy_dups < 27_000, "{heavy_dups}");
        let retry_index = (1..100_000u64)
            .find(|index| heavy.is_duplicate(*index))
            .expect("a heavy duplicate");
        let retry = request_for_with(retry_index, &heavy);
        let logical = build_request_with(heavy.logical_index(retry_index), &heavy);
        assert_eq!(retry.client_message_id, logical.client_message_id);
        assert_eq!(retry.content, logical.content);
        assert_eq!(retry.payload_fingerprint, logical.payload_fingerprint);
    }

    #[test]
    fn fixture_manifest_is_stable_and_config_sensitive() {
        let config = WorkloadConfig {
            seed: 11,
            size_mode: SizeMode::Fixed(64),
            duplicate_per_mille: 20,
            duplicate_lag: 1,
        };
        let first = fixture_manifest(1_000, &config);
        let second = fixture_manifest(1_000, &config);
        assert_eq!(first.digest_hex, second.digest_hex);
        assert_eq!(first.size_counts.get(&64), Some(&1_000));
        let expected_duplicates = (0..1_000u64)
            .filter(|index| config.is_duplicate(*index))
            .count() as u64;
        assert_eq!(first.duplicate_requests, expected_duplicates);
        assert!(
            expected_duplicates > 0,
            "the fixture must exercise the duplicate path"
        );
        let other = fixture_manifest(
            1_000,
            &WorkloadConfig {
                size_mode: SizeMode::Fixed(1_024),
                ..config
            },
        );
        assert_ne!(first.digest_hex, other.digest_hex);
    }
}
