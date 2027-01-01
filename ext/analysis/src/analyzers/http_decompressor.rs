// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

use super::{Analyzer, AnalyzerError};
use crate::event::Event;
use crate::runners::EventStream;
use async_trait::async_trait;
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use futures::stream::StreamExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Cursor, Read, Write};

/// Most compressed SSE responses decoded at once; past it the oldest decoder
/// is dropped.
const MAX_STREAM_DECODERS: usize = 1024;

#[derive(Default)]
pub struct HTTPDecompressor;

impl HTTPDecompressor {
    pub fn new() -> Self {
        Self
    }

    fn process_event(mut event: Event) -> Event {
        if event.source != "http_parser" {
            return event;
        }
        if event.data.get("message_type").and_then(Value::as_str) != Some("response") {
            return event;
        }

        // A cut-off compressed body cannot be decoded faithfully, and the
        // decompressed length would misreport the declared body size.
        if event.data.get("body_truncated").and_then(Value::as_bool) == Some(true) {
            return event;
        }
        let Some(encoding) = content_encoding(&event.data) else {
            return event;
        };
        let Some(compressed) = http_body_bytes(&event.data) else {
            return event;
        };
        let payload = if is_chunked(&event.data) {
            decode_chunked(&compressed).unwrap_or(compressed)
        } else {
            compressed
        };

        let Ok(decompressed) = decompress_body(&encoding, &payload) else {
            return event;
        };
        apply_decompressed_body(&mut event, &decompressed, encoding, true);
        event
    }
}

#[async_trait]
impl Analyzer for HTTPDecompressor {
    async fn process(&mut self, stream: EventStream) -> Result<EventStream, AnalyzerError> {
        let mut chunks = ChunkDecoders::default();
        let processed = stream.map(move |event| chunks.process_event(event));
        Ok(Box::pin(processed))
    }
}

/// Decodes compressed SSE bodies that the HTTP parser streams as
/// `response_chunk` events, one decoder per `http_exchange_id`.
#[derive(Default)]
struct ChunkDecoders {
    decoders: HashMap<String, (u64, Option<StreamDecoder>)>,
    next_seq: u64,
}

struct FlateStreamDecoder {
    inner: flate2::Decompress,
    finished: bool,
}

impl FlateStreamDecoder {
    fn new(zlib_header: bool) -> Self {
        Self {
            inner: flate2::Decompress::new(zlib_header),
            finished: false,
        }
    }

    fn feed(&mut self, bytes: &[u8], end: bool) -> std::io::Result<Vec<u8>> {
        if self.finished {
            if !bytes.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "trailing bytes after deflate stream",
                ));
            }
            return Ok(Vec::new());
        }

        let mut out = Vec::new();
        let mut scratch = [0u8; 4096];
        let mut pos = 0;

        if !bytes.is_empty() {
            loop {
                let before_in = self.inner.total_in();
                let before_out = self.inner.total_out();
                let status = self
                    .inner
                    .decompress(&bytes[pos..], &mut scratch, flate2::FlushDecompress::Sync)
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
                let consumed = (self.inner.total_in() - before_in) as usize;
                let produced = (self.inner.total_out() - before_out) as usize;
                pos += consumed;
                out.extend_from_slice(&scratch[..produced]);
                if status == flate2::Status::StreamEnd {
                    self.finished = true;
                    if pos < bytes.len() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "trailing bytes after deflate stream",
                        ));
                    }
                    break;
                }
                if pos >= bytes.len() && produced < scratch.len() {
                    break;
                }
                if consumed == 0 && produced == 0 {
                    break;
                }
            }
        }

        if end && !self.finished {
            loop {
                let before_out = self.inner.total_out();
                let status = self
                    .inner
                    .decompress(&[], &mut scratch, flate2::FlushDecompress::Finish)
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
                let produced = (self.inner.total_out() - before_out) as usize;
                out.extend_from_slice(&scratch[..produced]);
                if status == flate2::Status::StreamEnd {
                    self.finished = true;
                    break;
                }
                if produced == 0 {
                    break;
                }
            }
            if !self.finished {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated deflate stream",
                ));
            }
        }

        Ok(out)
    }
}

