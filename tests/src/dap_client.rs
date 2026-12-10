// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::io::BufRead;
use std::io::BufReader;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::process::Child;
use std::process::ChildStdout;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::mpsc::Sender;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use debugserver_types::Event;
use debugserver_types::ProtocolMessage;
use debugserver_types::Response;

/// A dummy client to use for testing. This serves as a mock for VS code itself.
pub struct DapClient {
    child: Child,
    unread_responses: Receiver<Response>,
    unread_events: Receiver<Event>,
    _read_message_in_background: JoinHandle<()>,
}

impl DapClient {
    pub fn new_with_command(mut cmd: Command) -> Result<Self> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("Failed to spawn DAP server:")?;

        let (send_response, read_response): (Sender<Response>, Receiver<Response>) =
            mpsc::channel();
        let (send_event, read_event): (Sender<Event>, Receiver<Event>) = mpsc::channel();

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("Failed to take dap server stdout"))?;
        let handler = thread::spawn(move || {
            read_messages(stdout, send_response, send_event);
        });

        let dap_client = DapClient {
            child,
            unread_responses: read_response,
            unread_events: read_event,
            _read_message_in_background: handler,
        };

        Ok(dap_client)
    }

    pub fn send(&mut self, message: String) -> Result<()> {
        self.child
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!("Error writing to server"))?
            .write_all(to_base_protocol(message)?.as_bytes())?;
        Ok(())
    }

    pub fn read_response(&mut self) -> Result<Response> {
        self.unread_responses
            .recv()
            .context("Failed to receive a response")
    }

    pub fn read_response_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Response, RecvTimeoutError> {
        self.unread_responses.recv_timeout(timeout)
    }

    pub fn read_event(&mut self) -> Result<Event> {
        self.unread_events
            .recv()
            .context("Failed to receive an event")
    }

    pub fn read_event_timeout(&mut self, timeout: Duration) -> Result<Event, RecvTimeoutError> {
        self.unread_events.recv_timeout(timeout)
    }

    pub fn kill(&mut self) -> Result<()> {
        match self.child.kill() {
            Ok(()) => {
                self.child
                    .wait()
                    .context("Failed to wait for killed child process")?;
                Ok(())
            }
            Err(error) if error.kind() == ErrorKind::InvalidInput => {
                let _ = self.child.wait();
                anyhow::bail!("Child process has already exited");
            }
            Err(error) => Err(error).context("Failed to kill child process"),
        }
    }
}

impl Drop for DapClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Loop through stdout content, parse it into event or responses and send them to the right channel.
fn read_messages(
    stdout: ChildStdout,
    response_sender: Sender<Response>,
    event_sender: Sender<Event>,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        match read_dap_message(&mut reader) {
            Ok(Some(msg)) => {
                let result = parse_and_send(&msg, &response_sender, &event_sender);
                if let Err(e) = result {
                    eprintln!("Failed to parse and send message: {:?}", e);
                }
            }
            Ok(None) => {
                eprintln!("Reached EOF on DAP stdout. Exiting loop.");
                return;
            }
            Err(e) => {
                eprintln!("Failed to read message: {:?}", e);
                return;
            }
        }
    }
}

fn parse_and_send(
    msg: &str,
    response_sender: &Sender<Response>,
    event_sender: &Sender<Event>,
) -> Result<()> {
    match serde_json::from_str::<ProtocolMessage>(msg) {
        Ok(ProtocolMessage {
            seq: _,
            type_: ref t,
        }) if t == "response" => {
            let response = serde_json::from_str::<Response>(msg)?;
            response_sender.send(response)?;
            Ok(())
        }
        Ok(ProtocolMessage {
            seq: _,
            type_: ref t,
        }) if t == "event" => {
            let event = serde_json::from_str::<Event>(msg)?;
            event_sender.send(event)?;
            Ok(())
        }
        Ok(message) => Err(anyhow!(format!(
            "Invalid message type {}. Only response and event types are supported",
            message.type_
        ))),
        Err(e) => Err(anyhow!(format!(
            "Failed to parse message. Couldn't parse {}. Error: {:?}",
            msg, e
        ))),
    }
}

fn read_dap_message<R>(reader: &mut BufReader<R>) -> Result<Option<String>>
where
    R: Read,
{
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    let mut saw_header = false;

    loop {
        line.clear();
        let nbytes = reader.read_line(&mut line)?;
        if nbytes == 0 {
            if !saw_header {
                return Ok(None);
            }
            anyhow::bail!("Unexpected EOF while reading DAP headers");
        }
        let Some(trimmed) = line.strip_suffix("\r\n") else {
            anyhow::bail!("DAP header line missing \\r\\n terminator: {line:?}");
        };
        if trimmed.is_empty() {
            break;
        }
        saw_header = true;
        let Some((name, value)) = trimmed.split_once(':') else {
            anyhow::bail!("Malformed DAP header line: {trimmed:?}");
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let parsed: usize = value
                .trim()
                .parse()
                .with_context(|| format!("Invalid Content-Length header: {value:?}"))?;
            content_length = Some(parsed);
        }
    }

    let len = content_length.ok_or_else(|| anyhow!("Missing Content-Length header"))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    String::from_utf8(body)
        .context("DAP message body is not valid UTF-8")
        .map(Some)
}

