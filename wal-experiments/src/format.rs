//! Frozen v1 record encoding for the Stage 0.5 prototypes.
//!
//! This implements the subset of `docs/wal/RECORD_FORMAT.md` that the isolated
//! slice needs: the 64-byte segment header, the 32-byte frame header, the
//! 4-byte trailer, `ADMIT` (0x01) and `COMPLETE` (0x02). Every other opcode is
//! rejected as `Unsupported`.
//!
//! The codec is explicit little-endian with fixed offsets and length prefixes.
//! Nothing here is protobuf, serde, `repr(C)`, or a struct overlay: a frame is
//! canonical bytes and decoding is bounded before allocation.
//!
//! Deliberate limits of this prototype: `PENDING`, `IDENTITY`, `STREAM`,
//! `QUARANTINE`, snapshots and manifests are not modelled. `delivery_hint` is
//! accepted as an opaque byte because v1 defines no enumeration for it; this
//! is recorded as a limitation rather than silently narrowed.

use std::fmt;

use sha2::{Digest, Sha256};

pub const FRAME_MAGIC: [u8; 4] = *b"POXW";
pub const SEGMENT_MAGIC: [u8; 4] = *b"POXG";

pub const FRAME_HEADER_LEN: usize = 32;
pub const FRAME_TRAILER_LEN: usize = 4;
pub const SEGMENT_HEADER_LEN: usize = 64;

pub const MAX_ID_LEN: usize = 128;
pub const MAX_CONTENT_BYTES: usize = 16_000;
pub const MAX_AUTH_ATTEST: usize = 168;

pub const ADMIT_FIXED: usize = 122;
pub const ADMIT_MIN: usize = 126;
pub const ADMIT_MAX: usize = 16_674;
pub const MAX_FRAME_PAYLOAD: usize = 16_674;
pub const MAX_FRAME: usize = 16_710;
pub const MAX_FRAME_RESERVE: usize = 32_768;

pub const COMPLETE_PAYLOAD: usize = 60;
pub const COMPLETE_FRAME: usize = 96;

pub const GREGORIAN_OFFSET_100NS: u64 = 0x01B2_1DD2_1381_4000;
pub const MAX_TICK_100NS: u64 = (1u64 << 60) - 1;
pub const NANOS_PER_TICK_100NS: u64 = 10_000;

pub const OPCODE_ADMIT: u8 = 0x01;
pub const OPCODE_COMPLETE: u8 = 0x02;

pub const KIND_DIRECT: u8 = 1;
pub const KIND_ROOM: u8 = 2;

pub const FLAG_MIRRORED: u8 = 0b0000_0001;
pub const FLAG_PERSISTED: u8 = 0b0000_0010;
pub const FLAG_PROJECTION_READY: u8 = 0b0000_0100;
pub const FLAG_PUBLISHED: u8 = 0b0000_1000;
pub const COMPLETE_FLAG_MASK: u8 = 0b0000_1111;

