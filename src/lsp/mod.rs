use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::str::FromStr;

use lsp_types::{
    ClientCapabilities, DiagnosticSeverity, DidChangeTextDocumentParams,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
    GotoDefinitionParams, GotoDefinitionResponse, Hover, HoverClientCapabilities, HoverContents,
    HoverParams, InitializeParams, InitializedParams, MarkupContent, Position,
    PublishDiagnosticsParams, TextDocumentContentChangeEvent, TextDocumentIdentifier,
    TextDocumentItem, TextDocumentPositionParams, TextDocumentSyncClientCapabilities,
    TextDocumentSyncKind, Uri, VersionedTextDocumentIdentifier, WorkspaceFolder,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::config::{LspServerConfig, executable_on_path};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiagSeverity {
    Error,
    Warning,
    Info,
    Hint,
}

impl DiagSeverity {
    pub fn sign(self) -> &'static str {
        match self {
            Self::Error => "E",
            Self::Warning => "W",
            Self::Info => "I",
            Self::Hint => "H",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorDiagnostic {
    pub line: usize,
    pub col: usize,
    pub severity: DiagSeverity,
    pub message: String,
}

#[derive(Debug, Clone)]
pub enum LspEvent {
    Diagnostics {
        path: PathBuf,
        items: Vec<EditorDiagnostic>,
    },
    GotoDefinition {
        path: PathBuf,
        line: usize,
        col: usize,
    },
    Hover {
        title: String,
        content: String,
    },
    Status(String),
    Error(String),
}

enum ClientCmd {
    Notify {
        method: &'static str,
        params: Value,
    },
    Request {
        method: &'static str,
        params: Value,
        kind: PendingRequestKind,
    },
    Shutdown,
}

#[derive(Debug, Clone, Copy)]
enum PendingRequestKind {
    Initialize,
    Definition,
    Hover,
}

struct RunningClient {
    cmd_tx: mpsc::UnboundedSender<ClientCmd>,
    doc_versions: HashMap<PathBuf, i32>,
}

pub struct LspManager {
    servers: HashMap<String, LspServerConfig>,
    clients: HashMap<(String, PathBuf), RunningClient>,
    open_file_owner: HashMap<PathBuf, (String, PathBuf)>,
    event_tx: mpsc::UnboundedSender<LspEvent>,
}

impl LspManager {
    pub fn new(
        servers: HashMap<String, LspServerConfig>,
        event_tx: mpsc::UnboundedSender<LspEvent>,
    ) -> Self {
        Self {
            servers,
            clients: HashMap::new(),
            open_file_owner: HashMap::new(),
            event_tx,
        }
    }

    pub fn sync_config(&mut self, servers: HashMap<String, LspServerConfig>) {
        self.servers = servers;
    }

    fn match_server(&self, path: &Path) -> Option<(String, LspServerConfig)> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        for (lang, cfg) in &self.servers {
            if cfg.extensions.iter().any(|e| e == &ext) {
                return Some((lang.clone(), cfg.clone()));
            }
        }
        None
    }

    fn resolve_root(path: &Path, markers: &[String], project_root: Option<&Path>) -> PathBuf {
        let start_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let canon = std::fs::canonicalize(start_dir).unwrap_or_else(|_| start_dir.to_path_buf());
        let mut cur = canon.as_path();
        loop {
            for marker in markers {
                if cur.join(marker).exists() {
                    return cur.to_path_buf();
                }
            }
            match cur.parent() {
                Some(parent) if parent != cur => cur = parent,
                _ => break,
            }
        }
        project_root
            .map(Path::to_path_buf)
            .unwrap_or(canon)
    }

    pub fn did_open(&mut self, path: &Path, text: String, project_root: Option<&Path>) {
        let Some((lang, cfg)) = self.match_server(path) else {
            return;
        };
        if cfg.cmd.is_empty() || !executable_on_path(&cfg.cmd[0]) {
            return;
        }
        let canon_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let Some(uri) = path_to_uri(&canon_path) else {
            return;
        };
        let root = Self::resolve_root(&canon_path, &cfg.root_markers, project_root);
        let key = (lang.clone(), root.clone());

        if !self.clients.contains_key(&key) {
            let Some(client) = spawn_lsp_client(
                lang.clone(),
                cfg.cmd.clone(),
                root.clone(),
                self.event_tx.clone(),
            ) else {
                return;
            };
            self.clients.insert(key.clone(), client);
        }

        if let Some(client) = self.clients.get_mut(&key) {
            let version = 1;
            client.doc_versions.insert(canon_path.clone(), version);
            self.open_file_owner.insert(canon_path, key);

            let params = DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri,
                    language_id: language_id_for_path(path, &lang),
                    version,
                    text,
                },
            };
            if let Ok(val) = serde_json::to_value(params) {
                let _ = client.cmd_tx.send(ClientCmd::Notify {
                    method: "textDocument/didOpen",
                    params: val,
                });
            }
        }
    }

    pub fn did_change(&mut self, path: &Path, text: String) {
        let canon_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let Some(key) = self.open_file_owner.get(&canon_path).cloned() else {
            return;
        };
        let Some(client) = self.clients.get_mut(&key) else {
            return;
        };
        let Some(uri) = path_to_uri(&canon_path) else {
            return;
        };
        let version = client
            .doc_versions
            .entry(canon_path)
            .and_modify(|v| *v += 1)
            .or_insert(2);
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri,
                version: *version,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text,
            }],
        };
        if let Ok(val) = serde_json::to_value(params) {
            let _ = client.cmd_tx.send(ClientCmd::Notify {
                method: "textDocument/didChange",
                params: val,
            });
        }
    }

    pub fn did_save(&mut self, path: &Path, text: String) {
        let canon_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let Some(key) = self.open_file_owner.get(&canon_path).cloned() else {
            return;
        };
        let Some(client) = self.clients.get(&key) else {
            return;
        };
        let Some(uri) = path_to_uri(&canon_path) else {
            return;
        };
        let params = DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri },
            text: Some(text),
        };
        if let Ok(val) = serde_json::to_value(params) {
            let _ = client.cmd_tx.send(ClientCmd::Notify {
                method: "textDocument/didSave",
                params: val,
            });
        }
    }

    pub fn did_close(&mut self, path: &Path) {
        let canon_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let Some(key) = self.open_file_owner.remove(&canon_path) else {
            return;
        };
        let Some(client) = self.clients.get_mut(&key) else {
            return;
        };
        client.doc_versions.remove(&canon_path);
        let Some(uri) = path_to_uri(&canon_path) else {
            return;
        };
        let params = DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri },
        };
        if let Ok(val) = serde_json::to_value(params) {
            let _ = client.cmd_tx.send(ClientCmd::Notify {
                method: "textDocument/didClose",
                params: val,
            });
        }
    }

    pub fn request_definition(&mut self, path: &Path, line: usize, col: usize) -> bool {
        let canon_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let Some(key) = self.open_file_owner.get(&canon_path).cloned() else {
            return false;
        };
        let Some(client) = self.clients.get(&key) else {
            return false;
        };
        let Some(uri) = path_to_uri(&canon_path) else {
            return false;
        };
        let params = GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(line as u32, col as u32),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        if let Ok(val) = serde_json::to_value(params) {
            return client
                .cmd_tx
                .send(ClientCmd::Request {
                    method: "textDocument/definition",
                    params: val,
                    kind: PendingRequestKind::Definition,
                })
                .is_ok();
        }
        false
    }

    pub fn request_hover(&mut self, path: &Path, line: usize, col: usize) -> bool {
        let canon_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let Some(key) = self.open_file_owner.get(&canon_path).cloned() else {
            return false;
        };
        let Some(client) = self.clients.get(&key) else {
            return false;
        };
        let Some(uri) = path_to_uri(&canon_path) else {
            return false;
        };
        let params = HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(line as u32, col as u32),
            },
            work_done_progress_params: Default::default(),
        };
        if let Ok(val) = serde_json::to_value(params) {
            return client
                .cmd_tx
                .send(ClientCmd::Request {
                    method: "textDocument/hover",
                    params: val,
                    kind: PendingRequestKind::Hover,
                })
                .is_ok();
        }
        false
    }

    pub fn shutdown_all(&mut self) {
        for (_, client) in self.clients.drain() {
            let _ = client.cmd_tx.send(ClientCmd::Shutdown);
        }
        self.open_file_owner.clear();
    }
}

