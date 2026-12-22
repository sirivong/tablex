//! Record batches: reading what a fetch returns (decompressing, dropping control records and the
//! part of a batch that is before the offset asked for), writing the one record a produce sends,
//! how a key or a value is shown, and the consumer protocol's assignment bytes of a group member.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use bytes::{Buf, Bytes, BytesMut};
use engine_driver_kit::BackendError;
use kafka_protocol::records::{
    Compression, Record, RecordBatchDecoder, RecordBatchEncoder, RecordEncodeOptions, TimestampType, NO_TIMESTAMP,
};
use std::borrow::Cow;
use std::collections::HashSet;
use std::io::Read;

/// A cell shows at most this many bytes of a key or a value.
pub(crate) const CELL_LIMIT: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Message {
    pub partition: i32,
    pub offset: i64,
    /// Milliseconds since the epoch.
    pub timestamp: i64,
    pub key: Option<Bytes>,
    pub value: Option<Bytes>,
    pub headers: Vec<(String, Option<Bytes>)>,
}

#[derive(Debug)]
pub(crate) struct Decoded {
    pub messages: Vec<Message>,
    /// The offset after the last complete batch (control batches included), if there was one.
    pub next: Option<i64>,
}

fn protocol(message: impl std::fmt::Display) -> BackendError {
    BackendError::with_code("connect.protocol", format!("cannot read the records: {message}"))
}

/// The most memory the records of one fetch reply may take once decompressed: their bytes and a struct for each record and header.
/// A batch is a few megabytes at most (the fetch asks for `FETCH_BYTES`), so what is far past that is a bomb, not a topic.
pub(crate) const MAX_DECOMPRESSED: usize = 64 * 1024 * 1024;

/// The fewest bytes a record takes: its length, attributes, timestamp delta, offset delta, key length, value length and header count,
/// one byte each. A batch that says it holds more records than its bytes could is refused before anything is allocated for them.
const MIN_RECORD_BYTES: usize = 7;

/// The bytes of a batch header (`base offset` to `record count`) that come before the records.
const BATCH_HEADER: usize = 61;

/// A batch that does not fit what is left of the budget of a reply.
#[derive(Debug)]
struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a batch holds more than {MAX_DECOMPRESSED} bytes of records once decompressed and unpacked")
    }
}

impl std::error::Error for TooLarge {}

fn too_large() -> anyhow::Error {
    anyhow::Error::new(TooLarge)
}

/// Reads `reader` to its end, failing when it holds more than `limit` bytes.
fn read_bounded(reader: impl Read, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut out)?;
    if out.len() > limit {
        return Err(too_large());
    }
    Ok(out)
}

/// Kafka's snappy: the xerial framing of the Java client (a 16-byte header, then blocks of a 4-byte length and raw snappy) or plain raw
/// snappy. Each block says how large it is before it is decompressed, and is refused when that takes the output past `limit`.
fn snappy(data: &[u8], limit: usize) -> anyhow::Result<Vec<u8>> {
    const XERIAL: &[u8] = b"\x82SNAPPY\0";
    let mut decoder = snap::raw::Decoder::new();
    let mut out = Vec::new();
    let mut block = |raw: &[u8], out: &mut Vec<u8>| -> anyhow::Result<()> {
        let size = snap::raw::decompress_len(raw)?;
        if out.len().saturating_add(size) > limit {
            return Err(too_large());
        }
        let start = out.len();
        out.resize(start + size, 0);
        decoder.decompress(raw, &mut out[start..])?;
        Ok(())
    };
    if data.starts_with(XERIAL) && data.len() >= 16 {
        let mut rest = &data[16..];
        while !rest.is_empty() {
            let length = rest.get(..4).map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize);
            let Some(length) = length.filter(|length| *length <= rest.len() - 4) else {
                anyhow::bail!("a snappy block is cut");
            };
            block(&rest[4..4 + length], &mut out)?;
            rest = &rest[4 + length..];
        }
    } else {
        block(data, &mut out)?;
    }
    Ok(out)
}

/// The records of a batch as bytes, decompressed (at most `limit`). Pure Rust for every codec: gzip, snappy, LZ4 (frame format) and
/// Zstandard.
fn decompress(data: &[u8], compression: Compression, limit: usize) -> anyhow::Result<Vec<u8>> {
    match compression {
        Compression::None if data.len() > limit => Err(too_large()),
        Compression::None => Ok(data.to_vec()),
        Compression::Gzip => read_bounded(flate2::read::GzDecoder::new(data), limit),
        Compression::Snappy => snappy(data, limit),
        Compression::Lz4 => read_bounded(lz4_flex::frame::FrameDecoder::new(data), limit),
        Compression::Zstd => read_bounded(ruzstd::decoding::StreamingDecoder::new(data).map_err(|error| anyhow::anyhow!("{error}"))?, limit),
    }
}

/// What a record and a header cost beyond their bytes: the codec's struct and the message it becomes.
const RECORD_COST: usize = std::mem::size_of::<Record>() + std::mem::size_of::<Message>();
const HEADER_COST: usize = std::mem::size_of::<(Bytes, Option<Bytes>)>() + std::mem::size_of::<(String, Option<Bytes>)>();

