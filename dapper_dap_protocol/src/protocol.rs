// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::io::Write;
use std::str::Utf8Error;

use derive_more::From;
use derive_more::TryInto;
use indexmap::IndexMap;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde_json::Map;
use serde_json::Value;
use thiserror::Error;
use tokio::io::AsyncBufRead;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;

use crate::data_types::Seq;
use crate::events::EventKind;
use crate::oversized;
use crate::oversized::DroppedMessage;
use crate::requests::RequestCommand;
use crate::responses::ResponseBody;

/// Largest message body `read` parses (10 MiB). It reads past a longer one without keeping it.
pub const MAX_DAP_MESSAGE_SIZE: u64 = 10 * 1024 * 1024;

/// Largest message body `read` reads past (64 GiB) when it is over
/// `MAX_DAP_MESSAGE_SIZE`, so the stream stays usable. A longer
/// `Content-Length` more likely means a broken stream than a message.
const MAX_SKIPPED_MESSAGE_SIZE: u64 = 64 * 1024 * 1024 * 1024;

/// Maximum length of a single DAP header line (8 KB).
/// Prevents a peer from streaming bytes without a `\n` terminator and exhausting memory.
/// Matches typical HTTP server defaults (e.g. nginx `large_client_header_buffers 4 8k`).
const MAX_DAP_HEADER_LINE_SIZE: usize = 8 * 1024;

/// Maximum number of header lines accepted before the blank-line terminator.
/// Prevents a peer from streaming an unbounded sequence of header lines.
/// DAP only defines `Content-Length` and `Content-Type`; 32 leaves ample room for
/// non-standard adapter extensions while still being a tight upper bound.
const MAX_DAP_HEADER_COUNT: usize = 32;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    #[serde(default)]
    pub seq: Seq,
    #[serde(flatten)]
    pub command: RequestCommand,
}

impl Serialize for Request {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.command.has_empty_arguments() {
            #[derive(Serialize)]
            struct EmptyRequest<'a> {
                seq: Seq,
                command: &'a str,
            }
            return EmptyRequest {
                seq: self.seq,
                command: self.command_name(),
            }
            .serialize(serializer);
        }
        #[derive(Serialize)]
        struct WireRequest<'a> {
            seq: Seq,
            #[serde(flatten)]
            command: &'a RequestCommand,
        }
        WireRequest {
            seq: self.seq,
            command: &self.command,
        }
        .serialize(serializer)
    }
}

impl Request {
    pub fn new(command: RequestCommand) -> Self {
        Self {
            seq: Seq::default(),
            command,
        }
    }

    pub fn command_name(&self) -> &str {
        self.command.command_name()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub seq: Seq,
    pub request_seq: Seq,
    pub success: bool,
    pub message: Option<String>,
    pub body: ResponseBody,
}

impl<'de> Deserialize<'de> for Response {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct WireResponse {
            #[serde(default)]
            seq: Seq,
            #[serde(rename = "request_seq")]
            request_seq: Seq,
            success: bool,
            #[serde(default)]
            message: Option<String>,
            #[serde(flatten)]
            body: ResponseBody,
        }
        let wire = WireResponse::deserialize(deserializer)?;
        Ok(Self {
            seq: wire.seq,
            request_seq: wire.request_seq,
            success: wire.success,
            message: wire.message,
            body: wire.body.normalize_empty_body(),
        })
    }
}

impl Serialize for Response {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.body.has_empty_body() {
            #[derive(Serialize)]
            struct EmptyResponse<'a> {
                seq: Seq,
                request_seq: Seq,
                success: bool,
                #[serde(skip_serializing_if = "Option::is_none")]
                message: Option<&'a str>,
                command: &'a str,
            }
            return EmptyResponse {
                seq: self.seq,
                request_seq: self.request_seq,
                success: self.success,
                message: self.message.as_deref(),
                command: self.command_name(),
            }
            .serialize(serializer);
        }
        #[derive(Serialize)]
        struct WireResponse<'a> {
            seq: Seq,
            request_seq: Seq,
            success: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            message: Option<&'a str>,
            #[serde(flatten)]
            body: &'a ResponseBody,
        }
        WireResponse {
            seq: self.seq,
            request_seq: self.request_seq,
            success: self.success,
            message: self.message.as_deref(),
            body: &self.body,
        }
        .serialize(serializer)
    }
}