impl Drop for LspManager {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

fn spawn_lsp_client(
    lang: String,
    cmd: Vec<String>,
    root: PathBuf,
    event_tx: mpsc::UnboundedSender<LspEvent>,
) -> Option<RunningClient> {
    let mut command = Command::new(&cmd[0]);
    if cmd.len() > 1 {
        command.args(&cmd[1..]);
    }
    command
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(err) => {
            let _ = event_tx.send(LspEvent::Error(format!("LSP '{lang}' spawn failed: {err}")));
            return None;
        }
    };

    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ClientCmd>();
    let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();

    // Dedicated writer task.
    tokio::spawn(async move {
        while let Some(frame) = write_rx.recv().await {
            if stdin.write_all(frame.as_bytes()).await.is_err() {
                break;
            }
            if stdin.flush().await.is_err() {
                break;
            }
        }
    });

    // Coordinator task: manages LSP handshake, queues messages until initialized,
    // reads server stdout responses/notifications, and forwards `LspEvent`s.
    let lang_for_task = lang.clone();
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut next_id: i64 = 1;
        let mut pending: HashMap<i64, PendingRequestKind> = HashMap::new();
        let mut initialized = false;
        let mut queued_until_init: Vec<ClientCmd> = Vec::new();

        // Send LSP `initialize` request immediately.
        let root_uri = path_to_uri(&root);
        let root_name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "workspace".to_string());
        let init_params = InitializeParams {
            process_id: Some(std::process::id()),
            workspace_folders: root_uri.map(|uri| {
                vec![WorkspaceFolder {
                    uri,
                    name: root_name,
                }]
            }),
            capabilities: ClientCapabilities {
                text_document: Some(lsp_types::TextDocumentClientCapabilities {
                    synchronization: Some(TextDocumentSyncClientCapabilities {
                        did_save: Some(true),
                        ..Default::default()
                    }),
                    hover: Some(HoverClientCapabilities {
                        content_format: Some(vec![
                            lsp_types::MarkupKind::PlainText,
                            lsp_types::MarkupKind::Markdown,
                        ]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };

        let init_id = next_id;
        next_id += 1;
        pending.insert(init_id, PendingRequestKind::Initialize);
        let init_msg = json!({
            "jsonrpc": "2.0",
            "id": init_id,
            "method": "initialize",
            "params": init_params,
        });
        let _ = write_tx.send(encode_jsonrpc_message(&init_msg));
        let _ = event_tx.send(LspEvent::Status(format!("LSP: starting {lang_for_task}...")));

        let send_cmd = |cmd: ClientCmd,
                        next_id: &mut i64,
                        pending: &mut HashMap<i64, PendingRequestKind>,
                        write_tx: &mpsc::UnboundedSender<String>| {
            match cmd {
                ClientCmd::Notify { method, params } => {
                    let msg = json!({
                        "jsonrpc": "2.0",
                        "method": method,
                        "params": params,
                    });
                    let _ = write_tx.send(encode_jsonrpc_message(&msg));
                }
                ClientCmd::Request {
                    method,
                    params,
                    kind,
                } => {
                    let id = *next_id;
                    *next_id += 1;
                    pending.insert(id, kind);
                    let msg = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": method,
                        "params": params,
                    });
                    let _ = write_tx.send(encode_jsonrpc_message(&msg));
                }
                ClientCmd::Shutdown => {}
            }
        };

        loop {
            tokio::select! {
                maybe_cmd = cmd_rx.recv() => {
                    match maybe_cmd {
                        None | Some(ClientCmd::Shutdown) => {
                            let id = next_id;
                            let shutdown = json!({ "jsonrpc": "2.0", "id": id, "method": "shutdown", "params": Value::Null });
                            let _ = write_tx.send(encode_jsonrpc_message(&shutdown));
                            let exit = json!({ "jsonrpc": "2.0", "method": "exit" });
                            let _ = write_tx.send(encode_jsonrpc_message(&exit));
                            break;
                        }
                        Some(cmd) => {
                            if initialized {
                                send_cmd(cmd, &mut next_id, &mut pending, &write_tx);
                            } else {
                                queued_until_init.push(cmd);
                            }
                        }
                    }
                }
                msg_res = read_jsonrpc_message(&mut reader) => {
                    let Ok(Some(msg)) = msg_res else {
                        break;
                    };

                    // Server-to-client request (has both `id` and `method`): reply null so server never blocks.
                    if msg.get("id").is_some() && msg.get("method").is_some() {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": Value::Null,
                        });
                        let _ = write_tx.send(encode_jsonrpc_message(&reply));
                        continue;
                    }

                    // Response to one of our requests.
                    if let Some(id) = msg.get("id").and_then(Value::as_i64)
                        && let Some(kind) = pending.remove(&id)
                    {
                        match kind {
                            PendingRequestKind::Initialize => {
                                initialized = true;
                                let init_notif = json!({
                                    "jsonrpc": "2.0",
                                    "method": "initialized",
                                    "params": InitializedParams {},
                                });
                                let _ = write_tx.send(encode_jsonrpc_message(&init_notif));
                                for queued in queued_until_init.drain(..) {
                                    send_cmd(queued, &mut next_id, &mut pending, &write_tx);
                                }
                                let _ = event_tx.send(LspEvent::Status(format!(
                                    "LSP: {lang_for_task} ready"
                                )));
                            }
                            PendingRequestKind::Definition => {
                                if let Some(result) = msg.get("result") {
                                    if let Some((path, line, col)) = parse_definition_result(result) {
                                        let _ = event_tx.send(LspEvent::GotoDefinition { path, line, col });
                                    } else {
                                        let _ = event_tx.send(LspEvent::Status(
                                            "LSP: no definition found".to_string(),
                                        ));
                                    }
                                }
                            }
                            PendingRequestKind::Hover => {
                                if let Some(result) = msg.get("result") {
                                    if let Some(text) = parse_hover_result(result) {
                                        let _ = event_tx.send(LspEvent::Hover {
                                            title: format!("Hover ({lang_for_task})"),
                                            content: text,
                                        });
                                    } else {
                                        let _ = event_tx.send(LspEvent::Status(
                                            "LSP: no hover info".to_string(),
                                        ));
                                    }
                                }
                            }
                        }
                        continue;
                    }

                    // Notification from server.
                    if let Some(method) = msg.get("method").and_then(Value::as_str)
                        && method == "textDocument/publishDiagnostics"
                        && let Some(params_val) = msg.get("params")
                        && let Ok(params) =
                            serde_json::from_value::<PublishDiagnosticsParams>(params_val.clone())
                        && let Some(path) = uri_to_path(&params.uri)
                    {
                        let items: Vec<EditorDiagnostic> = params
                            .diagnostics
                            .into_iter()
                            .map(|d| EditorDiagnostic {
                                line: d.range.start.line as usize,
                                col: d.range.start.character as usize,
                                severity: match d.severity {
                                    Some(DiagnosticSeverity::ERROR) | None => DiagSeverity::Error,
                                    Some(DiagnosticSeverity::WARNING) => DiagSeverity::Warning,
                                    Some(DiagnosticSeverity::INFORMATION) => DiagSeverity::Info,
                                    Some(DiagnosticSeverity::HINT) | Some(_) => DiagSeverity::Hint,
                                },
                                message: d
                                    .message
                                    .lines()
                                    .next()
                                    .unwrap_or("")
                                    .trim()
                                    .to_string(),
                            })
                            .collect();
                        let _ = event_tx.send(LspEvent::Diagnostics { path, items });
                    }
                }
            }
        }

        let _ = child.kill().await;
    });

    // Keep reference to TextDocumentSyncKind to document full sync assumption.
    let _ = TextDocumentSyncKind::FULL;

    Some(RunningClient {
        cmd_tx,
        doc_versions: HashMap::new(),
    })
}