/// A zigzag varint of a record.
fn varint(data: &mut &[u8]) -> Option<i64> {
    let mut value = 0u64;
    for shift in 0..10 {
        let (&byte, rest) = data.split_first()?;
        *data = rest;
        value |= u64::from(byte & 0x7f) << (7 * shift);
        if byte < 0x80 {
            return Some((value >> 1) as i64 ^ -((value & 1) as i64));
        }
    }
    None
}

/// The header count of one record (after its length): attributes, timestamp delta, offset delta, key and value come first.
fn header_count(mut record: &[u8]) -> Option<usize> {
    record = record.get(1..)?;
    varint(&mut record)?;
    varint(&mut record)?;
    for _ in 0..2 {
        let length = usize::try_from(varint(&mut record)?.max(0)).ok()?;
        record = record.get(length..)?;
    }
    // A header is at least two bytes: a larger claim is one the codec refuses.
    Some(usize::try_from(varint(&mut record)?).ok()?.min(record.len() / 2))
}

/// The memory `count` records of `data` take beyond their bytes. Stops where the bytes make no sense: the codec then says why.
fn unpacked_cost(mut data: &[u8], count: usize) -> usize {
    let mut cost = 0usize;
    for _ in 0..count {
        let Some(length) = varint(&mut data).and_then(|length| usize::try_from(length).ok()) else { break };
        let Some((record, rest)) = data.split_at_checked(length) else { break };
        data = rest;
        cost = cost.saturating_add(RECORD_COST).saturating_add(header_count(record).unwrap_or(0).saturating_mul(HEADER_COST));
    }
    cost
}

/// The messages of `raw` (the `records` of a fetch reply, whole batches and maybe a cut one at the end) at `from` or after.
/// A batch is trusted for nothing: its size once decompressed and the number of records it claims are checked against its bytes
/// before records are read, and the timestamps of a batch the broker stamped (log append time) are the batch's own.
pub(crate) fn decode(raw: Bytes, partition: i32, from: i64) -> Result<Decoded, BackendError> {
    let mut messages = Vec::new();
    let mut next = None;
    let mut rest = raw;
    let budget = std::cell::Cell::new(MAX_DECOMPRESSED);
    // `base offset` (8), `batch length` (4), then that many bytes.
    while rest.len() >= 12 {
        // The magic byte is at the same place in every format. The old message sets are not read; said here, as one of them can be
        // shorter than a batch header and would look like a cut batch, which is an empty topic.
        if let Some(magic @ 0..=1) = rest.get(16) {
            return Err(BackendError::with_code(
                "kafka.unsupported",
                format!("the partition holds messages in the format of Kafka before 0.11 (magic {magic}), which tablex does not read: start at a newer one with FROM OFFSET or FROM TIMESTAMP"),
            ));
        }
        let length = i32::from_be_bytes([rest[8], rest[9], rest[10], rest[11]]);
        let total = usize::try_from(length).ok().and_then(|length| length.checked_add(12));
        let Some(total) = total.filter(|total| *total <= rest.len() && *total >= BATCH_HEADER) else {
            // The broker cuts the reply where its size limit is: the last batch may be partial.
            break;
        };
        let mut batch = rest.split_to(total);
        let base = i64::from_be_bytes(batch[0..8].try_into().expect("8 bytes"));
        let last_delta = i32::from_be_bytes(batch[23..27].try_into().expect("4 bytes"));
        let batch_next = base.checked_add(i64::from(last_delta)).and_then(|last| last.checked_add(1)).ok_or_else(|| protocol("a batch ends past the largest offset"))?;
        let attributes = i16::from_be_bytes([batch[21], batch[22]]);
        let log_append_time = (attributes & 0b1000) != 0;
        let max_timestamp = i64::from_be_bytes(batch[35..43].try_into().expect("8 bytes"));
        let count = i32::from_be_bytes(batch[57..61].try_into().expect("4 bytes"));
        let count = usize::try_from(count).map_err(|_| protocol("a batch has a negative number of records"))?;
        let unpack = |data: &mut Bytes, compression: Compression| -> anyhow::Result<Bytes> {
            let bytes = decompress(data.as_ref(), compression, budget.get())?;
            if count > bytes.len() / MIN_RECORD_BYTES {
                anyhow::bail!("a batch claims {count} records in {} bytes", bytes.len());
            }
            // Small records take many times their bytes once they are structs: that counts too.
            let cost = bytes.len().saturating_add(unpacked_cost(&bytes, count));
            budget.set(budget.get().checked_sub(cost).ok_or_else(too_large)?);
            Ok(Bytes::from(bytes))
        };
        let set = match RecordBatchDecoder::decode_with_custom_compression(&mut batch, Some(unpack)) {
            Ok(set) => set,
            // The reply holds more than it may inflate to: what was read stays, and the next fetch starts at this batch, which then has
            // the whole budget to itself (it fails only if it alone is too large).
            Err(error) if error.downcast_ref::<TooLarge>().is_some() && next.is_some() => {
                next = Some(base);
                break;
            }
            Err(error) => return Err(protocol(error)),
        };
        next = Some(batch_next);
        for record in set.records {
            if record.control || record.offset < from {
                continue;
            }
            messages.push(Message {
                partition,
                offset: record.offset,
                timestamp: if log_append_time { max_timestamp } else { record.timestamp },
                key: record.key,
                value: record.value,
                // Every header, in order; a name that is not UTF-8 is shown as best it can be.
                headers: record.headers.into_iter().map(|(name, value)| (String::from_utf8_lossy(&name).into_owned(), value)).collect(),
            });
        }
    }
    Ok(Decoded { messages, next })
}