enum StreamDecoder {
    Gzip(flate2::write::GzDecoder<Vec<u8>>),
    /// Waiting for at least two bytes of a `deflate` stream so a split
    /// 2-byte zlib header (e.g. `0x78` alone in the first chunk) is not
    /// misclassified as raw deflate.
    PendingDeflate(Vec<u8>),
    Flate(FlateStreamDecoder),
    Brotli(Option<Box<brotli::DecompressorWriter<Vec<u8>>>>),
    Zstd(zstd::stream::zio::Writer<Vec<u8>, zstd::stream::raw::Decoder<'static>>),
}

impl StreamDecoder {
    fn new(encoding: &str) -> Option<Self> {
        Some(match encoding {
            "gzip" | "x-gzip" => Self::Gzip(flate2::write::GzDecoder::new(Vec::new())),
            "deflate" => Self::PendingDeflate(Vec::with_capacity(2)),
            "br" | "brotli" => Self::Brotli(Some(Box::new(brotli::DecompressorWriter::new(
                Vec::new(),
                4096,
            )))),
            "zstd" | "zstandard" => Self::Zstd(zstd::stream::zio::Writer::new(
                Vec::new(),
                zstd::stream::raw::Decoder::new().ok()?,
            )),
            _ => return None,
        })
    }

    /// Feeds compressed bytes and returns the bytes decoded so far.
    fn feed(&mut self, bytes: &[u8], end: bool) -> std::io::Result<Vec<u8>> {
        fn run<W: Write>(writer: &mut W, bytes: &[u8]) -> std::io::Result<()> {
            writer.write_all(bytes)?;
            writer.flush()
        }
        if let Self::PendingDeflate(prefix) = self {
            if prefix.is_empty() && bytes.len() >= 2 {
                let zlib_header = is_zlib_header(bytes);
                *self = Self::Flate(FlateStreamDecoder::new(zlib_header));
                return self.feed(bytes, end);
            }
            prefix.extend_from_slice(bytes);
            if prefix.len() < 2 {
                if !end || prefix.is_empty() {
                    return Ok(Vec::new());
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated deflate stream",
                ));
            }
            let combined = std::mem::take(prefix);
            let zlib_header = is_zlib_header(&combined);
            *self = Self::Flate(FlateStreamDecoder::new(zlib_header));
            return self.feed(&combined, end);
        }
        match self {
            Self::Gzip(decoder) => {
                run(decoder, bytes)?;
                if end {
                    decoder.try_finish()?;
                }
                Ok(std::mem::take(decoder.get_mut()))
            }
            Self::Flate(decoder) => decoder.feed(bytes, end),
            Self::Brotli(slot) => {
                let Some(decoder) = slot.as_mut() else {
                    return Err(std::io::Error::other("brotli decoder closed"));
                };
                run(decoder.as_mut(), bytes)?;
                if end {
                    let decoder = slot.take().expect("checked above");
                    decoder.into_inner().map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "truncated brotli stream",
                        )
                    })
                } else {
                    Ok(std::mem::take(decoder.get_mut()))
                }
            }
            Self::Zstd(decoder) => {
                run(decoder, bytes)?;
                if end {
                    decoder.finish()?;
                }
                Ok(std::mem::take(decoder.writer_mut()))
            }
            Self::PendingDeflate(_) => unreachable!("resolved above"),
        }
    }
}

fn is_zlib_header(bytes: &[u8]) -> bool {
    bytes.len() >= 2
        && bytes[0] & 0x0f == 8
        && (u16::from(bytes[0]) << 8 | u16::from(bytes[1])) % 31 == 0
}