/// A request was answered with `success: false`. Usually the adapter received
/// and understood the request but refused it, e.g. an lldb command that failed
/// on its input; it is also the answer when the adapter's own was too large for
/// Dapper to read. Distinct from Dapper failing to get an answer at all.
#[derive(Debug, Error)]
#[error("{command} request failed: {message}")]
pub struct DapRequestRejected {
    /// The rejected request's command, e.g. `evaluate`.
    pub command: String,
    /// The adapter's error text; see [`Response::error_message`].
    pub message: String,
}

impl Response {
    pub fn command_name(&self) -> &str {
        self.body.command_name()
    }

    /// Fails with [`DapRequestRejected`] when the adapter answered the request
    /// with `success: false`.
    pub fn check_success(&self) -> anyhow::Result<()> {
        if self.success {
            return Ok(());
        }
        Err(DapRequestRejected {
            command: self.command_name().to_owned(),
            message: self.error_message(),
        }
        .into())
    }

    /// Human-readable error for a failed response.
    ///
    /// Prefers the `ErrorResponse` body's `format` text (the spec's display
    /// error), then the short top-level `message` — adapters differ in which
    /// one they populate. Blank text counts as absent.
    pub fn error_message(&self) -> String {
        let non_blank = |text: String| (!text.trim().is_empty()).then_some(text);
        self.dap_error_message()
            .and_then(non_blank)
            .or_else(|| self.message.clone().and_then(non_blank))
            .unwrap_or_else(|| match self.command_name() {
                "evaluate" => "the debugger reported failure without any error text".to_owned(),
                _ => "unknown error".to_owned(),
            })
    }

    /// Extract and render `body.error` (a DAP `Message` object) if present.
    ///
    /// Error bodies don't match the typed [`ResponseBody`] variant for their
    /// command, so they normally land in `ResponseBody::Unknown`; bodies whose
    /// fields are all optional can instead capture the error in their
    /// flattened extras. Re-serializing the body handles both uniformly.
    fn dap_error_message(&self) -> Option<String> {
        let body = serde_json::to_value(&self.body).ok()?;
        let error = body.get("body")?.get("error")?;
        let format = error.get("format")?.as_str()?;
        let variables = error.get("variables").and_then(Value::as_object);
        Some(substitute_placeholders(format, variables))
    }
}

/// Resolve `{name}` placeholders in a DAP `Message.format` string from its
/// `variables` map (all values are strings, per the spec). Substituted values
/// are never re-scanned for placeholders; unknown and unterminated
/// placeholders stay literal.
fn substitute_placeholders(format: &str, variables: Option<&Map<String, Value>>) -> String {
    let mut text = String::with_capacity(format.len());
    let mut rest = format;
    while let Some(open) = rest.find('{') {
        text.push_str(&rest[..open]);
        rest = &rest[open..];
        let Some(close) = rest.find('}') else {
            break;
        };
        let start = rest[..close].rfind('{').unwrap_or(0);
        text.push_str(&rest[..start]);
        let placeholder = &rest[start..=close];
        let name = &rest[start + 1..close];
        match variables.and_then(|v| v.get(name)).and_then(Value::as_str) {
            Some(value) => text.push_str(value),
            None => text.push_str(placeholder),
        }
        rest = &rest[close + 1..];
    }
    text.push_str(rest);
    text
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    #[serde(default)]
    pub seq: Seq,
    #[serde(flatten)]
    pub event: EventKind,
}

impl Serialize for Event {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.event.has_empty_body() {
            #[derive(Serialize)]
            struct EmptyEvent<'a> {
                seq: Seq,
                event: &'a str,
            }
            return EmptyEvent {
                seq: self.seq,
                event: self.event_name(),
            }
            .serialize(serializer);
        }
        #[derive(Serialize)]
        struct WireEvent<'a> {
            seq: Seq,
            #[serde(flatten)]
            event: &'a EventKind,
        }
        WireEvent {
            seq: self.seq,
            event: &self.event,
        }
        .serialize(serializer)
    }
}