pub const SEGMENT_TARGET_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    ShortHeader { len: usize },
    Magic,
    FrameVersion(u16),
    UnknownOpcode(u8),
    UnsupportedOpcode(u8),
    Flags(u8),
    PayloadLength { declared: u32 },
    FrameLength { declared: u64, actual: usize },
    HeaderCrc { expected: u32, actual: u32 },
    PayloadCrc { expected: u32, actual: u32 },
    ReservedNonZero,
    Field(&'static str),
    Overflow(&'static str),
    Utf8,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DecodeError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub frame_version: u16,
    pub opcode: u8,
    pub flags: u8,
    pub payload_len: u32,
    pub authority_epoch: u64,
    pub frame_lsn: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admit {
    pub kind: u8,
    pub admission_seq: i64,
    pub stream_seq: i64,
    pub tick_100ns: u64,
    pub project_id: String,
    pub sender_id: String,
    pub destination_id: String,
    pub client_message_id: [u8; 16],
    pub server_message_id: [u8; 16],
    pub created_at_ms: i64,
    pub received_at_ms: i64,
    pub payload_fingerprint: [u8; 32],
    pub auth_attest: Vec<u8>,
    pub delivery_hint: u8,
    pub content: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Complete {
    pub admission_seq: i64,
    pub server_message_id: [u8; 16],
    pub payload_fingerprint: [u8; 32],
}

/// A fully validated frame: header, canonical payload, trailer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub header: FrameHeader,
    pub body: Body,
    raw: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    Admit(Admit),
    Complete(Complete),
}

impl Frame {
    pub fn as_bytes(&self) -> &[u8] {
        &self.raw
    }

    pub fn opcode(&self) -> u8 {
        self.header.opcode
    }
}

pub fn is_ascii_graphic_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID_LEN
        && value.chars().all(|c| c.is_ascii_graphic())
}

fn check_id(name: &'static str, value: &str) -> Result<(), DecodeError> {
    if is_ascii_graphic_id(value) {
        Ok(())
    } else {
        Err(DecodeError::Field(name))
    }
}

pub fn created_at_ms_from_tick(tick_100ns: u64) -> Result<i64, DecodeError> {
    if !(GREGORIAN_OFFSET_100NS..=MAX_TICK_100NS).contains(&tick_100ns) {
        return Err(DecodeError::Field("tick_100ns"));
    }
    i64::try_from((tick_100ns - GREGORIAN_OFFSET_100NS) / NANOS_PER_TICK_100NS)
        .map_err(|_| DecodeError::Overflow("created_at_ms"))
}

/// Builds an RFC 4122 version-1 UUID from a 100-ns timestamp and a per-frame
/// clock sequence. The node is a fixed local constant: the prototype has no
/// MAC address and v1 requires only a stable 48-bit node.
pub fn server_uuid_v1(tick_100ns: u64, clock_seq: u16) -> [u8; 16] {
    let time_low = (tick_100ns & 0xFFFF_FFFF) as u32;
    let time_mid = ((tick_100ns >> 32) & 0xFFFF) as u16;
    let time_hi = 0x1000 | ((tick_100ns >> 48) & 0x0FFF) as u16;

    let mut bytes = [0u8; 16];
    bytes[0..4].copy_from_slice(&time_low.to_be_bytes());
    bytes[4..6].copy_from_slice(&time_mid.to_be_bytes());
    bytes[6..8].copy_from_slice(&time_hi.to_be_bytes());
    bytes[8] = 0x80 | ((clock_seq >> 8) as u8 & 0x3F); // RFC 4122 variant
    bytes[9] = clock_seq as u8;
    bytes[10..16].copy_from_slice(&[0x02, 0x00, 0x5E, 0x10, 0x00, 0x01]);
    bytes
}

pub fn is_v1_uuid(bytes: &[u8; 16]) -> bool {
    let version = (bytes[6] >> 4) & 0x0F;
    let variant = bytes[8] >> 6;
    version == 1 && variant == 0b10 && bytes.iter().any(|byte| *byte != 0)
}

pub fn is_non_nil_uuid(bytes: &[u8; 16]) -> bool {
    bytes.iter().any(|byte| *byte != 0)
}

/// Claim fingerprint. The framing is length-prefixed so `("ab","c")` and
/// `("a","bc")` cannot alias; the real claim path uses the same idea over its
/// exact scope.
pub fn payload_fingerprint(
    project_id: &str,
    sender_id: &str,
    kind: u8,
    destination_id: &str,
    client_message_id: &[u8; 16],
    content: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"peroxo.dm.claim.v1\0");
    for component in [project_id.as_bytes(), sender_id.as_bytes(), destination_id.as_bytes()] {
        hasher.update((component.len() as u32).to_be_bytes());
        hasher.update(component);
    }
    hasher.update([kind]);
    hasher.update(client_message_id);
    hasher.update((content.len() as u32).to_be_bytes());
    hasher.update(content);
    hasher.finalize().into()
}

fn mask_is_closed(flags: u8) -> bool {
    let mirrored = flags & FLAG_MIRRORED != 0;
    let persisted = flags & FLAG_PERSISTED != 0;
    let projection = flags & FLAG_PROJECTION_READY != 0;
    let published = flags & FLAG_PUBLISHED != 0;
    (!persisted || mirrored)
        && (!projection || persisted)
        && (!published || projection)
}

