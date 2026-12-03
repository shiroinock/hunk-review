//! LSP over stdio. One request at a time, with the pipe I/O off the caller's thread.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::Child;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use lsp_types::{
    DidChangeWatchedFilesParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams, FileEvent,
    GotoDefinitionParams, Hover, HoverClientCapabilities, HoverParams, InitializeParams,
    InitializeResult, InitializedParams, MarkupKind, Position, TextDocumentIdentifier,
    TextDocumentItem, TextDocumentPositionParams, Uri, WorkspaceFolder,
};
use rustix::process::{Pid, test_kill_process_group};
use serde::Serialize;
use serde_json::{Value, json};

use super::hover::{self, HoverInfo};
use super::target::file_uri;
use crate::i18n::{t, t_args};
use crate::proc::{Command, Runner, kill_group, redact};

const DEFINITION_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HEADER: usize = 8192;
const MAX_CONTENT: usize = 64 * 1024 * 1024;

pub struct Client {
    child: Child,
    outgoing: Sender<Value>,
    replies: Receiver<Result<Value>>,
    connected: Arc<AtomicBool>,
    stop: Option<Arc<AtomicBool>>,
    next_id: u64,
    initialized: bool,
    stopped: bool,
}

impl Client {
    pub fn start(
        runner: &Runner,
        command: &Command,
        worktree: &Path,
        options: Option<Value>,
        initialize_timeout: Duration,
    ) -> Result<Self> {
        let root_uri = file_uri(worktree)?;
        let workspace_name = worktree
            .file_name()
            .unwrap_or(worktree.as_os_str())
            .to_string_lossy()
            .into_owned();
        let mut client = Self::spawn(runner, command)?;
        #[allow(deprecated)]
        let params = InitializeParams {
            process_id: Some(std::process::id()),
            root_uri: Some(root_uri.clone()),
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: root_uri,
                name: workspace_name,
            }]),
            initialization_options: options,
            capabilities: lsp_types::ClientCapabilities {
                text_document: Some(lsp_types::TextDocumentClientCapabilities {
                    hover: Some(HoverClientCapabilities {
                        content_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..InitializeParams::default()
        };
        let response = client.request("initialize", Some(params), initialize_timeout)?;
        serde_json::from_value::<InitializeResult>(response)
            .with_context(|| t("lsp_client.invalid_initialize"))?;
        client.notify("initialized", InitializedParams {})?;
        client.initialized = true;
        Ok(client)
    }

    fn spawn(runner: &Runner, command: &Command) -> Result<Self> {
        let mut child = runner.spawn_server(command)?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (outgoing, writes) = mpsc::channel();
        let (incoming, replies) = mpsc::channel();
        let connected = Arc::new(AtomicBool::new(true));
        let read_connected = Arc::clone(&connected);
        let write_connected = Arc::clone(&connected);
        let read_outgoing = outgoing.clone();
        let write_incoming = incoming.clone();

        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let packet = match read_frame(&mut reader) {
                    Ok(Some(packet)) => packet,
                    result => {
                        read_connected.store(false, Ordering::Relaxed);
                        let error = match result {
                            Err(err) => err.context(t("lsp_client.read")),
                            _ => anyhow::anyhow!(t("lsp_client.exited")),
                        };
                        let _ = incoming.send(Err(error));
                        break;
                    }
                };
                if let Some(method) = packet.get("method").and_then(Value::as_str) {
                    if let Some(id) = packet.get("id") {
                        let result = server_result(method, &packet);
                        let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                        if read_outgoing.send(reply).is_err() {
                            break;
                        }
                    }
                } else if packet.get("id").is_some() && incoming.send(Ok(packet)).is_err() {
                    break;
                }
            }
        });
        std::thread::spawn(move || {
            let mut stdin = stdin;
            for packet in writes {
                if let Err(error) = write_frame(&mut stdin, &packet) {
                    write_connected.store(false, Ordering::Relaxed);
                    let _ = write_incoming.send(Err(error.context(t("lsp_client.write"))));
                    break;
                }
            }
        });
        Ok(Self {
            child,
            outgoing,
            replies,
            connected,
            stop: runner.stop_flag(),
            next_id: 0,
            initialized: false,
            stopped: false,
        })
    }

    #[cfg(test)]
    pub(super) fn with_test_writer(
        runner: &Runner,
        command: &Command,
        outgoing: Sender<Value>,
    ) -> Result<Self> {
        let mut client = Self::spawn(runner, command)?;
        client.outgoing = outgoing;
        Ok(client)
    }

    pub fn is_running(&mut self) -> bool {
        self.is_connected() && matches!(self.reap_if_exited(), Ok(false))
    }

    fn reap_if_exited(&mut self) -> std::io::Result<bool> {
        if self.stopped {
            return Ok(true);
        }
        if self.child.try_wait()?.is_some() {
            // Check for descendants immediately after reaping. A later shutdown may
            // run after the group has disappeared and its ID has been reused.
            self.stopped = true;
            if test_kill_process_group(Pid::from_child(&self.child)).is_ok() {
                kill_group(&mut self.child);
            }
        }
        Ok(self.stopped)
    }

    pub(super) fn is_connected(&self) -> bool {
        !self.stopped && self.connected.load(Ordering::Relaxed)
    }

    pub fn did_open(&self, uri: Uri, language_id: &str, text: String) -> Result<()> {
        self.notify(
            "textDocument/didOpen",
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri,
                    language_id: language_id.into(),
                    version: 1,
                    text,
                },
            },
        )
    }

    pub fn did_close(&self, uri: Uri) -> Result<()> {
        self.notify(
            "textDocument/didClose",
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri },
            },
        )
    }

    pub fn did_change_watched_files(&self, changes: Vec<FileEvent>) -> Result<()> {
        self.notify(
            "workspace/didChangeWatchedFiles",
            DidChangeWatchedFilesParams { changes },
        )
    }

    pub fn definition(&mut self, uri: Uri, line: u32, utf16_character: u32) -> Result<Value> {
        self.request(
            "textDocument/definition",
            Some(GotoDefinitionParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri },
                    position: Position::new(line, utf16_character),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            }),
            DEFINITION_TIMEOUT,
        )
    }

    /// Returns no hover when cancelled. The callback is checked while waiting for the reply.
    pub fn hover(
        &mut self,
        uri: Uri,
        position: Position,
        timeout: Duration,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Option<HoverInfo>> {
        let reply = self.request_until(
            "textDocument/hover",
            Some(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri },
                    position,
                },
                work_done_progress_params: Default::default(),
            }),
            timeout,
            Some(cancelled),
        )?;
        let Some(reply) = reply else {
            return Ok(None);
        };
        let hover: Option<Hover> =
            serde_json::from_value(reply).with_context(|| t("lsp_client.invalid_hover"))?;
        Ok(hover.and_then(|hover| hover::format(hover.contents)))
    }

    /// Can wait up to 3 seconds. Do not call this on the UI thread.
    pub fn shutdown(&mut self) {
        if self.stopped {
            return;
        }
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        if self.initialized
            && self
                .request("shutdown", None::<()>, SHUTDOWN_TIMEOUT)
                .is_ok()
            && self
                .send(json!({ "jsonrpc": "2.0", "method": "exit" }))
                .is_ok()
        {
            while Instant::now() < deadline {
                match self.reap_if_exited() {
                    Ok(true) => return,
                    Ok(false) => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        }
        kill_group(&mut self.child);
        self.stopped = true;
    }

    fn request(
        &mut self,
        method: &str,
        params: Option<impl Serialize>,
        timeout: Duration,
    ) -> Result<Value> {
        Ok(self
            .request_until(method, params, timeout, None)?
            .expect("non-cancellable request"))
    }

    fn request_until(
        &mut self,
        method: &str,
        params: Option<impl Serialize>,
        timeout: Duration,
        mut cancelled: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<Option<Value>> {
        if cancelled.as_mut().is_some_and(|check| check()) {
            return Ok(None);
        }
        anyhow::ensure!(self.is_connected(), t("lsp_client.exited"));
        self.next_id += 1;
        let id = self.next_id;
        let mut packet = json!({ "jsonrpc": "2.0", "id": id, "method": method });
        if let Some(params) = params {
            packet["params"] = serde_json::to_value(params)?;
        }
        let deadline = Instant::now() + timeout;
        self.send(packet)?;
        loop {
            let now = Instant::now();
            if cancelled.as_mut().is_some_and(|check| check()) {
                let _ = self.notify("$/cancelRequest", json!({ "id": id }));
                return Ok(None);
            }
            // 終了要求が来ても、shutdown 自体には応答を待つ時間を与える。
            let stop = self.stop.as_ref().filter(|_| method != "shutdown");
            if stop.is_some_and(|stop| stop.load(Ordering::Acquire)) {
                let _ = self.notify("$/cancelRequest", json!({ "id": id }));
                bail!(t("proc.lsp_stopping"));
            }
            let left = deadline.saturating_duration_since(now);
            if left.is_zero() {
                let _ = self.notify("$/cancelRequest", json!({ "id": id }));
                bail!(t_args("lsp_client.timeout", &[("method", &method)]));
            }
            let wait = if cancelled.is_some() {
                left.min(Duration::from_millis(10))
            } else if stop.is_some() {
                left.min(Duration::from_millis(50))
            } else {
                left
            };
            let reply = match self.replies.recv_timeout(wait) {
                Ok(reply) => reply?,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!(t("lsp_client.exited")),
            };
            if reply.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if cancelled.as_mut().is_some_and(|check| check()) {
                let _ = self.notify("$/cancelRequest", json!({ "id": id }));
                return Ok(None);
            }
            if let Some(error) = reply.get("error").filter(|error| !error.is_null()) {
                let message = error.get("message").and_then(Value::as_str).unwrap_or("");
                bail!(t_args(
                    "lsp_client.failed",
                    &[("method", &method), ("message", &redact(message))]
                ));
            }
            return reply
                .get("result")
                .cloned()
                .map(Some)
                .with_context(|| t("lsp_client.missing_result"));
        }
    }

    fn notify(&self, method: &str, params: impl Serialize) -> Result<()> {
        let params = serde_json::to_value(params)?;
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    fn send(&self, packet: Value) -> Result<()> {
        self.outgoing
            .send(packet)
            .map_err(|_| anyhow::anyhow!(t("lsp_client.exited")))
    }
}

/// Can wait up to 3 seconds. Do not drop this client on the UI thread.
impl Drop for Client {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn server_result(method: &str, packet: &Value) -> Value {
    if method == "workspace/configuration" {
        let len = packet["params"]["items"].as_array().map_or(0, Vec::len);
        Value::Array(vec![Value::Null; len])
    } else {
        Value::Null
    }
}

fn read_frame(reader: &mut impl BufRead) -> Result<Option<Value>> {
    let mut content_length = None;
    let mut remaining = MAX_HEADER;
    loop {
        let mut line = String::new();
        let read = reader
            .by_ref()
            .take(remaining as u64)
            .read_line(&mut line)?;
        if read == 0 && remaining == MAX_HEADER {
            return Ok(None);
        }
        if read == 0 || !line.ends_with('\n') {
            bail!(t("lsp_client.truncated_header"));
        }
        remaining -= read;
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        let (name, value) = line
            .split_once(':')
            .with_context(|| t("lsp_client.invalid_header"))?;
        if name.eq_ignore_ascii_case("Content-Length") {
            let length: usize = value
                .trim()
                .parse()
                .with_context(|| t("lsp_client.invalid_length"))?;
            if length > MAX_CONTENT || content_length.replace(length).is_some() {
                bail!(t("lsp_client.invalid_length"));
            }
        }
    }
    let mut bytes = vec![0; content_length.with_context(|| t("lsp_client.missing_length"))?];
    reader.read_exact(&mut bytes)?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}

fn write_frame(writer: &mut impl Write, value: &Value) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

/// Converts a UTF-8 byte offset on one line to a UTF-16 code-unit offset.
pub fn utf8_to_utf16(line: &str, byte: usize) -> Option<u32> {
    u32::try_from(line.get(..byte)?.encode_utf16().count()).ok()
}

/// Converts a UTF-16 code-unit offset to a UTF-8 byte offset. Offsets inside a character fail.
pub fn utf16_to_utf8(line: &str, character: u32) -> Option<usize> {
    let mut remaining = character;
    for (byte, ch) in line.char_indices() {
        if remaining == 0 {
            return Some(byte);
        }
        remaining = remaining.checked_sub(ch.len_utf16() as u32)?;
    }
    (remaining == 0).then_some(line.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn requests_fail_after_the_eof_error_has_been_consumed() {
        crate::i18n::set_test_locale("ja");
        let dir = tempfile::tempdir().unwrap();
        let runner = Runner::with(None, &[], dir.path().into(), None);
        let command = Command::new("fake LSP", std::path::PathBuf::from("/bin/sh"))
            .args(["-c", "exec 1>&-; while IFS= read -r line; do :; done"]);
        let mut client = Client::spawn(&runner, &command).unwrap();

        // The server sends EOF on stdout but still reads stdin, keeping the writer alive.
        let eof = client.replies.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            eof.unwrap_err().to_string(),
            crate::i18n::test_messages::LSP_EXITED
        );
        assert!(!client.is_connected());
        let error = client
            .request("test", None::<()>, Duration::from_millis(100))
            .unwrap_err();
        assert_eq!(error.to_string(), crate::i18n::test_messages::LSP_EXITED);
        assert_eq!(client.next_id, 0);
    }

    #[test]
    fn reaping_the_server_leader_also_stops_its_remaining_child() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Runner::with(None, &[], dir.path().into(), None);
        let command = Command::new("fake LSP", std::path::PathBuf::from("/bin/sh")).args([
            "-c",
            "exec 3<&0; (while IFS= read -r line; do :; done) <&3 & exit 0",
        ]);
        let mut client = Client::spawn(&runner, &command).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while !client.reap_if_exited().unwrap() {
            assert!(Instant::now() < deadline, "server leader did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        client.shutdown();

        // The background child inherited the server's stdout. The reader sees EOF
        // only after it closes that pipe.
        assert!(
            client
                .replies
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn stdio_frames_count_bytes_and_keep_message_boundaries() {
        let mut buffer = Vec::new();
        let text = json!({ "text": "\u{3042}😀" });
        write_frame(&mut buffer, &text).unwrap();
        write_frame(&mut buffer, &Value::Null).unwrap();
        let mut reader = Cursor::new(buffer);
        assert_eq!(read_frame(&mut reader).unwrap(), Some(text));
        assert_eq!(read_frame(&mut reader).unwrap(), Some(Value::Null));
        assert_eq!(read_frame(&mut reader).unwrap(), None);
        assert!(read_frame(&mut Cursor::new(b"Content-Length: 5\r\n\r\nnull")).is_err());
    }

    #[test]
    fn utf16_offsets_count_surrogate_pairs() {
        let line = "\u{3042}😀z";
        for (byte, character) in [(0, 0), (3, 1), (7, 3), (8, 4)] {
            assert_eq!(utf8_to_utf16(line, byte), Some(character));
            assert_eq!(utf16_to_utf8(line, character), Some(byte));
        }
        assert_eq!(utf8_to_utf16(line, 4), None);
        assert_eq!(utf16_to_utf8(line, 2), None);
        assert_eq!(utf16_to_utf8(line, 5), None);
    }
}
