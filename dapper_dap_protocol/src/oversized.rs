// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Reading past a DAP message too large to parse, keeping only the fields that
//! say which message it was.

use indexmap::IndexMap;
use tokio::io::AsyncBufRead;
use tokio::io::AsyncBufReadExt;

use crate::data_types::Seq;
use crate::protocol::MAX_DAP_MESSAGE_SIZE;
use crate::protocol::Response;
use crate::responses::ResponseBody;
use crate::responses::UnknownResponseBody;

/// The longest top-level key or value [`EnvelopeScanner`] keeps. The fields it
/// looks for are far shorter, so a longer token is never one of them.
const MAX_TOKEN_LEN: usize = 256;

/// A message [`Message::read`](crate::protocol::Message::read) read past
/// without parsing it, because its body was over the size limit.
#[derive(Debug, Clone, PartialEq, Eq, derive_more::Display)]
#[display("a {length}-byte {kind}")]
pub struct DroppedMessage {
    /// The body's length in bytes, from its `Content-Length` header.
    pub length: u64,
    /// What the body's top-level fields said the message was.
    pub kind: DroppedKind,
}

/// What a dropped message's top-level fields said it was.
#[derive(Debug, Clone, PartialEq, Eq, derive_more::Display)]
pub enum DroppedKind {
    #[display("`{command}` request")]
    Request { command: String },
    #[display("`{command}` response")]
    Response { request_seq: Seq, command: String },
    #[display("`{event}` event")]
    Event { event: String },
    /// The body did not say what it was.
    #[display("message")]
    Unidentified,
}

impl DroppedMessage {
    /// The failed response that answers in place of a dropped response, so its
    /// request does not wait for an answer nobody will read.
    pub fn failed_response(&self) -> Option<Response> {
        let DroppedKind::Response {
            request_seq,
            command,
        } = &self.kind
        else {
            return None;
        };
        Some(Response {
            seq: Seq::default(),
            request_seq: *request_seq,
            success: false,
            message: Some(format!(
                "The debug adapter's `{command}` response was {} bytes, over the \
                 {MAX_DAP_MESSAGE_SIZE} bytes dapper reads in a message, so dapper dropped it. \
                 Ask for less output.",
                self.length
            )),
            body: ResponseBody::Unknown(UnknownResponseBody {
                command: command.clone(),
                body: None,
                extra: IndexMap::new(),
            }),
        })
    }
}

/// Read and discard a `length`-byte message body, keeping only what says which
/// message it was.
pub(crate) async fn read_past<R: AsyncBufRead + Unpin + ?Sized>(
    input: &mut R,
    length: u64,
) -> std::io::Result<DroppedMessage> {
    let mut scanner = EnvelopeScanner::default();
    let mut remaining = length;
    while remaining > 0 {
        let available = input.fill_buf().await?;
        if available.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF while reading past an oversized message",
            ));
        }
        let taken = available
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        scanner.feed(&available[..taken]);
        input.consume(taken);
        remaining -= taken as u64;
    }
    Ok(scanner.finish(length))
}

/// Follows a JSON body fed to it in pieces, keeping the top-level fields that
/// say which message it is and reading past everything else.
#[derive(Default)]
struct EnvelopeScanner {
    /// Nesting depth outside strings: 1 inside the top-level object.
    depth: usize,
    /// The top-level object has ended, or the body is not an object.
    done: bool,
    in_string: bool,
    escaped: bool,
    /// Inside the top-level object, whether the next token is a key.
    expecting_key: bool,
    /// The field the value being read belongs to, if one the scanner keeps.
    field: Option<Field>,
    /// The top-level key or value being read.
    token: Token,
    fields: Fields,
}

#[derive(Default)]
enum Token {
    #[default]
    None,
    Kept(Vec<u8>),
    /// Longer than [`MAX_TOKEN_LEN`].
    TooLong,
}

#[derive(Clone, Copy, strum::EnumString)]
#[strum(serialize_all = "snake_case")]
enum Field {
    Type,
    RequestSeq,
    Command,
    Event,
}

/// The raw JSON value of each field the scanner keeps.
#[derive(Default)]
struct Fields {
    type_: Option<Vec<u8>>,
    request_seq: Option<Vec<u8>>,
    command: Option<Vec<u8>>,
    event: Option<Vec<u8>>,
}

impl Fields {
    fn slot(&mut self, field: Field) -> &mut Option<Vec<u8>> {
        match field {
            Field::Type => &mut self.type_,
            Field::RequestSeq => &mut self.request_seq,
            Field::Command => &mut self.command,
            Field::Event => &mut self.event,
        }
    }
}

impl EnvelopeScanner {
    fn feed(&mut self, mut bytes: &[u8]) {
        while !self.done {
            bytes = self.skip_nested(bytes);
            let Some((&byte, rest)) = bytes.split_first() else {
                return;
            };
            self.step(byte);
            bytes = rest;
        }
    }