pub fn encode_jsonrpc_message(val: &Value) -> String {
    let body = serde_json::to_string(val).unwrap_or_else(|_| "{}".to_string());
    format!("Content-Length: {}\r\n\r\n{}", body.len(), body)
}

pub async fn read_jsonrpc_message<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> std::io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("Content-Length")
            && let Ok(len) = v.trim().parse::<usize>()
        {
            content_length = Some(len);
        }
    }

    let Some(len) = content_length else {
        return Ok(None);
    };
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let val = serde_json::from_slice::<Value>(&buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}

fn parse_definition_result(val: &Value) -> Option<(PathBuf, usize, usize)> {
    if val.is_null() {
        return None;
    }
    let resp: GotoDefinitionResponse = serde_json::from_value(val.clone()).ok()?;
    let (uri, pos) = match resp {
        GotoDefinitionResponse::Scalar(loc) => (loc.uri, loc.range.start),
        GotoDefinitionResponse::Array(mut locs) => {
            let first = locs.drain(..).next()?;
            (first.uri, first.range.start)
        }
        GotoDefinitionResponse::Link(mut links) => {
            let first = links.drain(..).next()?;
            (first.target_uri, first.target_selection_range.start)
        }
    };
    let path = uri_to_path(&uri)?;
    Some((path, pos.line as usize, pos.character as usize))
}