impl ChunkDecoders {
    fn process_event(&mut self, mut event: Event) -> Event {
        let exchange_id = event.data["http_exchange_id"].as_str().map(str::to_string);
        if event.source == "http_correlation" {
            if let Some(id) = exchange_id {
                self.decoders.remove(&id);
            }
            return event;
        }
        if event.source != "http_parser"
            || event.data.get("message_type").and_then(Value::as_str) != Some("response_chunk")
        {
            return HTTPDecompressor::process_event(event);
        }
        let (Some(id), Some(encoding)) = (exchange_id, content_encoding(&event.data)) else {
            return event;
        };
        let payload = http_body_bytes(&event.data).unwrap_or_default();
        let end = event.data["end_stream"] == true;
        // No body bytes and no decoder yet (an empty response, or the empty
        // chunk that binds the exchange): there is nothing to decode.
        let decoded = if payload.is_empty() && (!end || !self.decoders.contains_key(&id)) {
            Ok(Vec::new())
        } else {
            if !self.decoders.contains_key(&id) {
                if self.decoders.len() >= MAX_STREAM_DECODERS
                    && let Some(oldest) = self
                        .decoders
                        .iter()
                        .min_by_key(|(_, (seq, _))| *seq)
                        .map(|(id, _)| id.clone())
                {
                    // Its later chunks start a decoder mid-stream, which
                    // fails on them instead of producing text.
                    self.decoders.remove(&oldest);
                }
                self.next_seq += 1;
                let decoder = StreamDecoder::new(&encoding);
                self.decoders.insert(id.clone(), (self.next_seq, decoder));
            }
            let (_, decoder) = self.decoders.get_mut(&id).expect("inserted above");
            let decoded = match decoder.as_mut() {
                Some(decoder) => decoder.feed(&payload, end),
                None => Err(std::io::Error::other("decoder unavailable")),
            };
            if decoded.is_err() {
                *decoder = None;
            }
            if end {
                self.decoders.remove(&id);
            }
            decoded
        };
        let decoded = match decoded {
            Ok(decoded) => decoded,
            Err(_) => {
                // The compressed bytes cannot be turned into SSE text; keep
                // them out of the body rather than parse them as SSE.
                event.data["decompression_error"] = Value::Bool(true);
                Vec::new()
            }
        };
        apply_decompressed_body(&mut event, &decoded, encoding, false);
        event
    }
}

fn apply_decompressed_body(
    event: &mut Event,
    decoded: &[u8],
    encoding: String,
    include_decompressed_size: bool,
) {
    event.data["body"] = Value::String(String::from_utf8_lossy(decoded).to_string());
    event.data["body_hex"] = Value::String(hex::encode(decoded));
    event.data["has_body"] = Value::Bool(!decoded.is_empty());
    event.data["content_length"] = json!(decoded.len());
    event.data["decompressed"] = Value::Bool(true);
    event.data["original_content_encoding"] = Value::String(encoding);
    if include_decompressed_size {
        event.data["decompressed_body_size"] = json!(decoded.len());
    }
    if let Some(headers) = event.data.get_mut("headers").and_then(Value::as_object_mut) {
        headers.retain(|key, _| {
            !key.eq_ignore_ascii_case("content-encoding")
                && !key.eq_ignore_ascii_case("content-length")
        });
    }
}

fn content_encoding(data: &Value) -> Option<String> {
    let headers = data.get("headers")?.as_object()?;
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-encoding"))
        .and_then(|(_, value)| value.as_str())
        .map(|value| {
            value
                .split(',')
                .next()
                .unwrap_or(value)
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|encoding| {
            matches!(
                encoding.as_str(),
                "gzip" | "x-gzip" | "deflate" | "br" | "brotli" | "zstd" | "zstandard"
            )
        })
}

fn is_chunked(data: &Value) -> bool {
    if data
        .get("is_chunked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    let Some(headers) = data.get("headers").and_then(Value::as_object) else {
        return false;
    };
    headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("transfer-encoding")
            && value
                .as_str()
                .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    })
}

fn decode_chunked(bytes: &[u8]) -> Option<Vec<u8>> {
    let cursor = Cursor::new(bytes);
    let mut decoder = chunked_transfer::Decoder::new(cursor);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).ok()?;
    Some(out)
}

fn http_body_bytes(data: &Value) -> Option<Vec<u8>> {
    data.get("body_hex")
        .and_then(Value::as_str)
        .and_then(|value| hex::decode(value).ok())
        .or_else(|| {
            data.get("body")
                .and_then(Value::as_str)
                .map(http_body_string_to_bytes)
        })
}

fn decompress_body(encoding: &str, body: &[u8]) -> Result<Vec<u8>, std::io::Error> {
    match encoding {
        "gzip" | "x-gzip" => read_all(GzDecoder::new(Cursor::new(body))),
        "deflate" => read_all(ZlibDecoder::new(Cursor::new(body)))
            .or_else(|_| read_all(DeflateDecoder::new(Cursor::new(body)))),
        "br" | "brotli" => read_all(brotli::Decompressor::new(Cursor::new(body), 4096)),
        "zstd" | "zstandard" => {
            zstd::stream::decode_all(Cursor::new(body)).map_err(std::io::Error::other)
        }
        _ => Ok(body.to_vec()),
    }
}