    /// Inside a nested value only quotes, escapes and brackets can change what
    /// the scanner keeps, so it jumps to the next one.
    fn skip_nested<'a>(&self, bytes: &'a [u8]) -> &'a [u8] {
        if self.depth < 2 || self.escaped {
            return bytes;
        }
        let next = if self.in_string {
            bytes.iter().position(|&b| b == b'"' || b == b'\\')
        } else {
            bytes
                .iter()
                .position(|&b| matches!(b, b'"' | b'{' | b'}' | b'[' | b']'))
        };
        next.map_or(&[], |i| &bytes[i..])
    }

    fn step(&mut self, byte: u8) {
        if self.in_string {
            self.keep(byte);
            if self.escaped {
                self.escaped = false;
            } else if byte == b'\\' {
                self.escaped = true;
            } else if byte == b'"' {
                self.in_string = false;
                self.end_token();
            }
            return;
        }
        match byte {
            b' ' | b'\t' | b'\n' | b'\r' => self.end_token(),
            b'{' if self.depth == 0 => {
                self.depth = 1;
                self.expecting_key = true;
            }
            _ if self.depth == 0 => self.done = true,
            b'"' => {
                self.in_string = true;
                self.start_token();
                self.keep(byte);
            }
            b'{' | b'[' => {
                self.end_token();
                // An object or array is no text, and replaces an earlier value of its field as
                // it would in a full parse.
                if self.depth == 1
                    && let Some(field) = self.field.take()
                {
                    *self.fields.slot(field) = None;
                }
                self.depth += 1;
            }
            b'}' | b']' => {
                self.end_token();
                self.depth -= 1;
                self.done = self.depth == 0;
            }
            b':' => {
                self.end_token();
                if self.depth == 1 {
                    self.expecting_key = false;
                }
            }
            b',' => {
                self.end_token();
                if self.depth == 1 {
                    self.expecting_key = true;
                }
            }
            _ => {
                if matches!(self.token, Token::None) {
                    self.start_token();
                }
                self.keep(byte);
            }
        }
    }

    fn start_token(&mut self) {
        if self.depth == 1 {
            self.token = Token::Kept(Vec::new());
        }
    }

    fn keep(&mut self, byte: u8) {
        if let Token::Kept(raw) = &mut self.token {
            if raw.len() < MAX_TOKEN_LEN {
                raw.push(byte);
            } else {
                self.token = Token::TooLong;
            }
        }
    }

    fn end_token(&mut self) {
        let raw = match std::mem::take(&mut self.token) {
            Token::None => return,
            Token::Kept(raw) => Some(raw),
            Token::TooLong => None,
        };
        if self.expecting_key {
            self.field = raw
                .and_then(|raw| serde_json::from_slice::<String>(&raw).ok())
                .and_then(|key| key.parse().ok());
        } else if let Some(field) = self.field.take() {
            *self.fields.slot(field) = raw;
        }
    }

    fn finish(self, length: u64) -> DroppedMessage {
        let Fields {
            type_,
            request_seq,
            command,
            event,
        } = self.fields;
        let text = |raw: Option<Vec<u8>>| raw.and_then(|raw| serde_json::from_slice(&raw).ok());
        let kind = match text(type_).as_deref() {
            Some("request") => text(command).map(|command| DroppedKind::Request { command }),
            Some("response") => request_seq
                .and_then(|raw| serde_json::from_slice(&raw).ok())
                .zip(text(command))
                .map(|(request_seq, command)| DroppedKind::Response {
                    request_seq,
                    command,
                }),
            Some("event") => text(event).map(|event| DroppedKind::Event { event }),
            _ => None,
        };
        DroppedMessage {
            length,
            kind: kind.unwrap_or(DroppedKind::Unidentified),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    const BODIES: &[&str] = &[
        // lldb-dap sorts keys, so the body comes before the fields that name it.
        r#"{"body":{"result":"a \"quoted\" {brace} [bracket] \\ and \\\" end","variablesReference":0},"command":"evaluate","request_seq":42,"seq":100,"success":true,"type":"response"}"#,
        r#"{"seq":3,"type":"response","request_seq":2,"success":true,"command":"threads","body":{"threads":[{"id":1,"name":"MainThread"}]}}"#,
        r#"{"body":{"type":"event","command":"decoy","request_seq":9,"nested":[{"command":"decoy"},["type","request"]]},"type":"response","command":"variables","request_seq":5}"#,
        r#"{"t\u0079pe":"response","command":"ev\u0061luate","request_seq":7,"seq":8}"#,
        "{ \"type\" :\t\"event\" ,\r\n \"event\" : \"output\" , \"body\" : { \"output\" : \"a\\nb\" } }",
        r#"{"seq":4,"type":"request","command":"runInTerminal","arguments":{"args":["sh","-c","echo \"}\""]}}"#,
        r#"{"a\"b":1,"type":"event","event":"output","body":{"output":"\\"}}"#,
        r#"{"type":{"x":1},"command":["evaluate"],"request_seq":[1]}"#,
        r#"{"command":"first","command":"second","type":"response","request_seq":1}"#,
        r#"{"type":"response","request_seq":1,"command":"evaluate","type":["x"]}"#,
        r#"{"type":"response","request_seq":1e2,"command":"evaluate"}"#,
        r#"{"type":"response","command":"evaluate"}"#,
        r#"{"type":"custom","command":"evaluate","request_seq":1}"#,
        r#"[{"type":"response","request_seq":1,"command":"evaluate"}]"#,
        r#""a string""#,
        "{}",
    ];

    /// What the scanner should find, from parsing the whole body.
    fn parsed(body: &str) -> DroppedKind {
        let value: Value = serde_json::from_str(body).expect("test bodies are valid JSON");
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        let kind = match text("type").as_deref() {
            Some("request") => text("command").map(|command| DroppedKind::Request { command }),
            Some("response") => value
                .get("request_seq")
                .and_then(Value::as_i64)
                .zip(text("command"))
                .map(|(seq, command)| DroppedKind::Response {
                    request_seq: Seq(seq),
                    command,
                }),
            Some("event") => text("event").map(|event| DroppedKind::Event { event }),
            _ => None,
        };
        kind.unwrap_or(DroppedKind::Unidentified)
    }

    fn scan(pieces: impl IntoIterator<Item = impl AsRef<[u8]>>) -> DroppedKind {
        let mut scanner = EnvelopeScanner::default();
        let mut length = 0;
        for piece in pieces {
            length += piece.as_ref().len() as u64;
            scanner.feed(piece.as_ref());
        }
        scanner.finish(length).kind
    }

    #[test]
    fn finds_what_parsing_the_whole_body_finds_however_it_is_split() {
        for body in BODIES {
            let expected = parsed(body);
            for size in 1..=body.len() {
                assert_eq!(
                    scan(body.as_bytes().chunks(size)),
                    expected,
                    "{body} fed in {size}-byte pieces"
                );
            }
        }
    }

    #[test]
    fn reads_only_the_first_top_level_object() {
        let body = r#"{"type":"event","event":"output"} {"type":"response","request_seq":1,"command":"evaluate"}"#;

        assert_eq!(
            scan([body]),
            DroppedKind::Event {
                event: "output".to_owned()
            }
        );
    }

    #[test]
    fn ignores_keys_and_values_too_long_to_be_the_fields_it_keeps() {
        let long = "x".repeat(MAX_TOKEN_LEN + 1);
        let long_key = format!(r#"{{"{long}":"y","type":"event","event":"output"}}"#);
        let long_command = format!(r#"{{"type":"response","request_seq":1,"command":"{long}"}}"#);

        assert_eq!(
            scan([long_key]),
            DroppedKind::Event {
                event: "output".to_owned()
            }
        );
        assert_eq!(scan([long_command]), DroppedKind::Unidentified);
    }

    #[test]
    fn keeps_the_fields_before_a_body_cuts_off() {
        let body =
            r#"{"type":"response","request_seq":3,"command":"evaluate","body":{"result":"tru"#;

        assert_eq!(
            scan([body]),
            DroppedKind::Response {
                request_seq: Seq(3),
                command: "evaluate".to_owned()
            }
        );
    }

    #[test]
    fn survives_malformed_bodies() {
        for body in [
            "}}]]{{",
            r#"{"type":}"#,
            r#"{:::,,,"type""#,
            "{\"\\",
            "",
            "{",
        ] {
            assert_eq!(scan([body]), DroppedKind::Unidentified, "{body:?}");
        }
    }

    #[test]
    fn a_dropped_response_fails_its_request() {
        let dropped = DroppedMessage {
            length: 2_004_687_058,
            kind: DroppedKind::Response {
                request_seq: Seq(42),
                command: "evaluate".to_owned(),
            },
        };

        let response = dropped
            .failed_response()
            .expect("a dropped response has a stand-in");

        assert_eq!(response.request_seq, Seq(42));
        assert!(!response.success);
        assert_eq!(response.command_name(), "evaluate");
        assert_eq!(
            response.error_message(),
            "The debug adapter's `evaluate` response was 2004687058 bytes, over the 10485760 \
             bytes dapper reads in a message, so dapper dropped it. Ask for less output."
        );
    }

    #[test]
    fn only_a_dropped_response_has_a_stand_in() {
        for kind in [
            DroppedKind::Request {
                command: "runInTerminal".to_owned(),
            },
            DroppedKind::Event {
                event: "output".to_owned(),
            },
            DroppedKind::Unidentified,
        ] {
            let dropped = DroppedMessage { length: 1, kind };
            assert_eq!(dropped.failed_response(), None, "{dropped}");
        }
    }
}