fn parse_hover_result(val: &Value) -> Option<String> {
    if val.is_null() {
        return None;
    }
    let hover: Hover = serde_json::from_value(val.clone()).ok()?;
    let text = match hover.contents {
        HoverContents::Scalar(ms) => marked_string_to_text(ms),
        HoverContents::Array(items) => items
            .into_iter()
            .map(marked_string_to_text)
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        HoverContents::Markup(MarkupContent { value, .. }) => value,
    };
    let trimmed = text.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn marked_string_to_text(ms: lsp_types::MarkedString) -> String {
    match ms {
        lsp_types::MarkedString::String(s) => s,
        lsp_types::MarkedString::LanguageString(ls) => ls.value,
    }
}

fn language_id_for_path(path: &Path, fallback: &str) -> String {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("rs") => "rust".into(),
        Some("lua") => "lua".into(),
        Some("nix") => "nix".into(),
        Some("py" | "pyi") => "python".into(),
        Some("ts" | "mts" | "cts") => "typescript".into(),
        Some("tsx") => "typescriptreact".into(),
        Some("js" | "mjs" | "cjs") => "javascript".into(),
        Some("jsx") => "javascriptreact".into(),
        Some("c" | "h") => "c".into(),
        Some("cpp" | "cc" | "cxx" | "hpp" | "hh") => "cpp".into(),
        Some("go") => "go".into(),
        Some("zig") => "zig".into(),
        Some("json" | "jsonc") => "json".into(),
        Some("toml") => "toml".into(),
        Some("sh" | "bash") => "shellscript".into(),
        _ => fallback.to_string(),
    }
}