fn put_u16(buf: &mut Vec<u8>, value: u16) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn put_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(buf: &mut Vec<u8>, value: u64) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn put_i64(buf: &mut Vec<u8>, value: i64) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn put_id(buf: &mut Vec<u8>, value: &str) {
    put_u16(buf, value.len() as u16);
    buf.extend_from_slice(value.as_bytes());
}

/// Encodes an `ADMIT` frame. All contracts are checked here, because this is
/// the only path that can produce bytes the scanner will later trust.
pub fn encode_admit(
    admit: &Admit,
    authority_epoch: u64,
    frame_lsn: u64,
) -> Result<Frame, DecodeError> {
    if admit.kind != KIND_DIRECT && admit.kind != KIND_ROOM {
        return Err(DecodeError::Field("kind"));
    }
    if admit.admission_seq <= 0 {
        return Err(DecodeError::Field("admission_seq"));
    }
    if admit.stream_seq <= 0 {
        return Err(DecodeError::Field("stream_seq"));
    }
    check_id("project_id", &admit.project_id)?;
    check_id("sender_id", &admit.sender_id)?;
    check_id("destination_id", &admit.destination_id)?;
    if !is_non_nil_uuid(&admit.client_message_id) {
        return Err(DecodeError::Field("client_message_id"));
    }
    if !is_v1_uuid(&admit.server_message_id) {
        return Err(DecodeError::Field("server_message_id"));
    }
    if created_at_ms_from_tick(admit.tick_100ns)? != admit.created_at_ms {
        return Err(DecodeError::Field("created_at_ms"));
    }
    if admit.auth_attest.len() > MAX_AUTH_ATTEST {
        return Err(DecodeError::Field("auth_attest_len"));
    }
    if admit.content.is_empty()
        || admit.content.len() > MAX_CONTENT_BYTES
        || std::str::from_utf8(&admit.content).is_err()
    {
        return Err(DecodeError::Field("content"));
    }

    let payload_len = ADMIT_FIXED
        + admit.project_id.len()
        + admit.sender_id.len()
        + admit.destination_id.len()
        + admit.auth_attest.len()
        + admit.content.len();
    if !(ADMIT_MIN..=ADMIT_MAX).contains(&payload_len) {
        return Err(DecodeError::PayloadLength {
            declared: u32::try_from(payload_len).unwrap_or(u32::MAX),
        });
    }

    let mut payload = Vec::with_capacity(payload_len);
    payload.push(1); // payload_version
    payload.push(admit.kind);
    payload.push(1); // stream_key_version
    put_u16(&mut payload, 0); // flags, reserved in ADMIT
    put_i64(&mut payload, admit.admission_seq);
    put_i64(&mut payload, admit.stream_seq);
    put_u64(&mut payload, admit.tick_100ns);
    put_id(&mut payload, &admit.project_id);
    put_id(&mut payload, &admit.sender_id);
    put_id(&mut payload, &admit.destination_id);
    payload.extend_from_slice(&admit.client_message_id);
    payload.extend_from_slice(&admit.server_message_id);
    put_i64(&mut payload, admit.created_at_ms);
    put_i64(&mut payload, admit.received_at_ms);
    payload.extend_from_slice(&admit.payload_fingerprint);
    put_u16(&mut payload, admit.auth_attest.len() as u16);
    payload.extend_from_slice(&admit.auth_attest);
    payload.push(admit.delivery_hint);
    put_u32(
        &mut payload,
        u32::try_from(admit.content.len()).map_err(|_| DecodeError::Overflow("content_len"))?,
    );
    payload.extend_from_slice(&admit.content);

    let header = FrameHeader {
        frame_version: 1,
        opcode: OPCODE_ADMIT,
        flags: 0,
        payload_len: payload_len as u32,
        authority_epoch,
        frame_lsn,
    };
    assemble(header, payload, Body::Admit(admit.clone()))
}