/// One record as a batch of version 2, uncompressed, for a produce request.
pub(crate) fn encode(
    key: Option<Bytes>,
    value: Option<Bytes>,
    headers: &[(String, Bytes)],
    timestamp: i64,
) -> Result<Bytes, BackendError> {
    let record = Record {
        transactional: false,
        control: false,
        partition_leader_epoch: -1,
        producer_id: -1,
        producer_epoch: -1,
        timestamp_type: TimestampType::Creation,
        offset: 0,
        sequence: -1,
        timestamp: if timestamp < 0 { NO_TIMESTAMP } else { timestamp },
        key,
        value,
        headers: headers.iter().map(|(name, value)| (Bytes::from(name.clone()), Some(value.clone()))).collect(),
        delete_horizon: false,
    };
    let mut buffer = BytesMut::new();
    RecordBatchEncoder::encode(
        &mut buffer,
        [&record],
        &RecordEncodeOptions { version: 2, compression: Compression::None },
    )
    .map_err(|error| BackendError::with_code("kafka.encode", format!("cannot encode the record: {error}")))?;
    Ok(buffer.freeze())
}

/// The partition Kafka's own client picks for a key: murmur2 of the key, modulo the partitions.
pub(crate) fn partition_of_key(key: &[u8], partitions: usize) -> usize {
    ((murmur2(key) & 0x7fff_ffff) as usize) % partitions.max(1)
}

fn murmur2(data: &[u8]) -> u32 {
    const SEED: u32 = 0x9747_b28c;
    const M: u32 = 0x5bd1_e995;
    let mut h = SEED ^ data.len() as u32;
    let whole = data.len() / 4 * 4;
    for chunk in data[..whole].chunks(4) {
        let mut k = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        k = k.wrapping_mul(M);
        k ^= k >> 24;
        k = k.wrapping_mul(M);
        h = h.wrapping_mul(M);
        h ^= k;
    }
    let tail = &data[whole..];
    if !tail.is_empty() {
        if tail.len() >= 3 {
            h ^= u32::from(tail[2]) << 16;
        }
        if tail.len() >= 2 {
            h ^= u32::from(tail[1]) << 8;
        }
        h ^= u32::from(tail[0]);
        h = h.wrapping_mul(M);
    }
    h ^= h >> 13;
    h = h.wrapping_mul(M);
    h ^= h >> 15;
    h
}

/// What a key or value is, for its cell and the detail panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    Json,
    Text,
    Base64,
}

impl Shape {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Text => "text",
            Self::Base64 => "base64",
        }
    }
}

/// The text of the first [`CELL_LIMIT`] bytes of a key or a value, and whether they are bytes that are no text (base64).
pub(crate) fn text(bytes: &[u8]) -> (Cow<'_, str>, bool) {
    let cut = bytes.len() > CELL_LIMIT;
    let slice = &bytes[..bytes.len().min(CELL_LIMIT)];
    match std::str::from_utf8(slice) {
        Ok(text) => (Cow::Borrowed(text), false),
        // A cut inside a multi-byte character is still text.
        Err(error) if cut && error.error_len().is_none() => (String::from_utf8_lossy(&slice[..error.valid_up_to()]), false),
        Err(_) => (Cow::Owned(B64.encode(slice)), true),
    }
}

/// The text of `bytes` and what it is: JSON when it is an object or an array that parses, text
/// when it is UTF-8, base64 otherwise. The text of a value over [`CELL_LIMIT`] ends in a note.
pub(crate) fn show(bytes: &[u8]) -> (String, Shape) {
    let cut = bytes.len() > CELL_LIMIT;
    let (text, binary) = text(bytes);
    let shape = if binary {
        Shape::Base64
    } else if !cut && matches!(text.trim_start().as_bytes().first(), Some(b'{' | b'[')) && serde_json::from_str::<serde::de::IgnoredAny>(&text).is_ok() {
        Shape::Json
    } else {
        Shape::Text
    };
    let mut text = text.into_owned();
    if cut {
        text.push_str(&format!("… ({} bytes, cut at {CELL_LIMIT})", bytes.len()));
    }
    (text, shape)
}

/// The full value as pretty JSON, when it is JSON; the detail panel shows it.
pub(crate) fn pretty(bytes: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    matches!(value, serde_json::Value::Object(_) | serde_json::Value::Array(_))
        .then(|| serde_json::to_string_pretty(&value).ok())
        .flatten()
}