impl Event {
    pub fn new(event: EventKind) -> Self {
        Self {
            seq: Seq::default(),
            event,
        }
    }

    pub fn event_name(&self) -> &str {
        self.event.event_name()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<Seq>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub type_: Option<String>,
    #[serde(flatten, skip_serializing_if = "IndexMap::is_empty")]
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, From, TryInto)]
#[serde(rename_all = "camelCase")]
#[serde(tag = "type")]
pub enum Message {
    Request(Request),
    Response(Response),
    Event(Event),
    #[serde(untagged)]
    Custom(CustomMessage),
}

#[derive(Debug, Clone, PartialEq)]
pub enum MessageType {
    Request,
    Response,
    Event,
    Other(String),
}

#[derive(Error, Debug)]
pub enum ProtocolError {
    #[error("Invalid DAP message header: {0}")]
    HeaderParseError(String),
    /// The message's body was over the size limit, so `read` read past it
    /// without parsing it. The stream is still at a message boundary.
    #[error("Dropped {0}: messages are limited to {MAX_DAP_MESSAGE_SIZE} bytes")]
    MessageTooLarge(DroppedMessage),
    #[error("Decoding error: {0}")]
    DecodingError(#[from] Utf8Error),
    #[error("Serde error: {0}")]
    SerdeError(#[from] serde_json::Error),
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
}

pub type ProtocolResult<T> = Result<T, ProtocolError>;

impl Message {
    pub fn message_type(&self) -> MessageType {
        match self {
            Message::Request(_) => MessageType::Request,
            Message::Response(_) => MessageType::Response,
            Message::Event(_) => MessageType::Event,
            Message::Custom(CustomMessage { type_, .. }) => {
                MessageType::Other(type_.clone().unwrap_or_else(|| "custom".to_owned()))
            }
        }
    }

    pub fn seq(&self) -> Seq {
        match self {
            Message::Request(req) => req.seq,
            Message::Response(resp) => resp.seq,
            Message::Event(event) => event.seq,
            Message::Custom(CustomMessage { seq, .. }) => seq.unwrap_or_default(),
        }
    }

    pub async fn read<R: AsyncBufRead + Unpin + ?Sized>(
        input_buffer: &mut R,
    ) -> ProtocolResult<Option<Self>> {
        let mut line_buffer = String::new();
        let mut content_length: Option<u64> = None;
        let mut header_count: usize = 0;

        // Read header lines until the blank separator line.
        // The DAP base protocol allows multiple headers (e.g. Content-Type)
        // separated by \r\n, terminated by an empty \r\n line.
        //
        // Each header line is bounded to `MAX_DAP_HEADER_LINE_SIZE` bytes via
        // `take` to prevent a peer from exhausting memory by streaming bytes
        // without a `\n` terminator. The total number of headers is also
        // capped by `MAX_DAP_HEADER_COUNT`.
        loop {
            line_buffer.clear();
            let bytes_read = (&mut *input_buffer)
                .take(MAX_DAP_HEADER_LINE_SIZE as u64)
                .read_line(&mut line_buffer)
                .await?;

            if bytes_read == 0 {
                if header_count > 0 {
                    return Err(ProtocolError::IoError(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "unexpected EOF while reading headers",
                    )));
                }
                return Ok(None);
            }

            // If we hit the per-line cap without seeing `\n`, the line is
            // oversized. A *short* line without `\n` means the stream ended
            // mid-line; it is parsed like any other header line, and the next
            // read reports the EOF as unexpected.
            //
            // Note: DAP headers are ASCII in practice, but if the cap ever
            // splits a multi-byte UTF-8 sequence, `read_line` will surface
            // an `io::ErrorKind::InvalidData` rather than this oversize
            // error. Acceptable trade-off for the simpler implementation.
            // `bytes_read` cannot exceed `MAX_DAP_HEADER_LINE_SIZE` because of the
            // `take` cap above; equality means we filled the entire budget.
            if bytes_read == MAX_DAP_HEADER_LINE_SIZE && !line_buffer.ends_with('\n') {
                return Err(ProtocolError::HeaderParseError(format!(
                    "header line exceeds maximum length of {} bytes",
                    MAX_DAP_HEADER_LINE_SIZE
                )));
            }

            if line_buffer == "\r\n" || line_buffer == "\n" {
                break;
            }

            // Reject the (MAX+1)th non-empty header line; exactly
            // MAX_DAP_HEADER_COUNT headers are allowed.
            header_count += 1;
            if header_count > MAX_DAP_HEADER_COUNT {
                return Err(ProtocolError::HeaderParseError(format!(
                    "too many headers (limit: {})",
                    MAX_DAP_HEADER_COUNT
                )));
            }

            let trimmed = line_buffer.trim_end_matches(['\r', '\n']);

            // Use split_once(':') to handle header values containing colons.
            let Some((key, value)) = trimmed.split_once(':') else {
                return Err(ProtocolError::HeaderParseError(line_buffer));
            };

            // DAP base protocol headers are case-insensitive (inherited from RFC 822
            // / HTTP); some real-world adapters ship `content-length` lowercase or
            // with extra whitespace around the key.
            if key.trim().eq_ignore_ascii_case("content-length") {
                if content_length.is_some() {
                    return Err(ProtocolError::HeaderParseError(
                        "Duplicate Content-Length header".into(),
                    ));
                }
                let trimmed_val = value.trim();
                let parsed =
                    if !trimmed_val.is_empty() && trimmed_val.bytes().all(|b| b.is_ascii_digit()) {
                        trimmed_val.parse().ok()
                    } else {
                        None
                    };
                let Some(len) = parsed else {
                    return Err(ProtocolError::HeaderParseError(line_buffer));
                };
                content_length = Some(len);
            }
            // Other headers (e.g. Content-Type) are ignored per DAP spec.
        }

        let content_length = content_length.ok_or_else(|| {
            ProtocolError::HeaderParseError("Missing Content-Length header".into())
        })?;

        if content_length > MAX_SKIPPED_MESSAGE_SIZE {
            return Err(ProtocolError::HeaderParseError(format!(
                "Content-Length {} exceeds maximum allowed size of {} bytes",
                content_length, MAX_SKIPPED_MESSAGE_SIZE
            )));
        }
        if content_length > MAX_DAP_MESSAGE_SIZE {
            let dropped = oversized::read_past(input_buffer, content_length).await?;
            return Err(ProtocolError::MessageTooLarge(dropped));
        }

        let expected_len =
            usize::try_from(content_length).expect("should fit: at most MAX_DAP_MESSAGE_SIZE");
        // Cap initial allocation so a truncated header claiming up to MAX_DAP_MESSAGE_SIZE
        // does not eagerly allocate 10 MiB before body bytes arrive.
        let mut content = Vec::with_capacity(expected_len.min(64 * 1024));
        (&mut *input_buffer)
            .take(content_length)
            .read_to_end(&mut content)
            .await?;
        if content.len() != expected_len {
            return Err(ProtocolError::IoError(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!(
                    "unexpected EOF while reading message body: expected {} bytes, got {}",
                    expected_len,
                    content.len()
                ),
            )));
        }

        let content = std::str::from_utf8(content.as_slice())?;
        let message: Self = serde_json::from_str(content)?;

        Ok(Some(message))
    }

    pub fn to_value(&self) -> ProtocolResult<Value> {
        Ok(serde_json::to_value(self)?)
    }

    pub fn format(&self) -> ProtocolResult<Vec<u8>> {
        let json_bytes = serde_json::to_vec(self)?;

        // "Content-Length: \r\n\r\n" (20 bytes) + up to 10 digits for the length value
        let mut buf = Vec::with_capacity(32 + json_bytes.len());
        write!(buf, "Content-Length: {}\r\n\r\n", json_bytes.len())?;
        buf.extend_from_slice(&json_bytes);
        Ok(buf)
    }
}