/// Encodes a `COMPLETE` frame with a cumulative settle mask.
pub fn encode_complete(
    complete: &Complete,
    flags: u8,
    authority_epoch: u64,
    frame_lsn: u64,
) -> Result<Frame, DecodeError> {
    if complete.admission_seq <= 0 {
        return Err(DecodeError::Field("admission_seq"));
    }
    if !is_v1_uuid(&complete.server_message_id) {
        return Err(DecodeError::Field("server_message_id"));
    }
    if flags & !COMPLETE_FLAG_MASK != 0 || !mask_is_closed(flags) {
        return Err(DecodeError::Flags(flags));
    }

    let mut payload = Vec::with_capacity(COMPLETE_PAYLOAD);
    payload.push(1);
    payload.extend_from_slice(&[0, 0, 0]);
    put_i64(&mut payload, complete.admission_seq);
    payload.extend_from_slice(&complete.server_message_id);
    payload.extend_from_slice(&complete.payload_fingerprint);

    let header = FrameHeader {
        frame_version: 1,
        opcode: OPCODE_COMPLETE,
        flags,
        payload_len: COMPLETE_PAYLOAD as u32,
        authority_epoch,
        frame_lsn,
    };
    assemble(header, payload, Body::Complete(complete.clone()))
}

fn assemble(
    header: FrameHeader,
    payload: Vec<u8>,
    body: Body,
) -> Result<Frame, DecodeError> {
    let total = FRAME_HEADER_LEN
        .checked_add(payload.len())
        .and_then(|value| value.checked_add(FRAME_TRAILER_LEN))
        .ok_or(DecodeError::Overflow("frame_len"))?;
    if total > MAX_FRAME {
        return Err(DecodeError::FrameLength {
            declared: total as u64,
            actual: total,
        });
    }

    let mut raw = Vec::with_capacity(total);
    raw.extend_from_slice(&FRAME_MAGIC);
    raw.extend_from_slice(&header.frame_version.to_le_bytes());
    raw.push(header.opcode);
    raw.push(header.flags);
    raw.extend_from_slice(&header.payload_len.to_le_bytes());
    raw.extend_from_slice(&header.authority_epoch.to_le_bytes());
    raw.extend_from_slice(&header.frame_lsn.to_le_bytes());
    let header_crc = crc32c::crc32c(&raw[..28]);
    raw.extend_from_slice(&header_crc.to_le_bytes());
    debug_assert_eq!(raw.len(), FRAME_HEADER_LEN);

    raw.extend_from_slice(&payload);
    let payload_crc = crc32c::crc32c(&payload);
    raw.extend_from_slice(&payload_crc.to_le_bytes());

    Ok(Frame { header, body, raw })
}

/// Decodes exactly one frame. Rejects trailing bytes: a caller that has a
/// larger buffer must slice it first, which is what the scanner does.
pub fn decode_frame(bytes: &[u8]) -> Result<Frame, DecodeError> {
    if bytes.len() < FRAME_HEADER_LEN {
        return Err(DecodeError::ShortHeader { len: bytes.len() });
    }
    let header = decode_header(&bytes[..FRAME_HEADER_LEN])?;
    let total = FRAME_HEADER_LEN
        .checked_add(header.payload_len as usize)
        .and_then(|value| value.checked_add(FRAME_TRAILER_LEN))
        .ok_or(DecodeError::Overflow("frame_len"))?;
    if total != bytes.len() {
        return Err(DecodeError::FrameLength {
            declared: total as u64,
            actual: bytes.len(),
        });
    }

    let payload_start = FRAME_HEADER_LEN;
    let payload_end = payload_start + header.payload_len as usize;
    let payload = &bytes[payload_start..payload_end];
    let stored_crc = u32::from_le_bytes(
        bytes[payload_end..payload_end + 4]
            .try_into()
            .expect("checked trailer length"),
    );
    let actual_crc = crc32c::crc32c(payload);
    if stored_crc != actual_crc {
        return Err(DecodeError::PayloadCrc {
            expected: stored_crc,
            actual: actual_crc,
        });
    }

    let body = match header.opcode {
        OPCODE_ADMIT => Body::Admit(decode_admit(payload)?),
        OPCODE_COMPLETE => Body::Complete(decode_complete(payload)?),
        other => return Err(DecodeError::UnsupportedOpcode(other)),
    };

    Ok(Frame {
        header,
        body,
        raw: bytes.to_vec(),
    })
}

