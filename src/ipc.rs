use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IpcRequest {
    Open {
        files: Vec<String>,
        wait: bool,
    },
    ContextSnapshot,
    WorkspaceInfo,
    ListBuffers,
    BufferInfo {
        id: Option<u64>,
    },
    ReadBuffer {
        id: Option<u64>,
        start_line: Option<usize>,
        end_line: Option<usize>,
        selection_only: bool,
    },
    WriteBuffer {
        id: Option<u64>,
        text: String,
    },
    ReplaceBuffer {
        id: Option<u64>,
        target: ReplaceTarget,
        text: String,
    },
    InsertBuffer {
        id: Option<u64>,
        position: InsertPosition,
        text: String,
    },
    SaveBuffer {
        id: Option<u64>,
    },
    FocusBuffer {
        id: u64,
    },
    CloseBuffer {
        id: Option<u64>,
    },
    ChatSend {
        prompt: String,
        model: Option<String>,
    },
    ChatStatus,
    ChatStop,
    ChatClear,
    DirViewControl {
        path: Option<String>,
        mode: Option<String>,
        query: Option<String>,
        dotfiles: Option<bool>,
        clear: bool,
        #[serde(default)]
        git_parent: Option<bool>,
    },
    DirViewStatus,
    DirViewOpen {
        target: String,
    },
    TaskList,
    TaskRun {
        command: String,
        cwd: Option<String>,
        open_buffer: bool,
    },
    TaskLogs {
        id: u64,
        tail: Option<usize>,
    },
    TaskStop {
        id: u64,
    },
    TaskRestart {
        id: u64,
        open_buffer: bool,
    },
    TaskOpenBuffer {
        id: u64,
    },
    TaskRemove {
        id: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplaceTarget {
    Lines { start: usize, end: usize },
    Bytes { start: usize, end: usize },
    Selection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InsertPosition {
    Cursor,
    Line { line: usize },
    Append,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorCoord {
    pub line: usize,
    pub col: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionCoord {
    pub start_offset: usize,
    pub end_offset: usize,
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BufferMeta {
    #[serde(default)]
    pub ref_id: String,
    pub id: u64,
    pub active: bool,
    #[serde(default)]
    pub view_kind: String,
    pub title: String,
    pub path: Option<String>,
    pub dirty: bool,
    #[serde(default)]
    pub temporary: bool,
    #[serde(default)]
    pub protected: bool,
    pub lines: usize,
    pub chars: usize,
    pub bytes: usize,
    pub cursor: CursorCoord,
    pub selection: SelectionCoord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessageDto {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatStatusDto {
    pub open: bool,
    pub running: bool,
    pub model: String,
    pub conversation_id: Option<String>,
    pub live_status: Option<String>,
    pub messages: Vec<ChatMessageDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceSummaryDto {
    #[serde(default)]
    pub ref_id: String,
    pub name: String,
    pub root_dir: String,
    pub active: bool,
    #[serde(default)]
    pub pinned: bool,
    pub open_buffers: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceInfoDto {
    pub name: String,
    pub root_dir: String,
    #[serde(default)]
    pub active_dir: String,
    pub active_buffer: Option<BufferMeta>,
    pub open_buffers: Vec<BufferMeta>,
    pub workspaces: Vec<WorkspaceSummaryDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirViewStatusDto {
    #[serde(default)]
    pub ref_id: String,
    pub tab_id: u64,
    pub root_dir: String,
    #[serde(default)]
    pub active_dir: String,
    pub mode: String,
    pub cirru_mode: bool,
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_error: Option<String>,
    #[serde(default)]
    pub time_filter: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ext_filter: Option<String>,
    pub dotfiles: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_column_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_path: Option<String>,
    pub total_files: usize,
    pub matched_count: usize,
    #[serde(default)]
    pub has_git: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_repo_root: Option<String>,
    #[serde(default)]
    pub git_has_parent_repo: bool,
    #[serde(default)]
    pub git_show_parent: bool,
    #[serde(default)]
    pub git_uncommitted_count: usize,
    pub entries: Vec<crate::dir_query::QueryEntryDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskInfoDto {
    #[serde(default)]
    pub ref_id: String,
    pub id: u64,
    pub kind: String,
    pub title: String,
    pub cwd: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub pid: Option<u32>,
    pub output_buffer_id: Option<u64>,
    pub output_bytes: usize,
    pub output_lines: usize,
    pub tail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvKeyMetaDto {
    pub ref_id: String,
    pub line: usize,
    pub key: String,
    pub sensitive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActiveFeatureStateDto {
    TextEditor {
        tab_ref: String,
        coord_ref: String,
        title: String,
        path: Option<String>,
        dirty: bool,
        #[serde(default)]
        temporary: bool,
        protected: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        linked_task_ref: Option<String>,
        lines: usize,
        bytes: usize,
        cursor: CursorCoord,
        selection: SelectionCoord,
    },
    MarkdownPreview {
        tab_ref: String,
        title: String,
        path: Option<String>,
        dirty: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        linked_task_ref: Option<String>,
        outline_open: bool,
        lines: usize,
        headings: Vec<String>,
    },
    CirruView {
        tab_ref: String,
        title: String,
        path: Option<String>,
        is_snapshot: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        package: Option<String>,
        open_panels: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        selected_ref: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        selected_expr: Option<String>,
    },
    EnvPreview {
        tab_ref: String,
        title: String,
        path: Option<String>,
        protected: bool,
        mask_mode: String,
        entry_count: usize,
        sensitive_count: usize,
        keys: Vec<EnvKeyMetaDto>,
    },
    DirView(DirViewStatusDto),
    BinaryView {
        tab_ref: String,
        title: String,
        path: Option<String>,
        binary_kind: String,
        sub_tab: String,
        file_size: u64,
        magic_summary: String,
        hex_offset_ref: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        dimensions: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        codecs: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        wasm_sections: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        wasm_imports: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        wasm_exports: Option<usize>,
    },
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComposerContextDto {
    pub rail_open: bool,
    pub mode: String,
    pub model: String,
    pub voice_listening: bool,
    pub draft_non_empty: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabSummaryDto {
    pub ref_id: String,
    pub id: u64,
    pub active: bool,
    pub feature: String,
    pub title: String,
    pub path: Option<String>,
    pub dirty: bool,
    #[serde(default)]
    pub temporary: bool,
    pub protected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked_task_ref: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSnapshotDto {
    pub workspace_ref: String,
    pub workspace_name: String,
    pub workspace_root: String,
    #[serde(default)]
    pub active_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_tab_ref: Option<String>,
    pub active_feature: String,
    pub feature_state: ActiveFeatureStateDto,
    pub composer: ComposerContextDto,
    pub open_tabs: Vec<TabSummaryDto>,
    pub tasks: Vec<TaskInfoDto>,
    pub workspaces: Vec<WorkspaceSummaryDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    Ok {
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        buffer: Option<BufferMeta>,
        #[serde(skip_serializing_if = "Option::is_none")]
        buffers: Option<Vec<BufferMeta>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        chat: Option<ChatStatusDto>,
        #[serde(skip_serializing_if = "Option::is_none")]
        workspace: Option<WorkspaceInfoDto>,
        #[serde(skip_serializing_if = "Option::is_none")]
        dir_view: Option<DirViewStatusDto>,
        #[serde(skip_serializing_if = "Option::is_none")]
        task: Option<TaskInfoDto>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tasks: Option<Vec<TaskInfoDto>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        context: Option<ContextSnapshotDto>,
    },
    Error {
        message: String,
    },
}

impl IpcResponse {
    pub fn ok_message(msg: impl Into<String>) -> Self {
        Self::Ok {
            message: Some(msg.into()),
            text: None,
            buffer: None,
            buffers: None,
            chat: None,
            workspace: None,
            dir_view: None,
            task: None,
            tasks: None,
            context: None,
        }
    }

    pub fn ok_text(text: String, buffer: BufferMeta) -> Self {
        Self::Ok {
            message: None,
            text: Some(text),
            buffer: Some(buffer),
            buffers: None,
            chat: None,
            workspace: None,
            dir_view: None,
            task: None,
            tasks: None,
            context: None,
        }
    }

    pub fn ok_buffer(buffer: BufferMeta) -> Self {
        Self::Ok {
            message: None,
            text: None,
            buffer: Some(buffer),
            buffers: None,
            chat: None,
            workspace: None,
            dir_view: None,
            task: None,
            tasks: None,
            context: None,
        }
    }

    pub fn ok_buffers(buffers: Vec<BufferMeta>) -> Self {
        Self::Ok {
            message: None,
            text: None,
            buffer: None,
            buffers: Some(buffers),
            chat: None,
            workspace: None,
            dir_view: None,
            task: None,
            tasks: None,
            context: None,
        }
    }

    pub fn ok_chat(chat: ChatStatusDto) -> Self {
        Self::Ok {
            message: None,
            text: None,
            buffer: None,
            buffers: None,
            chat: Some(chat),
            workspace: None,
            dir_view: None,
            task: None,
            tasks: None,
            context: None,
        }
    }

    pub fn ok_workspace(workspace: WorkspaceInfoDto) -> Self {
        Self::Ok {
            message: None,
            text: None,
            buffer: None,
            buffers: None,
            chat: None,
            workspace: Some(workspace),
            dir_view: None,
            task: None,
            tasks: None,
            context: None,
        }
    }

    pub fn ok_dir_view(dir_view: DirViewStatusDto) -> Self {
        Self::Ok {
            message: None,
            text: None,
            buffer: None,
            buffers: None,
            chat: None,
            workspace: None,
            dir_view: Some(dir_view),
            task: None,
            tasks: None,
            context: None,
        }
    }

    pub fn ok_task(task: TaskInfoDto) -> Self {
        Self::Ok {
            message: None,
            text: None,
            buffer: None,
            buffers: None,
            chat: None,
            workspace: None,
            dir_view: None,
            task: Some(task),
            tasks: None,
            context: None,
        }
    }

    pub fn ok_tasks(tasks: Vec<TaskInfoDto>) -> Self {
        Self::Ok {
            message: None,
            text: None,
            buffer: None,
            buffers: None,
            chat: None,
            workspace: None,
            dir_view: None,
            task: None,
            tasks: Some(tasks),
            context: None,
        }
    }

    pub fn ok_task_logs(text: String, task: TaskInfoDto) -> Self {
        Self::Ok {
            message: None,
            text: Some(text),
            buffer: None,
            buffers: None,
            chat: None,
            workspace: None,
            dir_view: None,
            task: Some(task),
            tasks: None,
            context: None,
        }
    }

    pub fn ok_context(context: ContextSnapshotDto) -> Self {
        Self::Ok {
            message: None,
            text: None,
            buffer: None,
            buffers: None,
            chat: None,
            workspace: None,
            dir_view: None,
            task: None,
            tasks: None,
            context: Some(context),
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self::Error {
            message: msg.into(),
        }
    }
}

/// A waiter handle held by open tabs; when dropped (or explicitly finished),
/// the waiting CLI process unblocks and exits.
#[derive(Clone)]
pub struct WaitHandle {
    stream: Arc<Mutex<Option<UnixStream>>>,
}

impl WaitHandle {
    pub fn new(stream: UnixStream) -> Self {
        Self {
            stream: Arc::new(Mutex::new(Some(stream))),
        }
    }

    pub fn notify_done(&self) {
        if let Ok(mut guard) = self.stream.lock()
            && let Some(mut s) = guard.take()
        {
            let _ = s.write_all(b"done\n");
            let _ = s.flush();
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for WaitHandle {
    fn drop(&mut self) {
        if Arc::strong_count(&self.stream) == 1 {
            self.notify_done();
        }
    }
}

/// One-shot responder for synchronous `sapium buf ...` RPC requests.
pub struct RpcResponder {
    stream: Option<UnixStream>,
}

impl RpcResponder {
    pub fn new(stream: UnixStream) -> Self {
        Self {
            stream: Some(stream),
        }
    }

    pub fn send(mut self, response: IpcResponse) {
        if let Some(mut s) = self.stream.take() {
            if let Ok(mut payload) = serde_json::to_string(&response) {
                payload.push('\n');
                let _ = s.write_all(payload.as_bytes());
                let _ = s.flush();
            }
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for RpcResponder {
    fn drop(&mut self) {
        if let Some(mut s) = self.stream.take() {
            let fallback = IpcResponse::err("Editor closed before replying");
            if let Ok(mut payload) = serde_json::to_string(&fallback) {
                payload.push('\n');
                let _ = s.write_all(payload.as_bytes());
                let _ = s.flush();
            }
        }
    }
}

pub enum IncomingIpc {
    Open {
        files: Vec<PathBuf>,
        wait_handle: Option<WaitHandle>,
    },
    Rpc {
        request: IpcRequest,
        responder: RpcResponder,
    },
}

pub fn socket_path() -> PathBuf {
    let user = std::env::var("USER").unwrap_or_else(|_| "default".into());
    std::env::temp_dir().join(format!("sapium-text-{user}.sock"))
}

/// Try sending an open request to an already-running instance.
/// Returns `Ok(true)` if an existing instance handled it (and waited if requested).
/// Returns `Ok(false)` if no running instance was reachable.
pub fn try_send_open_to_running_instance(files: &[PathBuf], wait: bool) -> std::io::Result<bool> {
    let sock = socket_path();
    if !sock.exists() {
        return Ok(false);
    }

    let mut stream = match UnixStream::connect(&sock) {
        Ok(s) => s,
        Err(_) => {
            let _ = std::fs::remove_file(&sock);
            return Ok(false);
        }
    };

    let req = IpcRequest::Open {
        files: files
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        wait,
    };
    let mut payload = serde_json::to_string(&req).unwrap_or_default();
    payload.push('\n');
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;

    if wait {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
    }

    Ok(true)
}

/// Send a synchronous RPC request (`sapium buf ...`) to the running editor instance.
pub fn send_rpc(req: &IpcRequest) -> anyhow::Result<IpcResponse> {
    let sock = socket_path();
    if !sock.exists() {
        anyhow::bail!(
            "No running Sapium Text instance found (socket missing at {}). Launch Sapium Text first.",
            sock.display()
        );
    }

    let mut stream = UnixStream::connect(&sock).map_err(|e| {
        anyhow::anyhow!(
            "Could not connect to running Sapium Text instance at {}: {e}",
            sock.display()
        )
    })?;

    let mut payload = serde_json::to_string(req)?;
    payload.push('\n');
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.trim().is_empty() {
        anyhow::bail!("Empty response from Sapium Text instance");
    }
    let resp: IpcResponse = serde_json::from_str(line.trim())?;
    Ok(resp)
}

/// Start the IPC Unix socket server in a background thread.
pub fn start_ipc_server() -> std::io::Result<(mpsc::Receiver<IncomingIpc>, SocketGuard)> {
    let sock = socket_path();
    if sock.exists() {
        let _ = std::fs::remove_file(&sock);
    }

    let listener = UnixListener::bind(&sock)?;
    let (tx, rx) = mpsc::channel::<IncomingIpc>();

    thread::spawn(move || {
        for stream_res in listener.incoming() {
            let Ok(stream) = stream_res else {
                continue;
            };
            let mut reader = BufReader::new(match stream.try_clone() {
                Ok(s) => s,
                Err(_) => continue,
            });
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let Ok(req) = serde_json::from_str::<IpcRequest>(line.trim()) else {
                continue;
            };
            let msg = match req {
                IpcRequest::Open { files, wait } => IncomingIpc::Open {
                    files: files.into_iter().map(PathBuf::from).collect(),
                    wait_handle: if wait {
                        Some(WaitHandle::new(stream))
                    } else {
                        None
                    },
                },
                other => IncomingIpc::Rpc {
                    request: other,
                    responder: RpcResponder::new(stream),
                },
            };
            if tx.send(msg).is_err() {
                break;
            }
        }
    });

    Ok((rx, SocketGuard { path: sock }))
}

pub struct SocketGuard {
    path: PathBuf,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if Path::new(&self.path).exists() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Convert a 1-based inclusive line range (`start_line..=end_line`) to UTF-8 byte offsets in `text`.
pub fn line_range_to_byte_range(text: &str, start_line: usize, end_line: usize) -> Option<std::ops::Range<usize>> {
    if start_line == 0 || end_line < start_line {
        return None;
    }
    let mut line_starts = vec![0usize];
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' {
            line_starts.push(idx + 1);
        }
    }
    let total_lines = line_starts.len();
    if start_line > total_lines {
        return None;
    }
    let start_byte = line_starts[start_line - 1];
    let end_byte = if end_line >= total_lines {
        text.len()
    } else {
        line_starts[end_line]
    };
    Some(start_byte..end_byte)
}

/// Convert a UTF-8 byte offset in `text` to 1-based `(line, col)` in characters.
pub fn byte_offset_to_line_col(text: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(text.len());
    let mut line = 1usize;
    let mut col = 1usize;
    for (idx, ch) in text.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn wait_handle_unblocks_client_on_drop() {
        let (mut client_stream, server_stream) = UnixStream::pair().expect("socketpair");

        let client = thread::spawn(move || {
            let req = IpcRequest::Open {
                files: vec!["demo.cirru".into()],
                wait: true,
            };
            let mut payload = serde_json::to_string(&req).unwrap();
            payload.push('\n');
            client_stream.write_all(payload.as_bytes()).unwrap();
            client_stream.flush().unwrap();

            let mut reader = BufReader::new(client_stream);
            let mut line = String::new();
            let start = Instant::now();
            reader.read_line(&mut line).unwrap();
            (line, start.elapsed())
        });

        let mut reader = BufReader::new(server_stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let req: IpcRequest = serde_json::from_str(line.trim()).unwrap();
        assert!(matches!(req, IpcRequest::Open { wait: true, .. }));

        let handle = WaitHandle::new(server_stream);
        thread::sleep(Duration::from_millis(60));
        drop(handle);

        let (reply, elapsed) = client.join().unwrap();
        assert_eq!(reply.trim(), "done");
        assert!(elapsed >= Duration::from_millis(40));
    }

    #[test]
    fn line_range_and_offset_helpers() {
        let text = "line1\nline2\nline3";
        assert_eq!(line_range_to_byte_range(text, 1, 1), Some(0..6));
        assert_eq!(line_range_to_byte_range(text, 2, 3), Some(6..17));
        assert_eq!(byte_offset_to_line_col(text, 0), (1, 1));
        assert_eq!(byte_offset_to_line_col(text, 6), (2, 1));
        assert_eq!(byte_offset_to_line_col(text, 8), (2, 3));
    }
}