fn to_base_protocol(content: String) -> Result<String> {
    let mut ret = format!("Content-Length: {}\r\n\r\n", content.len());
    ret.push_str(&content);
    Ok(ret)
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;
    use std::io::Cursor;
    use std::sync::mpsc;

    use debugserver_types::Event;
    use debugserver_types::Response;
    use serde_json::Value;
    use serde_json::json;

    use super::parse_and_send;
    use super::read_dap_message;
    use super::to_base_protocol;

    #[test]
    fn test_parse_and_send() {
        let (response_sender, response_receiver) = mpsc::channel::<Response>();
        let (event_sender, event_receiver) = mpsc::channel::<Event>();

        let response_msg = r#"{"body":{"supportsConfigurationDoneRequest":true,"supportsFunctionBreakpoints":true},"command":"initialize","request_seq":1,"seq":0,"success":true,"type":"response"}"#;
        parse_and_send(response_msg, &response_sender, &event_sender)
            .expect("Valid response. Expected not to fail.");
        assert!(
            response_receiver.try_recv().is_ok(),
            "Expected to receive a response"
        );
        assert!(
            event_receiver.try_recv().is_err(),
            "Not expected to receive an event"
        );

        let event_msg = r#"{"event":"initialized","seq":0,"type":"event"}"#;
        parse_and_send(event_msg, &response_sender, &event_sender)
            .expect("Valid event. Expected not to fail.");
        assert!(
            response_receiver.try_recv().is_err(),
            "Not expected to receive a response"
        );
        assert!(
            event_receiver.try_recv().is_ok(),
            "Expected to receive an event"
        );

        let msg = r#"invalid message"#;
        let r = parse_and_send(msg, &response_sender, &event_sender);
        assert!(r.is_err(), "Reading an invalid message, expecting a error");
        assert!(
            response_receiver.try_recv().is_err(),
            "Not expected to receive a response"
        );
        assert!(
            event_receiver.try_recv().is_err(),
            "Not expected to receive an event"
        );
    }

    #[test]
    fn test_read_dap_message_valid_message() -> anyhow::Result<()> {
        let body = json!({
          "body": {
            "supportsConfigurationDoneRequest": true,
            "supportsFunctionBreakpoints": true
          },
          "command": "initialize",
          "request_seq": 1,
          "seq": 0,
          "success": true,
          "type": "response"
        });
        let msg = to_base_protocol(body.to_string()).expect("Valid body, expected not to fail");
        let cursor = Cursor::new(msg.as_bytes().to_vec());
        let mut buffer = BufReader::new(cursor);

        let msg = read_dap_message::<Cursor<Vec<u8>>>(&mut buffer)?;

        assert_eq!(
            body,
            serde_json::from_str::<Value>(&msg.unwrap()).expect("Valid body. Expected not to fail")
        );
        Ok(())
    }

    #[test]
    fn test_read_dap_message_invalid_message() {
        let msg = "Content-Length: 123\r\n\r\n{\"Wrong size\":\"this should fail\"}";
        let cursor = Cursor::new(msg.as_bytes().to_vec());
        let mut buffer = BufReader::new(cursor);

        let result = read_dap_message::<Cursor<Vec<u8>>>(&mut buffer);

        assert!(result.is_err());
    }

    #[test]
    fn test_read_dap_message_multi_header_and_eof() -> anyhow::Result<()> {
        let first = json!({"event": "initialized", "seq": 1, "type": "event"}).to_string();
        let second = json!({"event": "stopped", "seq": 2, "type": "event"}).to_string();
        let stream = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\n\
             Content-Length: {}\r\n\r\n{first}\
             content-length: {}\r\n\
             Content-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n{second}",
            first.len(),
            second.len(),
        );
        let mut buffer = BufReader::new(Cursor::new(stream.into_bytes()));

        assert_eq!(
            read_dap_message(&mut buffer)?.as_deref(),
            Some(first.as_str())
        );
        assert_eq!(
            read_dap_message(&mut buffer)?.as_deref(),
            Some(second.as_str())
        );
        assert_eq!(read_dap_message(&mut buffer)?, None);
        Ok(())
    }

    #[test]
    fn test_read_dap_message_rejects_malformed_headers() {
        for invalid in [
            "Content-Type: application/vscode-jsonrpc\r\n\r\n{}",
            "Content-Length: 2\n\n{}",
            "Content-Length: 2\r\n",
            "NotAHeader\r\n\r\n{}",
        ] {
            let mut buffer = BufReader::new(Cursor::new(invalid.as_bytes().to_vec()));
            assert!(
                read_dap_message(&mut buffer).is_err(),
                "expected error for malformed headers: {invalid:?}"
            );
        }
    }
}