pub fn decode_header(bytes: &[u8]) -> Result<FrameHeader, DecodeError> {
    if bytes.len() < FRAME_HEADER_LEN {
        return Err(DecodeError::ShortHeader { len: bytes.len() });
    }
    if bytes[0..4] != FRAME_MAGIC {
        return Err(DecodeError::Magic);
    }
    let frame_version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
    if frame_version != 1 {
        return Err(DecodeError::FrameVersion(frame_version));
    }
    let opcode = bytes[6];
    match opcode {
        OPCODE_ADMIT | OPCODE_COMPLETE => {}
        0x03..=0x09 => return Err(DecodeError::UnsupportedOpcode(opcode)),
        other => return Err(DecodeError::UnknownOpcode(other)),
    }
    let flags = bytes[7];
    if opcode == OPCODE_ADMIT && flags != 0 {
        return Err(DecodeError::Flags(flags));
    }
    if opcode == OPCODE_COMPLETE
        && (flags & !COMPLETE_FLAG_MASK != 0 || !mask_is_closed(flags))
    {
        return Err(DecodeError::Flags(flags));
    }
    let payload_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if payload_len as usize > MAX_FRAME_PAYLOAD {
        return Err(DecodeError::PayloadLength {
            declared: payload_len,
        });
    }
    let authority_epoch = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
    let frame_lsn = u64::from_le_bytes(bytes[20..28].try_into().unwrap());
    let stored_crc = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
    let actual_crc = crc32c::crc32c(&bytes[..28]);
    if stored_crc != actual_crc {
        return Err(DecodeError::HeaderCrc {
            expected: stored_crc,
            actual: actual_crc,
        });
    }

    Ok(FrameHeader {
        frame_version,
        opcode,
        flags,
        payload_len,
        authority_epoch,
        frame_lsn,
    })
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
        let end = self
            .offset
            .checked_add(len)
            .ok_or(DecodeError::Overflow("offset"))?;
        let slice = self
            .bytes
            .get(self.offset..end)
            .ok_or(DecodeError::Field("payload_short"))?;
        self.offset = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn i64(&mut self) -> Result<i64, DecodeError> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn id(&mut self) -> Result<String, DecodeError> {
        let len = self.u16()? as usize;
        if !(1..=MAX_ID_LEN).contains(&len) {
            return Err(DecodeError::Field("id_len"));
        }
        let bytes = self.take(len)?;
        let value = std::str::from_utf8(bytes).map_err(|_| DecodeError::Utf8)?;
        check_id("id", value)?;
        Ok(value.to_string())
    }

    fn uuid(&mut self) -> Result<[u8; 16], DecodeError> {
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(self.take(16)?);
        Ok(bytes)
    }

    fn finish(&self) -> Result<(), DecodeError> {
        if self.offset == self.bytes.len() {
            Ok(())
        } else {
            Err(DecodeError::Field("trailing_payload_bytes"))
        }
    }
}