/// The headers as one JSON text: `{"name":"value"}`, or `[["name","value"],…]` when a name repeats, which an object cannot hold
/// (a binary value is base64).
pub(crate) fn headers_text(headers: &[(String, Option<Bytes>)]) -> Option<String> {
    if headers.is_empty() {
        return None;
    }
    let mut names = HashSet::with_capacity(headers.len());
    let pairs = headers.iter().any(|(name, _)| !names.insert(name.as_str()));
    let (open, close) = if pairs { ('[', ']') } else { ('{', '}') };
    let mut text = String::from(open);
    for (index, (name, value)) in headers.iter().enumerate() {
        if index > 0 {
            text.push(',');
        }
        if pairs {
            text.push('[');
        }
        text.push_str(&serde_json::to_string(name).unwrap_or_default());
        text.push(if pairs { ',' } else { ':' });
        match value {
            None => text.push_str("null"),
            Some(value) => {
                let (shown, _) = show(value);
                text.push_str(&serde_json::to_string(&shown).unwrap_or_default());
            }
        }
        if pairs {
            text.push(']');
        }
    }
    text.push(close);
    Some(text)
}

/// `(topic, partitions)` of a consumer group member's assignment (the consumer protocol: version
/// i16, then topics of name string and i32 partitions, then user data). Anything else is empty.
pub(crate) fn assignment(bytes: &Bytes) -> Vec<(String, Vec<i32>)> {
    let mut data = bytes.clone();
    let read = |data: &mut Bytes| -> Option<Vec<(String, Vec<i32>)>> {
        if data.remaining() < 6 {
            return None;
        }
        let _version = data.get_i16();
        let count = usize::try_from(data.get_i32()).ok()?;
        let mut topics = Vec::new();
        for _ in 0..count.min(10_000) {
            if data.remaining() < 2 {
                return None;
            }
            let length = usize::try_from(data.get_i16()).ok()?;
            if data.remaining() < length + 4 {
                return None;
            }
            let name = String::from_utf8_lossy(&data.split_to(length)).into_owned();
            let partitions = usize::try_from(data.get_i32()).ok()?;
            if data.remaining() < partitions.checked_mul(4)? {
                return None;
            }
            topics.push((name, (0..partitions).map(|_| data.get_i32()).collect()));
        }
        Some(topics)
    };
    read(&mut data).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn murmur2_matches_the_java_client() {
        // Values of Kafka's own `UtilsTest.testMurmur2`.
        assert_eq!(murmur2(b"21") as i32, -973932308);
        assert_eq!(murmur2(b"foobar") as i32, -790332482);
        assert_eq!(murmur2(b"a-little-bit-long-string") as i32, -985981536);
        assert_eq!(murmur2(b"a-little-bit-longer-string") as i32, -1486304829);
        assert_eq!(murmur2(b"lkjh234lh9fiuh90y23oiuhsafujhadof229phr9h19h89h8") as i32, -58897971);
        assert_eq!(murmur2(b"abc") as i32, 479470107);
        assert!(partition_of_key(b"21", 6) < 6);
        assert_eq!(partition_of_key(b"anything", 1), 0);
    }

    #[test]
    fn a_produced_record_reads_back_with_its_key_value_and_headers() {
        let batch = encode(
            Some(Bytes::from_static(b"k")),
            Some(Bytes::from_static(b"{\"a\":1}")),
            &[("trace".to_owned(), Bytes::from_static(b"abc"))],
            1_700_000_000_123,
        )
        .unwrap();
        // The broker numbers the batch: here it starts at offset 7.
        let mut raw = BytesMut::from(&batch[..]);
        raw[0..8].copy_from_slice(&7i64.to_be_bytes());
        // A batch the reply cut in the middle is ignored.
        let mut cut = raw.to_vec();
        cut.extend_from_slice(&raw[..40]);
        let decoded = decode(Bytes::from(cut), 2, 0).unwrap();
        assert_eq!(decoded.next, Some(8));
        let [message] = decoded.messages.as_slice() else { panic!("{:?}", decoded.messages) };
        assert_eq!((message.partition, message.offset, message.timestamp), (2, 7, 1_700_000_000_123));
        assert_eq!(message.key.as_deref(), Some(&b"k"[..]));
        assert_eq!(message.value.as_deref(), Some(&b"{\"a\":1}"[..]));
        assert_eq!(headers_text(&message.headers).as_deref(), Some(r#"{"trace":"abc"}"#));
        // A fetch from the middle of a batch returns the whole batch: what is before is dropped.
        assert!(decode(Bytes::from(raw.to_vec()), 2, 8).unwrap().messages.is_empty());
    }

    #[test]
    fn repeated_and_binary_header_names_are_kept_in_order_both_ways() {
        let headers = [("a".to_owned(), Bytes::from_static(b"1")), ("b".to_owned(), Bytes::from_static(b"2")), ("a".to_owned(), Bytes::from_static(b"3"))];
        let batch = encode(None, None, &headers, 1).unwrap();
        let read = decode(batch.clone(), 0, 0).unwrap().messages.remove(0).headers;
        let expect: Vec<(String, Option<Bytes>)> = headers.iter().map(|(name, value)| (name.clone(), Some(value.clone()))).collect();
        assert_eq!(read, expect);
        assert_eq!(headers_text(&read).as_deref(), Some(r#"[["a","1"],["b","2"],["a","3"]]"#));
        // A header name a producer wrote as raw bytes does not fail the batch.
        let mut raw = BytesMut::from(&batch[..]);
        let at = raw.windows(2).position(|pair| pair == [2, b'b']).expect("the name `b`") + 1;
        raw[at] = 0xff;
        seal(&mut raw);
        let read = decode(raw.freeze(), 0, 0).unwrap().messages.remove(0).headers;
        assert_eq!(read.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["a", "\u{fffd}", "a"]);
    }

    #[test]
    fn values_are_json_text_or_base64() {
        assert_eq!(show(br#"{"a": [1, 2]}"#), (r#"{"a": [1, 2]}"#.to_owned(), Shape::Json));
        assert_eq!(show(b"[1,2"), ("[1,2".to_owned(), Shape::Text));
        assert_eq!(show(b"42"), ("42".to_owned(), Shape::Text));
        assert_eq!(show("héllo".as_bytes()), ("héllo".to_owned(), Shape::Text));
        assert_eq!(show(&[0xff, 0xfe, 0x00]), ("//4A".to_owned(), Shape::Base64));
        let big = vec![b'x'; CELL_LIMIT + 10];
        let (text, shape) = show(&big);
        assert_eq!(shape, Shape::Text);
        assert!(text.ends_with(&format!("({} bytes, cut at {CELL_LIMIT})", CELL_LIMIT + 10)));
        assert_eq!(pretty(br#"{"a":1}"#).as_deref(), Some("{\n  \"a\": 1\n}"));
        assert_eq!(pretty(b"12"), None);
        assert_eq!(pretty(b"plain"), None);
    }

    #[test]
    fn headers_are_one_json_object_or_pairs_when_a_name_repeats_with_binary_values_in_base64() {
        assert_eq!(headers_text(&[]), None);
        let (quoted, binary) = (Some(Bytes::from_static(b"x\"y")), Some(Bytes::from_static(&[0xff])));
        let text = headers_text(&[("a".into(), quoted.clone()), ("bin".into(), binary.clone())]).unwrap();
        assert_eq!(text, r#"{"a":"x\"y","bin":"/w=="}"#);
        let text = headers_text(&[("a".into(), quoted), ("a".into(), None), ("bin".into(), binary)]).unwrap();
        assert_eq!(text, r#"[["a","x\"y"],["a",null],["bin","/w=="]]"#);
    }

    #[test]
    fn the_assignment_of_a_member_lists_its_partitions() {
        let mut bytes = BytesMut::new();
        bytes.extend_from_slice(&1i16.to_be_bytes());
        bytes.extend_from_slice(&2i32.to_be_bytes());
        for (name, partitions) in [("orders", vec![0i32, 2]), ("t", vec![1i32])] {
            bytes.extend_from_slice(&(name.len() as i16).to_be_bytes());
            bytes.extend_from_slice(name.as_bytes());
            bytes.extend_from_slice(&(partitions.len() as i32).to_be_bytes());
            for partition in partitions {
                bytes.extend_from_slice(&partition.to_be_bytes());
            }
        }
        bytes.extend_from_slice(&(-1i32).to_be_bytes());
        assert_eq!(
            assignment(&bytes.freeze()),
            [("orders".to_owned(), vec![0, 2]), ("t".to_owned(), vec![1])]
        );
        assert!(assignment(&Bytes::new()).is_empty());
        assert!(assignment(&Bytes::from_static(&[0, 1, 0, 0, 0, 5])).is_empty());
    }

    /// `n` records `v0`, `v1`, ... in one uncompressed batch of version 2 starting at offset 0, as a producer writes it.
    fn plain_batch(n: usize, control: bool) -> Bytes {
        let records: Vec<Record> = (0..n)
            .map(|i| Record {
                transactional: false,
                control,
                partition_leader_epoch: -1,
                producer_id: -1,
                producer_epoch: -1,
                timestamp_type: TimestampType::Creation,
                offset: i as i64,
                // One batch: the encoder starts another where offset minus sequence changes.
                sequence: i as i32,
                timestamp: 1_700_000_000_000 + i as i64,
                key: Some(Bytes::from(format!("k{i}"))),
                value: Some(Bytes::from(format!("v{i}"))),
                headers: Default::default(),
                delete_horizon: false,
            })
            .collect();
        let mut buffer = BytesMut::new();
        RecordBatchEncoder::encode(&mut buffer, records.iter(), &RecordEncodeOptions { version: 2, compression: Compression::None }).unwrap();
        buffer.freeze()
    }

    /// `plain` with its records replaced by `payload` (compressed as `compression` says), the number of records it claims, and the
    /// length and checksum fixed up, as a broker would send it.
    fn rebatch(plain: &Bytes, compression: Compression, payload: &[u8], count: Option<i32>) -> BytesMut {
        let mut batch = BytesMut::from(&plain[..BATCH_HEADER]);
        batch.extend_from_slice(payload);
        let code = match compression {
            Compression::None => 0,
            Compression::Gzip => 1,
            Compression::Snappy => 2,
            Compression::Lz4 => 3,
            Compression::Zstd => 4,
        };
        let attributes = i16::from_be_bytes([batch[21], batch[22]]) | code;
        batch[21..23].copy_from_slice(&attributes.to_be_bytes());
        if let Some(count) = count {
            batch[57..61].copy_from_slice(&count.to_be_bytes());
        }
        seal(&mut batch);
        batch
    }

    /// The length and the checksum of a batch whose bytes were changed.
    fn seal(batch: &mut BytesMut) {
        let length = (batch.len() - 12) as i32;
        batch[8..12].copy_from_slice(&length.to_be_bytes());
        let crc = crc32c::crc32c(&batch[21..]);
        batch[17..21].copy_from_slice(&crc.to_be_bytes());
    }

    fn values(decoded: &Decoded) -> Vec<String> {
        decoded.messages.iter().map(|message| String::from_utf8(message.value.clone().unwrap().to_vec()).unwrap()).collect()
    }

    fn lz4(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = lz4_flex::frame::FrameEncoder::new(Vec::new());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn zstd(data: &[u8]) -> Vec<u8> {
        ruzstd::encoding::compress_to_vec(data, ruzstd::encoding::CompressionLevel::Fastest)
    }

    /// The Java client's snappy: a 16-byte header, then blocks of a 4-byte length and raw snappy.
    fn xerial(data: &[u8]) -> Vec<u8> {
        let mut out = b"\x82SNAPPY\0\0\0\0\x01\0\0\0\x01".to_vec();
        for chunk in data.chunks(32 * 1024) {
            let block = snap::raw::Encoder::new().compress_vec(chunk).unwrap();
            out.extend_from_slice(&(block.len() as u32).to_be_bytes());
            out.extend_from_slice(&block);
        }
        out
    }

    #[test]
    fn every_codec_is_read_without_a_broker() {
        let plain = plain_batch(5, false);
        let records = &plain[BATCH_HEADER..];
        let expect = ["v0", "v1", "v2", "v3", "v4"];
        let raw_snappy = snap::raw::Encoder::new().compress_vec(records).unwrap();
        for (name, compression, payload) in [
            ("none", Compression::None, records.to_vec()),
            ("gzip", Compression::Gzip, gzip(records)),
            ("snappy raw", Compression::Snappy, raw_snappy),
            ("snappy xerial", Compression::Snappy, xerial(records)),
            ("lz4", Compression::Lz4, lz4(records)),
            ("zstd", Compression::Zstd, zstd(records)),
        ] {
            let batch = rebatch(&plain, compression, &payload, None).freeze();
            let decoded = decode(batch, 3, 0).unwrap_or_else(|error| panic!("{name}: {}", error.message));
            assert_eq!(values(&decoded), expect, "{name}");
            assert_eq!(decoded.next, Some(5), "{name}");
            assert!(decoded.messages.iter().all(|message| message.partition == 3), "{name}");
        }
        // A batch is read in front of a second one, and a cut one at the end is left.
        let mut two = rebatch(&plain, Compression::Lz4, &lz4(records), None);
        two.extend_from_slice(&rebatch(&plain, Compression::Zstd, &zstd(records), None));
        two.extend_from_slice(&plain[..40]);
        assert_eq!(decode(two.freeze(), 0, 0).unwrap().messages.len(), 10);
    }

    #[test]
    fn a_batch_that_inflates_past_the_limit_is_refused_by_every_codec() {
        // Each codec, a small limit: the bytes it holds are counted as they come out, never allocated first.
        let zeros = vec![0u8; 100_000];
        for (name, compression, payload) in [
            ("gzip", Compression::Gzip, gzip(&zeros)),
            ("snappy raw", Compression::Snappy, snap::raw::Encoder::new().compress_vec(&zeros).unwrap()),
            ("snappy xerial", Compression::Snappy, xerial(&zeros)),
            ("lz4", Compression::Lz4, lz4(&zeros)),
            ("zstd", Compression::Zstd, zstd(&zeros)),
            ("none", Compression::None, zeros.clone()),
        ] {
            assert_eq!(decompress(&payload, compression, 100_000).unwrap().len(), 100_000, "{name} fits exactly");
            let error = decompress(&payload, compression, 99_999).unwrap_err().to_string();
            assert!(error.contains("decompressed"), "{name}: {error}");
        }
        // A snappy block that says it is larger than the limit is refused from its length, before it is decompressed.
        let mut lie = vec![0xff, 0xff, 0xff, 0xff, 0x0f];
        lie.extend_from_slice(&[0; 4]);
        assert!(decompress(&lie, Compression::Snappy, 1000).is_err());
        // A batch of the real size: 70 MiB of zeros in a few KiB of LZ4 is a bomb for the 64 MiB a fetch may inflate to.
        let plain = plain_batch(1, false);
        let bomb = rebatch(&plain, Compression::Lz4, &lz4(&vec![0u8; 70 * 1024 * 1024]), Some(1)).freeze();
        assert!(bomb.len() < 1024 * 1024);
        let error = decode(bomb, 0, 0).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("connect.protocol"));
        assert!(error.message.contains("decompressed"), "{}", error.message);
    }

    /// The batches of a highly compressible fetch: each is one message, inflates to `size` bytes, and starts at its own offset.
    fn inflating_batches(count: usize, size: usize) -> Vec<BytesMut> {
        let plain = plain_batch(1, false);
        let mut padded = plain[BATCH_HEADER..].to_vec();
        padded.resize(size, 0);
        let payload = lz4(&padded);
        (0..count)
            .map(|index| {
                let mut batch = rebatch(&plain, Compression::Lz4, &payload, None);
                batch[0..8].copy_from_slice(&(index as i64).to_be_bytes());
                batch
            })
            .collect()
    }

    #[test]
    fn a_reply_that_inflates_past_the_budget_gives_what_fits_and_the_next_fetch_goes_on_from_there() {
        // Four batches of 30 MiB inflated: two fit the 64 MiB of a reply, the third does not.
        let batches = inflating_batches(4, 30 * 1024 * 1024);
        assert!(batches.iter().all(|batch| batch.len() < 200 * 1024), "a few KiB each: the bomb is the ratio");
        let reply = |from: usize| {
            let mut bytes = BytesMut::new();
            for batch in &batches[from..] {
                bytes.extend_from_slice(batch);
            }
            bytes.freeze()
        };
        let first = decode(reply(0), 0, 0).unwrap();
        assert_eq!(first.messages.iter().map(|message| message.offset).collect::<Vec<_>>(), [0, 1]);
        assert_eq!(first.next, Some(2), "the next fetch starts at the batch that did not fit");
        // Starting there the next fetch has the whole budget: two more, and the position is the end.
        let second = decode(reply(2), 0, 2).unwrap();
        assert_eq!(second.messages.iter().map(|message| message.offset).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(second.next, Some(4));
        // Reading a topic this way (as the fetch loop does) reaches the end: every message once, in order.
        let (mut position, mut seen) = (0, Vec::new());
        while position < 4 {
            let decoded = decode(reply(position as usize), 0, position).unwrap();
            assert!(decoded.next.unwrap() > position, "every fetch moves on");
            seen.extend(decoded.messages.iter().map(|message| message.offset));
            position = decoded.next.unwrap();
        }
        assert_eq!(seen, [0, 1, 2, 3]);
    }

    #[test]
    fn a_batch_that_alone_is_over_the_budget_is_an_error_even_after_others_were_read() {
        let mut batches = inflating_batches(1, 10 * 1024 * 1024);
        batches.extend(inflating_batches(2, 70 * 1024 * 1024).into_iter().skip(1));
        // The first fits; the second is over the whole budget on its own: it stops there, and fetched alone it fails.
        let mut reply = BytesMut::new();
        reply.extend_from_slice(&batches[0]);
        reply.extend_from_slice(&batches[1]);
        let decoded = decode(reply.freeze(), 0, 0).unwrap();
        assert_eq!((decoded.messages.len(), decoded.next), (1, Some(1)));
        let error = decode(BytesMut::from(&batches[1][..]).freeze(), 0, 1).unwrap_err();
        assert!(error.message.contains("decompressed"), "{}", error.message);
    }

    #[test]
    fn a_batch_cannot_claim_more_records_than_its_bytes_hold() {
        let plain = plain_batch(3, false);
        let records = plain[BATCH_HEADER..].to_vec();
        for count in [i32::MAX, 1_000_000_000, (records.len() / MIN_RECORD_BYTES + 1) as i32] {
            let error = decode(rebatch(&plain, Compression::None, &records, Some(count)).freeze(), 0, 0).unwrap_err();
            assert!(error.message.contains("claims"), "{count}: {}", error.message);
            let error = decode(rebatch(&plain, Compression::Zstd, &zstd(&records), Some(count)).freeze(), 0, 0).unwrap_err();
            assert!(error.message.contains("claims"), "{count}: {}", error.message);
        }
        let error = decode(rebatch(&plain, Compression::None, &records, Some(-1)).freeze(), 0, 0).unwrap_err();
        assert!(error.message.contains("negative"), "{}", error.message);
        // The true count is fine.
        assert_eq!(decode(rebatch(&plain, Compression::None, &records, None).freeze(), 0, 0).unwrap().messages.len(), 3);
    }

    #[test]
    fn a_record_that_claims_more_headers_than_its_bytes_hold_is_an_error_not_an_allocation() {
        let plain = plain_batch(1, false);
        // One record: its length (10), attributes, timestamp and offset deltas, no key, no value, then 2 147 483 647 headers.
        let record = [0x14, 0, 0, 0, 1, 1, 0xfe, 0xff, 0xff, 0xff, 0x0f];
        let error = decode(rebatch(&plain, Compression::None, &record, Some(1)).freeze(), 0, 0).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("connect.protocol"), "{}", error.message);
    }

    #[test]
    fn small_records_and_headers_count_for_the_memory_they_take() {
        // 300 000 records of a few bytes: 3 MiB on the wire, far past the limit as structs.
        let batch = plain_batch(300_000, false);
        assert!(batch.len() < 8 * 1024 * 1024);
        let error = decode(batch, 0, 0).unwrap_err();
        assert!(error.message.contains("decompressed"), "{}", error.message);
        // One record with 600 000 empty headers: 1.2 MB of bytes.
        let headers = vec![(String::new(), Bytes::new()); 600_000];
        let batch = encode(None, None, &headers, 1).unwrap();
        let error = decode(batch, 0, 0).unwrap_err();
        assert!(error.message.contains("decompressed"), "{}", error.message);
        // What a broker takes by default stays readable.
        assert_eq!(decode(plain_batch(50_000, false), 0, 0).unwrap().messages.len(), 50_000);
    }

    #[test]
    fn a_message_set_of_the_old_format_is_an_error_not_an_empty_topic() {
        for magic in [0u8, 1] {
            // offset, size, crc, magic, attributes, (magic 1: timestamp), key -1, value "v".
            let mut message = vec![0, 0, 0, 0, magic, 0];
            if magic == 1 {
                message.extend_from_slice(&7i64.to_be_bytes());
            }
            message.extend_from_slice(&(-1i32).to_be_bytes());
            message.extend_from_slice(&1i32.to_be_bytes());
            message.push(b'v');
            let mut set = 0i64.to_be_bytes().to_vec();
            set.extend_from_slice(&(message.len() as i32).to_be_bytes());
            set.extend_from_slice(&message);
            let error = decode(Bytes::from(set), 0, 0).unwrap_err();
            assert_eq!(error.code.as_deref(), Some("kafka.unsupported"), "{}", error.message);
            assert!(error.message.contains(&format!("magic {magic}")), "{}", error.message);
        }
    }

    #[test]
    fn control_batches_move_the_position_but_show_no_message() {
        let control = plain_batch(2, true);
        let decoded = decode(control.clone(), 0, 0).unwrap();
        assert!(decoded.messages.is_empty());
        assert_eq!(decoded.next, Some(2));
        // After a control batch the next data batch still comes.
        let mut both = BytesMut::from(&control[..]);
        let mut data = BytesMut::from(&plain_batch(2, false)[..]);
        data[0..8].copy_from_slice(&2i64.to_be_bytes());
        both.extend_from_slice(&data);
        let decoded = decode(both.freeze(), 0, 0).unwrap();
        assert_eq!(values(&decoded), ["v0", "v1"]);
        assert_eq!(decoded.messages[0].offset, 2);
        assert_eq!(decoded.next, Some(4));
    }

    #[test]
    fn a_batch_ending_past_the_largest_offset_is_refused() {
        let mut batch = BytesMut::from(&plain_batch(2, false)[..]);
        batch[0..8].copy_from_slice(&i64::MAX.to_be_bytes());
        let error = decode(batch.freeze(), 0, 0).unwrap_err();
        assert!(error.message.contains("largest offset"), "{}", error.message);
    }

    #[test]
    fn offsets_and_times_past_the_largest_are_an_error_or_capped_not_an_overflow() {
        let plain = plain_batch(2, false);
        let mut batch = BytesMut::from(&plain[..]);
        batch[0..8].copy_from_slice(&i64::MAX.to_be_bytes());
        // The batch says it ends where it starts, so only the record's own delta goes past.
        batch[23..27].copy_from_slice(&(-1i32).to_be_bytes());
        seal(&mut batch);
        let error = decode(batch.freeze(), 0, 0).unwrap_err();
        assert!(error.message.contains("largest offset"), "{}", error.message);
        let mut batch = BytesMut::from(&plain[..]);
        batch[27..35].copy_from_slice(&i64::MAX.to_be_bytes());
        seal(&mut batch);
        let decoded = decode(batch.freeze(), 0, 0).unwrap();
        assert!(decoded.messages.iter().all(|message| message.timestamp == i64::MAX));
    }

    #[test]
    fn the_time_of_a_batch_the_broker_stamped_is_the_batch_s_own() {
        let plain = plain_batch(3, false);
        let mut batch = rebatch(&plain, Compression::None, &plain[BATCH_HEADER..], None);
        // Log append time (attributes bit 3): every record is as late as the batch's maximum timestamp.
        let attributes = i16::from_be_bytes([batch[21], batch[22]]) | 0b1000;
        batch[21..23].copy_from_slice(&attributes.to_be_bytes());
        batch[35..43].copy_from_slice(&1_800_000_000_123i64.to_be_bytes());
        seal(&mut batch);
        let decoded = decode(batch.freeze(), 0, 0).unwrap();
        assert!(decoded.messages.iter().all(|message| message.timestamp == 1_800_000_000_123));
        // Create time keeps each record's own.
        let created = decode(plain, 0, 0).unwrap();
        assert_eq!(created.messages.iter().map(|message| message.timestamp).collect::<Vec<_>>(), [1_700_000_000_000, 1_700_000_000_001, 1_700_000_000_002]);
    }
}