pub fn path_to_uri(path: &Path) -> Option<Uri> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let raw = abs.to_str()?;
    let mut encoded = String::from("file://");
    for byte in raw.as_bytes() {
        let b = *byte;
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    Uri::from_str(&encoded).ok()
}

pub fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    let rest = uri.as_str().strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(rest.len());
    let raw = rest.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let Ok(hex_str) = std::str::from_utf8(&raw[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_str, 16)
        {
            bytes.push(val);
            i += 3;
            continue;
        }
        bytes.push(raw[i]);
        i += 1;
    }
    let decoded = String::from_utf8(bytes).ok()?;
    Some(PathBuf::from(decoded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_and_uri_roundtrip_with_spaces() {
        let p = PathBuf::from("/tmp/my project/hello world.rs");
        let uri = path_to_uri(&p).unwrap();
        assert_eq!(uri.as_str(), "file:///tmp/my%20project/hello%20world.rs");
        assert_eq!(uri_to_path(&uri).unwrap(), p);
    }

    #[tokio::test]
    async fn jsonrpc_framing_roundtrips_over_duplex() {
        let (mut tx, rx) = tokio::io::duplex(4096);
        let msg = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "textDocument/hover",
            "params": { "line": 3 }
        });
        let framed = encode_jsonrpc_message(&msg);
        tx.write_all(framed.as_bytes()).await.unwrap();
        tx.flush().await.unwrap();

        let mut reader = BufReader::new(rx);
        let decoded = read_jsonrpc_message(&mut reader).await.unwrap().unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn parses_hover_and_definition_responses() {
        let def_val = json!({
            "uri": "file:///tmp/foo.rs",
            "range": {
                "start": { "line": 9, "character": 4 },
                "end": { "line": 9, "character": 10 }
            }
        });
        assert_eq!(
            parse_definition_result(&def_val),
            Some((PathBuf::from("/tmp/foo.rs"), 9, 4))
        );

        let hover_val = json!({
            "contents": { "kind": "markdown", "value": "fn main() -> ()" }
        });
        assert_eq!(
            parse_hover_result(&hover_val).as_deref(),
            Some("fn main() -> ()")
        );
    }
}