fn decode_admit(payload: &[u8]) -> Result<Admit, DecodeError> {
    if payload.len() < ADMIT_MIN {
        return Err(DecodeError::PayloadLength {
            declared: payload.len() as u32,
        });
    }
    let mut reader = Reader::new(payload);

    if reader.u8()? != 1 {
        return Err(DecodeError::Field("payload_version"));
    }
    let kind = reader.u8()?;
    if kind != KIND_DIRECT && kind != KIND_ROOM {
        return Err(DecodeError::Field("kind"));
    }
    if reader.u8()? != 1 {
        return Err(DecodeError::Field("stream_key_version"));
    }
    if reader.u16()? != 0 {
        return Err(DecodeError::ReservedNonZero);
    }
    let admission_seq = reader.i64()?;
    if admission_seq <= 0 {
        return Err(DecodeError::Field("admission_seq"));
    }
    let stream_seq = reader.i64()?;
    if stream_seq <= 0 {
        return Err(DecodeError::Field("stream_seq"));
    }
    let tick_100ns = reader.u64()?;
    let created_at_ms = created_at_ms_from_tick(tick_100ns)?;

    let project_id = reader.id()?;
    let sender_id = reader.id()?;
    let destination_id = reader.id()?;
    let client_message_id = reader.uuid()?;
    if !is_non_nil_uuid(&client_message_id) {
        return Err(DecodeError::Field("client_message_id"));
    }
    let server_message_id = reader.uuid()?;
    if !is_v1_uuid(&server_message_id) {
        return Err(DecodeError::Field("server_message_id"));
    }
    let stored_created_at_ms = reader.i64()?;
    if stored_created_at_ms != created_at_ms {
        return Err(DecodeError::Field("created_at_ms"));
    }
    let received_at_ms = reader.i64()?;
    let mut payload_fingerprint = [0u8; 32];
    payload_fingerprint.copy_from_slice(reader.take(32)?);

    let auth_attest_len = reader.u16()? as usize;
    if auth_attest_len > MAX_AUTH_ATTEST {
        return Err(DecodeError::Field("auth_attest_len"));
    }
    let auth_attest = reader.take(auth_attest_len)?.to_vec();
    let delivery_hint = reader.u8()?;
    let content_len = reader.u32()? as usize;
    if content_len == 0 || content_len > MAX_CONTENT_BYTES {
        return Err(DecodeError::Field("content_len"));
    }
    let content = reader.take(content_len)?.to_vec();
    if std::str::from_utf8(&content).is_err() {
        return Err(DecodeError::Utf8);
    }
    reader.finish()?;

    Ok(Admit {
        kind,
        admission_seq,
        stream_seq,
        tick_100ns,
        project_id,
        sender_id,
        destination_id,
        client_message_id,
        server_message_id,
        created_at_ms,
        received_at_ms,
        payload_fingerprint,
        auth_attest,
        delivery_hint,
        content,
    })
}

fn decode_complete(payload: &[u8]) -> Result<Complete, DecodeError> {
    if payload.len() != COMPLETE_PAYLOAD {
        return Err(DecodeError::PayloadLength {
            declared: payload.len() as u32,
        });
    }
    let mut reader = Reader::new(payload);
    if reader.u8()? != 1 {
        return Err(DecodeError::Field("payload_version"));
    }
    if reader.take(3)? != [0, 0, 0] {
        return Err(DecodeError::ReservedNonZero);
    }
    let admission_seq = reader.i64()?;
    if admission_seq <= 0 {
        return Err(DecodeError::Field("admission_seq"));
    }
    let server_message_id = reader.uuid()?;
    if !is_v1_uuid(&server_message_id) {
        return Err(DecodeError::Field("server_message_id"));
    }
    let mut payload_fingerprint = [0u8; 32];
    payload_fingerprint.copy_from_slice(reader.take(32)?);
    reader.finish()?;

    Ok(Complete {
        admission_seq,
        server_message_id,
        payload_fingerprint,
    })
}

// --- Segment header ---------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentHeader {
    pub authority_id: [u8; 16],
    pub namespace: u32,
    pub writer_id: u32,
    pub authority_epoch: u64,
    pub segment_ordinal: u64,
    pub first_frame_lsn: u64,
}

