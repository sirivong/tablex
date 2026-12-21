//! Record batches: reading what a fetch returns (decompressing, dropping control records and the
//! part of a batch that is before the offset asked for), writing the one record a produce sends,
//! how a key or a value is shown, and the consumer protocol's assignment bytes of a group member.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use bytes::{Buf, Bytes, BytesMut};
use engine_driver_kit::BackendError;
use kafka_protocol::compression::{Decompressor, Gzip, Snappy};
use kafka_protocol::protocol::StrBytes;
use kafka_protocol::records::{
    Compression, Record, RecordBatchDecoder, RecordBatchEncoder, RecordEncodeOptions, TimestampType, NO_TIMESTAMP,
};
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

pub(crate) struct Decoded {
    pub messages: Vec<Message>,
    /// The offset after the last complete batch (control batches included), if there was one.
    pub next: Option<i64>,
}

fn protocol(message: impl std::fmt::Display) -> BackendError {
    BackendError::with_code("connect.protocol", format!("cannot read the records: {message}"))
}

/// Kafka's own compressions: gzip and snappy by the codec crate, LZ4 (frame format) and Zstandard
/// by pure Rust decoders (the C libraries of the crate's defaults are not linked).
fn decompress(data: &mut Bytes, compression: Compression) -> anyhow::Result<Bytes> {
    let whole = |buf: &mut Bytes| -> anyhow::Result<Bytes> { Ok(buf.copy_to_bytes(buf.remaining())) };
    match compression {
        Compression::None => whole(data),
        Compression::Gzip => Gzip::decompress(data, whole),
        Compression::Snappy => Snappy::decompress(data, whole),
        Compression::Lz4 => {
            let mut out = Vec::new();
            lz4_flex::frame::FrameDecoder::new(data.as_ref()).read_to_end(&mut out)?;
            Ok(Bytes::from(out))
        }
        Compression::Zstd => {
            let mut out = Vec::new();
            ruzstd::decoding::StreamingDecoder::new(data.as_ref())
                .map_err(|error| anyhow::anyhow!("{error}"))?
                .read_to_end(&mut out)?;
            Ok(Bytes::from(out))
        }
    }
}

/// The messages of `raw` (the `records` of a fetch reply, whole batches and maybe a cut one at the
/// end) at `from` or after.
pub(crate) fn decode(raw: Bytes, partition: i32, from: i64) -> Result<Decoded, BackendError> {
    let mut messages = Vec::new();
    let mut next = None;
    let mut rest = raw;
    // `base offset` (8), `batch length` (4), then that many bytes.
    while rest.len() >= 12 {
        let length = i32::from_be_bytes([rest[8], rest[9], rest[10], rest[11]]);
        let total = usize::try_from(length).ok().and_then(|length| length.checked_add(12));
        let Some(total) = total.filter(|total| *total <= rest.len() && *total >= 61) else {
            // The broker cuts the reply where its size limit is: the last batch may be partial.
            break;
        };
        let mut batch = rest.split_to(total);
        let base = i64::from_be_bytes(batch[0..8].try_into().expect("8 bytes"));
        let last_delta = i32::from_be_bytes(batch[23..27].try_into().expect("4 bytes"));
        next = Some(base + i64::from(last_delta) + 1);
        let set = RecordBatchDecoder::decode_with_custom_compression(&mut batch, Some(decompress)).map_err(protocol)?;
        for record in set.records {
            if record.control || record.offset < from {
                continue;
            }
            messages.push(Message {
                partition,
                offset: record.offset,
                timestamp: record.timestamp,
                key: record.key,
                value: record.value,
                headers: record
                    .headers
                    .into_iter()
                    .map(|(name, value)| (name.as_str().to_owned(), value))
                    .collect(),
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
        headers: headers
            .iter()
            .map(|(name, value)| (StrBytes::from_string(name.clone()), Some(value.clone())))
            .collect(),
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

/// The text of `bytes` and what it is: JSON when it is an object or an array that parses, text
/// when it is UTF-8, base64 otherwise. The text of a value over [`CELL_LIMIT`] ends in a note.
pub(crate) fn show(bytes: &[u8]) -> (String, Shape) {
    let (slice, cut) = if bytes.len() > CELL_LIMIT { (&bytes[..CELL_LIMIT], true) } else { (bytes, false) };
    let note = |text: String| {
        if cut {
            format!("{text}… ({} bytes, cut at {CELL_LIMIT})", bytes.len())
        } else {
            text
        }
    };
    match std::str::from_utf8(slice) {
        Ok(text) => {
            let json = !cut
                && matches!(text.trim_start().as_bytes().first(), Some(b'{' | b'['))
                && serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok();
            (note(text.to_owned()), if json { Shape::Json } else { Shape::Text })
        }
        // A cut inside a multi-byte character is still text.
        Err(error) if cut && error.error_len().is_none() => {
            let text = String::from_utf8_lossy(&slice[..error.valid_up_to()]).into_owned();
            (note(text), Shape::Text)
        }
        Err(_) => (note(B64.encode(slice)), Shape::Base64),
    }
}

/// The full value as pretty JSON, when it is JSON; the detail panel shows it.
pub(crate) fn pretty(bytes: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    matches!(value, serde_json::Value::Object(_) | serde_json::Value::Array(_))
        .then(|| serde_json::to_string_pretty(&value).ok())
        .flatten()
}

/// The headers as one JSON object text: `{"name":"value"}` (a binary value is base64).
pub(crate) fn headers_text(headers: &[(String, Option<Bytes>)]) -> Option<String> {
    if headers.is_empty() {
        return None;
    }
    let mut text = String::from("{");
    for (index, (name, value)) in headers.iter().enumerate() {
        if index > 0 {
            text.push(',');
        }
        text.push_str(&serde_json::to_string(name).unwrap_or_default());
        text.push(':');
        match value {
            None => text.push_str("null"),
            Some(value) => {
                let (shown, _) = show(value);
                text.push_str(&serde_json::to_string(&shown).unwrap_or_default());
            }
        }
    }
    text.push('}');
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
    fn headers_are_one_json_object_with_binary_values_in_base64() {
        assert_eq!(headers_text(&[]), None);
        let text = headers_text(&[
            ("a".into(), Some(Bytes::from_static(b"x\"y"))),
            ("a".into(), None),
            ("bin".into(), Some(Bytes::from_static(&[0xff]))),
        ])
        .unwrap();
        assert_eq!(text, r#"{"a":"x\"y","a":null,"bin":"/w=="}"#);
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
}
