//! Deterministic workload generator shared by both prototypes.
//!
//! The same seed produces the same sequence of requests: same scopes, same
//! content bytes, same client ids, same timestamps. A run is only comparable
//! when both engines consumed an identical fixture; this module is the only
//! place the fixture is defined.

use sha2::{Digest, Sha256};

use crate::engine::AdmissionRequest;
use crate::format::{
    GREGORIAN_OFFSET_100NS, KIND_DIRECT, KIND_ROOM, payload_fingerprint,
};

pub const PROJECT_ID: &str = "bench_project";
pub const PRODUCERS: usize = 8;
pub const HOT_STREAMS: usize = 4;
pub const SHORT_STREAMS: usize = 500;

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
    for component in [project_id.as_bytes(), party_a.as_bytes(), party_b.as_bytes()] {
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
    let bucket = splitmix64(index.wrapping_mul(31).wrapping_add(7)) % 100;
    match bucket {
        0..=59 => 64,
        60..=84 => 1_024,
        85..=94 => 4_096,
        _ => 16_000,
    }
}

fn content_for(index: u64, len: usize) -> Vec<u8> {
    // Deterministic, valid UTF-8, and cheap to build. The exact bytes are not
    // meaningful; the fingerprint binds them.
    let mut content = Vec::with_capacity(len);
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
    if is_duplicate(index) { index - 1 } else { index }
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
         let stream = (splitmix64(index.wrapping_add(seed) ^ 0xBEEF) % SHORT_STREAMS as u64) as usize;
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
    let (kind, sender_id, destination_id, _) = scope_for(logical, seed);
    let client_message_id = bytes_from_hash(seed, logical);
    let len = content_len_for(logical);
    let content = content_for(logical, len);
    let tick_100ns = GREGORIAN_OFFSET_100NS + (logical as u64) * 10_000;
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
        payload_fingerprint,
    }
}

/// Request for send `index`, including the duplicate injection.
pub fn request_for(index: u64, seed: u64) -> AdmissionRequest {
    build_request(logical_index(index), seed)
}

/// A conflicting payload for `index`: same client key and scope, different
/// content. Used by the conflict tests, never by the throughput fixture.
pub fn conflicting_request(index: u64, seed: u64) -> AdmissionRequest {
    let mut request = request_for(index, seed);
    request.content[0] = if request.content[0] == b'z' { b'y' } else { b'z' };
    request.payload_fingerprint = payload_fingerprint(
        &request.project_id,
        &request.sender_id,
        request.kind,
        &request.destination_id,
        &request.client_message_id,
        &request.content,
    );
    request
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
        let retry = request_for(75, 42);
        let logical = build_request(74, 42);
        assert!(is_duplicate(75));
        assert_eq!(retry.client_message_id, logical.client_message_id);
        assert_eq!(retry.payload_fingerprint, logical.payload_fingerprint);
        assert_eq!(retry.content, logical.content);
    }

    #[test]
    fn conflicting_payload_keeps_the_key_and_changes_the_fingerprint() {
        let original = request_for(75, 42);
        let conflicting = conflicting_request(75, 42);
        assert_eq!(
            original.client_message_id,
            conflicting.client_message_id
        );
        assert_ne!(original.payload_fingerprint, conflicting.payload_fingerprint);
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
        let counts = (0..10_000u64)
            .map(content_len_for)
            .fold(std::collections::BTreeMap::new(), |mut map, len| {
                *map.entry(len).or_insert(0usize) += 1;
                map
            });
        assert!(counts.get(&64).unwrap() > &5_500);
        assert!(counts.get(&16_000).unwrap() > &300);
        assert!(counts.get(&16_000).unwrap() < &800);
    }
}