impl SegmentHeader {
    pub fn encode(&self) -> [u8; SEGMENT_HEADER_LEN] {
        let mut bytes = [0u8; SEGMENT_HEADER_LEN];
        bytes[0..4].copy_from_slice(&SEGMENT_MAGIC);
        bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        bytes[6..8].copy_from_slice(&0u16.to_le_bytes());
        bytes[8..24].copy_from_slice(&self.authority_id);
        bytes[24..28].copy_from_slice(&self.namespace.to_le_bytes());
        bytes[28..32].copy_from_slice(&self.writer_id.to_le_bytes());
        bytes[32..40].copy_from_slice(&self.authority_epoch.to_le_bytes());
        bytes[40..48].copy_from_slice(&self.segment_ordinal.to_le_bytes());
        bytes[48..56].copy_from_slice(&self.first_frame_lsn.to_le_bytes());
        let crc = crc32c::crc32c(&bytes[..56]);
        bytes[56..60].copy_from_slice(&crc.to_le_bytes());
        // bytes[60..64] reserved zero
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() < SEGMENT_HEADER_LEN {
            return Err(DecodeError::Field("segment_header_short"));
        }
        if bytes[0..4] != SEGMENT_MAGIC {
            return Err(DecodeError::Magic);
        }
        if u16::from_le_bytes(bytes[4..6].try_into().unwrap()) != 1 {
            return Err(DecodeError::Field("segment_version"));
        }
        if bytes[6..8] != [0, 0] {
            return Err(DecodeError::ReservedNonZero);
        }
        let stored_crc = u32::from_le_bytes(bytes[56..60].try_into().unwrap());
        let actual_crc = crc32c::crc32c(&bytes[..56]);
        if stored_crc != actual_crc {
            return Err(DecodeError::HeaderCrc {
                expected: stored_crc,
                actual: actual_crc,
            });
        }
        if bytes[60..64] != [0, 0, 0, 0] {
            return Err(DecodeError::ReservedNonZero);
        }
        let mut authority_id = [0u8; 16];
        authority_id.copy_from_slice(&bytes[8..24]);
        Ok(SegmentHeader {
            authority_id,
            namespace: u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            writer_id: u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            authority_epoch: u64::from_le_bytes(bytes[32..40].try_into().unwrap()),
            segment_ordinal: u64::from_le_bytes(bytes[40..48].try_into().unwrap()),
            first_frame_lsn: u64::from_le_bytes(bytes[48..56].try_into().unwrap()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn golden_admit() -> Admit {
        let tick = GREGORIAN_OFFSET_100NS;
        Admit {
            kind: KIND_DIRECT,
            admission_seq: 1,
            stream_seq: 1,
            tick_100ns: tick,
            project_id: "p".into(),
            sender_id: "s".into(),
            destination_id: "d".into(),
            client_message_id: [
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
            ],
            server_message_id: [
                0x13, 0x81, 0x40, 0x00, 0x1D, 0xD2, 0x11, 0xB2, 0xB3, 0xC7, 0x02, 0x00, 0x5E,
                0x10, 0x00, 0x01,
            ],
            created_at_ms: 0,
            received_at_ms: 0,
            payload_fingerprint: [0xAA; 32],
            auth_attest: Vec::new(),
            delivery_hint: 0,
            content: b"hi".to_vec(),
        }
    }

    #[test]
    fn crc32c_matches_the_reference_vector() {
        assert_eq!(crc32c::crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn golden_admit_matches_independently_computed_bytes() {
        let frame = encode_admit(&golden_admit(), 7, 1).unwrap();
        let expected = "504f5857010001007f000000070000000000000001000000000000003283661701010100000100000000000000010000000000000000408113d21db2010100700100730100640102030405060708090a0b0c0d0e0f10138140001dd211b2b3c702005e10000100000000000000000000000000000000aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa000000020000006869ec434c56";
        assert_eq!(hex(frame.as_bytes()), expected);
        assert_eq!(frame.as_bytes().len(), 163);

        let decoded = decode_frame(frame.as_bytes()).unwrap();
        assert_eq!(decoded.body, Body::Admit(golden_admit()));
    }

    #[test]
    fn golden_complete_matches_independently_computed_bytes() {
        let complete = Complete {
            admission_seq: 1,
            server_message_id: golden_admit().server_message_id,
            payload_fingerprint: [0xAA; 32],
        };
        let frame = encode_complete(&complete, FLAG_MIRRORED, 7, 2).unwrap();
        let expected = "504f5857010002013c0000000700000000000000020000000000000050a71191010000000100000000000000138140001dd211b2b3c702005e100001aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa609b8a6c";
        assert_eq!(hex(frame.as_bytes()), expected);
        assert_eq!(frame.as_bytes().len(), COMPLETE_FRAME);
        assert_eq!(
            decode_frame(frame.as_bytes()).unwrap().body,
            Body::Complete(complete)
        );
    }

    #[test]
    fn roundtrip_max_size_admit() {
        let mut admit = golden_admit();
        admit.project_id = "p".repeat(128);
        admit.sender_id = "s".repeat(128);
        admit.destination_id = "d".repeat(128);
        admit.auth_attest = vec![0xAB; MAX_AUTH_ATTEST];
        admit.content = vec![b'x'; MAX_CONTENT_BYTES];
        admit.payload_fingerprint = payload_fingerprint(
            &admit.project_id,
            &admit.sender_id,
            admit.kind,
            &admit.destination_id,
            &admit.client_message_id,
            &admit.content,
        );
        let frame = encode_admit(&admit, 42, 9).unwrap();
        assert_eq!(frame.header.payload_len as usize, ADMIT_MAX);
        assert_eq!(frame.as_bytes().len(), MAX_FRAME);
        assert_eq!(decode_frame(frame.as_bytes()).unwrap().body, Body::Admit(admit));
    }

    #[test]
    fn decode_rejects_decisions_that_must_fail_closed() {
        let frame = encode_admit(&golden_admit(), 7, 1).unwrap();
        let good = frame.as_bytes().to_vec();

        for index in [0usize, 4, 6, 28] {
            let mut bad = good.clone();
            bad[index] ^= 0xFF;
            assert!(decode_frame(&bad).is_err(), "byte {index} must not decode");
        }

        // Payload CRC, length, reserved version and truncation.
        let mut bad = good.clone();
        *bad.last_mut().unwrap() ^= 0xFF;
        assert!(matches!(
            decode_frame(&bad),
            Err(DecodeError::PayloadCrc { .. })
        ));
        assert!(decode_frame(&good[..good.len() - 1]).is_err());
        assert!(decode_frame(&[]).is_err());

        let complete = encode_complete(
            &Complete {
                admission_seq: 1,
                server_message_id: golden_admit().server_message_id,
                payload_fingerprint: [0; 32],
            },
            FLAG_MIRRORED,
            7,
            2,
        )
        .unwrap();
        let mut bad = complete.as_bytes().to_vec();
        bad[7] = FLAG_PUBLISHED; // not cumulative
        let crc = crc32c::crc32c(&bad[..28]);
        bad[28..32].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(decode_frame(&bad), Err(DecodeError::Flags(_))));
    }

    #[test]
    fn encode_rejects_invalid_fields() {
        let mut admit = golden_admit();
        admit.project_id = "bad|id".to_string();
        // '|' is graphic, so the codec accepts it: the delimiter defect is in
        // the id derivation, not in the byte alphabet.
        assert!(encode_admit(&admit, 7, 1).is_ok());

        admit.project_id = "bad id".to_string();
        assert!(encode_admit(&admit, 7, 1).is_err());

        let mut admit = golden_admit();
        admit.content = b"\xff".to_vec();
        assert!(encode_admit(&admit, 7, 1).is_err());

        let mut admit = golden_admit();
        admit.created_at_ms = 1;
        assert!(encode_admit(&admit, 7, 1).is_err());

        let mut admit = golden_admit();
        admit.server_message_id = [0; 16];
        assert!(encode_admit(&admit, 7, 1).is_err());
    }

    #[test]
    fn segment_header_roundtrips_and_checks_crc() {
        let header = SegmentHeader {
            authority_id: [7; 16],
            namespace: 3,
            writer_id: 1,
            authority_epoch: 99,
            segment_ordinal: 0,
            first_frame_lsn: 1,
        };
        let bytes = header.encode();
        assert_eq!(bytes.len(), SEGMENT_HEADER_LEN);
        assert_eq!(SegmentHeader::decode(&bytes).unwrap(), header);
        let mut bad = bytes;
        bad[10] ^= 0xFF;
        assert!(SegmentHeader::decode(&bad).is_err());
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}