fn read_all<R: Read>(mut reader: R) -> Result<Vec<u8>, std::io::Error> {
    let mut out = Vec::new();
    reader.read_to_end(&mut out)?;
    Ok(out)
}

fn http_body_string_to_bytes(data: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(data.len());
    for ch in data.chars() {
        let code = ch as u32;
        if code <= 0xff {
            bytes.push(code as u8);
        } else {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
    use std::io::Write;

    fn http_response(body: Vec<u8>, encoding: &str) -> Event {
        Event::new(
            "http_parser".to_string(),
            123,
            "agent".to_string(),
            json!({
                "tid": 7,
                "message_type": "response",
                "status_code": 200,
                "headers": {
                    "content-encoding": encoding,
                    "content-type": "text/event-stream"
                },
                "body": bytes_to_http_body_string(&body),
                "has_body": true,
                "is_chunked": false,
                "transport_handle": "0xabc",
                "capture_fragment_count": 2,
                "capture_original_len": 200,
                "capture_metadata_complete": true
            }),
        )
    }

    fn bytes_to_http_body_string(bytes: &[u8]) -> String {
        bytes.iter().map(|b| char::from(*b)).collect()
    }

    #[test]
    fn decompresses_gzip_response_body() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(b"data: {\"usage\":{\"input_tokens\":1}}\n\n")
            .unwrap();
        let event =
            HTTPDecompressor::process_event(http_response(encoder.finish().unwrap(), "gzip"));

        assert_eq!(event.data["decompressed"], true);
        assert_eq!(
            event.data["body"].as_str().unwrap(),
            "data: {\"usage\":{\"input_tokens\":1}}\n\n"
        );
        assert!(event.data["headers"].get("content-encoding").is_none());
        assert_eq!(event.data["transport_handle"], "0xabc");
        assert_eq!(event.data["capture_fragment_count"], 2);
        assert_eq!(event.data["capture_original_len"], 200);
        assert_eq!(event.data["capture_metadata_complete"], true);
    }

    #[test]
    fn decompresses_zlib_and_raw_deflate() {
        let mut zlib = ZlibEncoder::new(Vec::new(), Compression::default());
        zlib.write_all(b"zlib-body").unwrap();
        let event =
            HTTPDecompressor::process_event(http_response(zlib.finish().unwrap(), "deflate"));
        assert_eq!(event.data["body"].as_str().unwrap(), "zlib-body");

        let mut raw = DeflateEncoder::new(Vec::new(), Compression::default());
        raw.write_all(b"raw-body").unwrap();
        let event =
            HTTPDecompressor::process_event(http_response(raw.finish().unwrap(), "deflate"));
        assert_eq!(event.data["body"].as_str().unwrap(), "raw-body");
    }

    #[test]
    fn decompresses_brotli_and_zstd_response_bodies() {
        let mut br = Vec::new();
        {
            let mut encoder = brotli::CompressorWriter::new(&mut br, 4096, 5, 22);
            encoder.write_all(b"brotli-body").unwrap();
        }
        let event = HTTPDecompressor::process_event(http_response(br, "br"));
        assert_eq!(event.data["body"].as_str().unwrap(), "brotli-body");

        let zstd = zstd::stream::encode_all(Cursor::new(b"zstd-body"), 1).unwrap();
        let event = HTTPDecompressor::process_event(http_response(zstd, "zstd"));
        assert_eq!(event.data["body"].as_str().unwrap(), "zstd-body");
    }

    #[test]
    fn leaves_requests_and_unknown_encodings_unchanged() {
        let mut request = http_response(b"abc".to_vec(), "gzip");
        request.data["message_type"] = Value::String("request".to_string());
        assert_eq!(
            HTTPDecompressor::process_event(request).data["body"].as_str(),
            Some("abc")
        );

        let event = http_response(b"abc".to_vec(), "identity");
        assert!(
            HTTPDecompressor::process_event(event)
                .data
                .get("decompressed")
                .is_none()
        );
    }

    #[test]
    fn leaves_truncated_compressed_bodies_untouched() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"hello hello hello hello").unwrap();
        let compressed = encoder.finish().unwrap();
        let mut event = http_response(compressed, "gzip");
        event.data["body_truncated"] = Value::Bool(true);

        let event = HTTPDecompressor::process_event(event);

        assert!(event.data.get("decompressed").is_none());
        assert_eq!(event.data["headers"]["content-encoding"], "gzip");
    }

    fn sse_chunk(id: &str, encoding: &str, payload: &[u8], end: bool) -> Event {
        Event::new(
            "http_parser".to_string(),
            123,
            "agent".to_string(),
            json!({
                "message_type": "response_chunk",
                "http_exchange_id": id,
                "headers": {
                    "content-encoding": encoding,
                    "content-type": "text/event-stream"
                },
                "body": bytes_to_http_body_string(payload),
                "body_hex": hex::encode(payload),
                "end_stream": end,
            }),
        )
    }

    /// Compresses two SSE events with a flush after each, as a streaming
    /// server does, and returns the compressed bytes cut after each flush.
    fn flushed_stream(encoding: &str) -> Vec<Vec<u8>> {
        let events: [&[u8]; 2] = [b"data: {\"n\":1}\n\n", b"data: {\"n\":2}\n\n"];
        let mut out = Vec::new();
        let mut cuts = Vec::new();
        match encoding {
            "gzip" => {
                let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
                for event in events {
                    encoder.write_all(event).unwrap();
                    encoder.flush().unwrap();
                    cuts.push(encoder.get_ref().len());
                }
                out = encoder.finish().unwrap();
            }
            "deflate" => {
                let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
                for event in events {
                    encoder.write_all(event).unwrap();
                    encoder.flush().unwrap();
                    cuts.push(encoder.get_ref().len());
                }
                out = encoder.finish().unwrap();
            }
            "br" => {
                let mut encoder = brotli::CompressorWriter::new(&mut out, 4096, 5, 22);
                for event in events {
                    encoder.write_all(event).unwrap();
                    encoder.flush().unwrap();
                    cuts.push(encoder.get_ref().len());
                }
                drop(encoder);
            }
            "zstd" => {
                let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
                for event in events {
                    encoder.write_all(event).unwrap();
                    encoder.flush().unwrap();
                    cuts.push(encoder.get_ref().len());
                }
                out = encoder.finish().unwrap();
            }
            _ => unreachable!(),
        }
        vec![
            out[..cuts[0]].to_vec(),
            out[cuts[0]..cuts[1]].to_vec(),
            out[cuts[1]..].to_vec(),
        ]
    }

    #[test]
    fn decodes_compressed_sse_chunks_as_they_arrive() {
        for encoding in ["gzip", "deflate", "br", "zstd"] {
            let pieces = flushed_stream(encoding);
            let mut decoders = ChunkDecoders::default();
            let mut bodies = Vec::new();
            for (index, piece) in pieces.iter().enumerate() {
                let event = decoders.process_event(sse_chunk(
                    "x-1",
                    encoding,
                    piece,
                    index == pieces.len() - 1,
                ));
                assert!(
                    event.data.get("decompression_error").is_none(),
                    "{encoding}"
                );
                assert!(event.data["headers"].get("content-encoding").is_none());
                bodies.push(event.data["body"].as_str().unwrap().to_string());
            }
            // Each event is readable as soon as its flushed bytes arrive.
            assert_eq!(bodies[0], "data: {\"n\":1}\n\n", "{encoding}");
            assert_eq!(bodies[1], "data: {\"n\":2}\n\n", "{encoding}");
            assert_eq!(bodies[2], "", "{encoding}");
            assert!(decoders.decoders.is_empty(), "{encoding}");
        }
    }

    #[test]
    fn empty_compressed_sse_body_is_not_an_error() {
        for encoding in ["gzip", "deflate", "br", "zstd"] {
            let mut decoders = ChunkDecoders::default();
            for end in [false, true] {
                let event = decoders.process_event(sse_chunk("x-1", encoding, b"", end));
                assert!(
                    event.data.get("decompression_error").is_none(),
                    "{encoding}"
                );
                assert_eq!(event.data["body"], "");
            }
            assert!(decoders.decoders.is_empty());
        }
    }

    #[test]
    fn corrupt_compressed_chunk_is_kept_out_of_the_body() {
        let mut decoders = ChunkDecoders::default();
        let event = decoders.process_event(sse_chunk("x-1", "gzip", b"not gzip at all", false));
        assert_eq!(event.data["decompression_error"], true);
        assert_eq!(event.data["body"], "");
        let event = decoders.process_event(sse_chunk("x-1", "gzip", b"more", false));
        assert_eq!(event.data["decompression_error"], true);
    }

    #[test]
    fn prefers_body_hex_for_non_utf8_compressed_payloads() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(b"data: {\"usage\":{\"total_tokens\":7}}\n\n")
            .unwrap();
        let compressed = encoder.finish().unwrap();
        let mut event = http_response(Vec::new(), "gzip");
        event.data["body"] = Value::String("\u{fffd}\u{fffd}".to_string());
        event.data["body_hex"] = Value::String(hex::encode(compressed));

        let event = HTTPDecompressor::process_event(event);

        assert_eq!(
            event.data["body"].as_str().unwrap(),
            "data: {\"usage\":{\"total_tokens\":7}}\n\n"
        );
        assert_eq!(
            hex::decode(event.data["body_hex"].as_str().unwrap()).unwrap(),
            b"data: {\"usage\":{\"total_tokens\":7}}\n\n"
        );
    }

    #[tokio::test]
    async fn fragmented_single_byte_zlib_header_decodes_incrementally() {
        let sse = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(sse).unwrap();
        let compressed = encoder.finish().unwrap();
        assert!(compressed.len() >= 4 && compressed[0] == 0x78);

        let make_chunk = |ts: u64, bytes: &[u8], end: bool| {
            Event::new_with_timestamp(
                ts,
                "http_parser".to_string(),
                100,
                "agent".to_string(),
                json!({
                    "message_type": "response_chunk",
                    "http_exchange_id": "ex-zlib-split",
                    "headers": {
                        "content-type": "text/event-stream",
                        "content-encoding": "deflate"
                    },
                    "body": String::from_utf8_lossy(bytes),
                    "body_hex": hex::encode(bytes),
                    "end_stream": end,
                }),
            )
        };

        let mut decompressor = HTTPDecompressor::new();
        let stream: EventStream = Box::pin(futures::stream::iter(vec![
            make_chunk(1, &compressed[..1], false),
            make_chunk(2, &compressed[1..3], false),
            make_chunk(3, &compressed[3..], true),
        ]));
        let out: Vec<Event> = decompressor.process(stream).await.unwrap().collect().await;
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(|e| e.data.get("decompression_error").is_none()));
        let combined: String = out
            .iter()
            .filter_map(|e| e.data["body"].as_str())
            .collect();
        assert_eq!(combined.as_bytes(), sse);
    }

    #[tokio::test]
    async fn truncated_compressed_sse_streams_flag_decompression_error_across_encodings() {
        let sse = b"data: {\"choices\":[{\"delta\":{\"content\":\"hello world streaming sse payload\"}}]}\n\n";

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(sse).unwrap();
        let gz_bytes = gz.finish().unwrap();

        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib.write_all(sse).unwrap();
        let zlib_bytes = zlib.finish().unwrap();

        let mut raw_def = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        raw_def.write_all(sse).unwrap();
        let raw_def_bytes = raw_def.finish().unwrap();

        let mut br_bytes = Vec::new();
        {
            let mut br = brotli::CompressorWriter::new(&mut br_bytes, 4096, 4, 20);
            br.write_all(sse).unwrap();
            br.flush().unwrap();
        }
        let zstd_bytes = zstd::stream::encode_all(Cursor::new(sse), 1).unwrap();

        let make_chunk = |id: &str, enc: &str, ts: u64, bytes: &[u8], end: bool| {
            Event::new_with_timestamp(
                ts,
                "http_parser".to_string(),
                100,
                "agent".to_string(),
                json!({
                    "message_type": "response_chunk",
                    "http_exchange_id": id,
                    "headers": {
                        "content-type": "text/event-stream",
                        "content-encoding": enc
                    },
                    "body": String::from_utf8_lossy(bytes),
                    "body_hex": hex::encode(bytes),
                    "end_stream": end,
                }),
            )
        };

        // Complete brotli and zstd streamed SSE still succeed cleanly.
        for (enc, full) in [("br", &br_bytes), ("zstd", &zstd_bytes)] {
            let mid = full.len() / 2;
            let mut decompressor = HTTPDecompressor::new();
            let stream: EventStream = Box::pin(futures::stream::iter(vec![
                make_chunk("ok", enc, 1, &full[..mid], false),
                make_chunk("ok", enc, 2, &full[mid..], true),
            ]));
            let out: Vec<Event> = decompressor.process(stream).await.unwrap().collect().await;
            assert!(out.iter().all(|e| e.data.get("decompression_error").is_none()), "enc={enc}");
            let combined: String = out.iter().filter_map(|e| e.data["body"].as_str()).collect();
            assert_eq!(combined.as_bytes(), sse, "enc={enc}");
        }

        // Truncated streams (including 1-byte pending deflate) must set decompression_error.
        let truncated_cases: Vec<(&str, &[u8])> = vec![
            ("deflate", &zlib_bytes[..1]),
            ("deflate", &zlib_bytes[..zlib_bytes.len() - 4]),
            ("deflate", &raw_def_bytes[..raw_def_bytes.len() - 4]),
            ("gzip", &gz_bytes[..gz_bytes.len() - 4]),
            ("br", &br_bytes[..br_bytes.len() - 2]),
            ("zstd", &zstd_bytes[..zstd_bytes.len() - 4]),
        ];
        for (idx, (enc, cut)) in truncated_cases.into_iter().enumerate() {
            let mut decompressor = HTTPDecompressor::new();
            let stream: EventStream = Box::pin(futures::stream::iter(vec![make_chunk(
                &format!("trunc-{idx}"),
                enc,
                1,
                cut,
                true,
            )]));
            let out: Vec<Event> = decompressor.process(stream).await.unwrap().collect().await;
            assert_eq!(
                out[0].data["decompression_error"],
                json!(true),
                "expected decompression_error for case {idx} ({enc})"
            );
        }

        // Deflate must drain >4096 decoded bytes from a single non-terminal chunk
        // without stranding output in the decompressor buffer.
        let large_sse =
            "data: {\"chunk\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}\n\n".repeat(120);
        assert!(large_sse.len() > 4096);
        let mut zlib_large =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib_large.write_all(large_sse.as_bytes()).unwrap();
        let compressed_large = zlib_large.finish().unwrap();
        let mut decompressor = HTTPDecompressor::new();
        let stream: EventStream = Box::pin(futures::stream::iter(vec![make_chunk(
            "large-partial",
            "deflate",
            1,
            &compressed_large[..compressed_large.len() - 4],
            false,
        )]));
        let out: Vec<Event> = decompressor.process(stream).await.unwrap().collect().await;
        assert!(out[0].data.get("decompression_error").is_none());
        assert!(
            out[0].data["body"].as_str().unwrap().len() > 4096,
            "expected >4096 bytes drained from single deflate chunk, got {}",
            out[0].data["body"].as_str().unwrap().len()
        );

        // Trailing bytes after deflate StreamEnd (same chunk or follow-up chunk) must fail.
        let mut with_trailing = zlib_bytes.clone();
        with_trailing.extend_from_slice(b"junk");
        let mut decompressor = HTTPDecompressor::new();
        let stream: EventStream = Box::pin(futures::stream::iter(vec![make_chunk(
            "trailing-same",
            "deflate",
            1,
            &with_trailing,
            true,
        )]));
        let out: Vec<Event> = decompressor.process(stream).await.unwrap().collect().await;
        assert_eq!(out[0].data["decompression_error"], json!(true));

        let mut decompressor = HTTPDecompressor::new();
        let stream: EventStream = Box::pin(futures::stream::iter(vec![
            make_chunk("trailing-next", "deflate", 1, &zlib_bytes, false),
            make_chunk("trailing-next", "deflate", 2, b"junk", true),
        ]));
        let out: Vec<Event> = decompressor.process(stream).await.unwrap().collect().await;
        assert_eq!(out[1].data["decompression_error"], json!(true));
    }
}
