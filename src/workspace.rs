use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Theme, ThemeMode};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::actions::*;
use crate::ai_chat::{
    ChatEvent, ChatMessage, ChatRole, ModelOption, RunningChat, build_agent_prompt, default_models,
    fetch_agy_models_async, spawn_agy_turn,
};
use crate::bookmarks::{DirectoryBookmarks, dir_basename, short_dir_label};
use crate::cirru_view::CalcitViewerView;
use crate::ipc::{
    BufferMeta, ChatMessageDto, ChatStatusDto, CursorCoord, IncomingIpc, InsertPosition,
    IpcRequest, IpcResponse, ReplaceTarget, RpcResponder, SelectionCoord, WaitHandle,
    byte_offset_to_line_col, line_range_to_byte_range,
};
use crate::logger;
use crate::markdown_view::{compute_stats, render_markdown_preview};
use crate::quick_open::{
    DirCandidate, DirSource, QuickFileEntry, collect_directory_candidates,
    filter_dirs_by_slash_query, resolve_dir_target, scan_directory_files,
};
use crate::shell_runner::{RunningShell, ShellEvent, spawn_shell_command};

const WELCOME_MARKDOWN: &str = r#"# Sapium Text

Fast GPU-accelerated text & Markdown editor built with **GPUI**.

## Quick Shortcuts

| Action | Shortcut |
| :--- | :--- |
| Command Palette | `⌘⇧P` or `⌘P` |
| Toggle Split Preview | `⌘⇧V` |
| Cycle Layout (Split / Preview / Editor) | `⌘⇧M` |
| Toggle Outline | `⌘⇧O` |
| Bold / Italic / Code | `⌘B` / `⌘I` / `⌘E` |
| Save / Open / New | `⌘S` / `⌘O` / `⌘N` |

## Interactive Checklist

Click checkboxes right inside the preview pane — they sync back to the source with full Undo (`⌘Z`) support:

- [x] GPU-accelerated text rendering & low memory footprint
- [x] Resizable Markdown split view + full-width reading mode
- [x] `--wait` CLI mode for terminal integration
- [ ] `calcit.cirru` dedicated viewer refinement
- [ ] AI text actions & local tool execution

> Tip: Use `sapium --wait notes.md` from your terminal to block until you close the tab.
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutMode {
    Buffer,
    Preview,
}

impl LayoutMode {
    fn label(self) -> &'static str {
        match self {
            Self::Buffer => "Buffer",
            Self::Preview => "Preview",
        }
    }

    fn toggled(self) -> Self {
        match self {
            Self::Buffer => Self::Preview,
            Self::Preview => Self::Buffer,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewMode {
    Auto,
    Cirru,
    Markdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedPreview {
    Cirru,
    Markdown,
}

struct TabDoc {
    id: u64,
    path: Option<PathBuf>,
    title: SharedString,
    editor: Entity<EditorState>,
    calcit_viewer: Entity<CalcitViewerView>,
    saved_content: String,
    disk_mtime: Option<SystemTime>,
    disk_len: u64,
    wait_handles: Vec<WaitHandle>,
    _subscription: Subscription,
}

fn file_disk_stamp(path: &Path) -> (Option<SystemTime>, u64) {
    match std::fs::metadata(path) {
        Ok(meta) => (meta.modified().ok(), meta.len()),
        Err(_) => (None, 0),
    }
}

impl TabDoc {
    fn is_dirty(&self, cx: &App) -> bool {
        self.editor.read(cx).value().as_ref() != self.saved_content.as_str()
    }

    fn resolved_preview(&self, mode: PreviewMode, cx: &App) -> Option<ResolvedPreview> {
        match mode {
            PreviewMode::Cirru => Some(ResolvedPreview::Cirru),
            PreviewMode::Markdown => Some(ResolvedPreview::Markdown),
            PreviewMode::Auto => {
                if is_cirru_path(self.path.as_deref()) || self.calcit_viewer.read(cx).is_snapshot() {
                    Some(ResolvedPreview::Cirru)
                } else if is_markdown_tab(self.path.as_deref(), self.title.as_ref()) {
                    Some(ResolvedPreview::Markdown)
                } else {
                    None
                }
            }
        }
    }
}

fn is_cirru_path(path: Option<&Path>) -> bool {
    path.and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cirru"))
}

fn is_markdown_tab(path: Option<&Path>, title: &str) -> bool {
    let ext = path
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .or_else(|| Path::new(title).extension().and_then(|e| e.to_str()));
    matches!(
        ext.map(|s| s.to_ascii_lowercase()).as_deref(),
        Some("md" | "markdown" | "mdx")
    )
}

struct RunCardState {
    command: String,
    cwd: PathBuf,
    output: String,
    exit_code: Option<i32>,
    running: Option<RunningShell>,
    output_tab_id: Option<u64>,
}

impl RunCardState {
    fn tail_preview(&self, max_lines: usize) -> String {
        let lines: Vec<&str> = self
            .output
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect();
        if lines.is_empty() {
            return if self.running.is_some() {
                "Running...".into()
            } else {
                "(no output)".into()
            };
        }
        let start = lines.len().saturating_sub(max_lines);
        lines[start..].join("\n")
    }
}

pub struct Workspace {
    wait_mode: bool,
    tabs: Vec<TabDoc>,
    active_tab: usize,
    next_tab_id: u64,
    layout: LayoutMode,
    preview_mode: PreviewMode,
    show_outline: bool,
    soft_wrap: bool,
    palette_open: bool,
    shortcuts_open: bool,
    command_state: Entity<CommandState>,
    working_dir: PathBuf,
    bookmarks: DirectoryBookmarks,
    sidebar_open: bool,
    quick_open_open: bool,
    quick_open_state: Entity<CommandState>,
    quick_open_query: String,
    quick_files: Vec<QuickFileEntry>,
    quick_dir_pool: Vec<DirCandidate>,
    quick_dir_matches: Vec<DirCandidate>,
    run_card: Option<RunCardState>,
    ai_chat_open: bool,
    ai_input: Entity<InputState>,
    ai_messages: Vec<ChatMessage>,
    ai_running: Option<RunningChat>,
    ai_conversation_id: Option<String>,
    ai_live_status: Option<String>,
    ai_models: Vec<ModelOption>,
    ai_selected_model: String,
    ai_model_picker_open: bool,
    ai_models_rx: Option<mpsc::Receiver<Vec<ModelOption>>>,
    _ai_input_sub: Subscription,
    focus_handle: FocusHandle,
    status_message: Option<SharedString>,
}

impl Workspace {
    /// Dedicated minimal standalone window for `--wait` CLI mode: buffer-only, exits on close.
    pub fn new_wait_window(
        initial_files: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut ws = Self::new_inner(initial_files, None, true, window, cx);
        ws.sidebar_open = false;
        ws.layout = LayoutMode::Buffer;
        ws.ai_chat_open = false;
        ws
    }

    pub fn new(
        initial_files: Vec<PathBuf>,
        ipc_rx: Option<mpsc::Receiver<IncomingIpc>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(initial_files, ipc_rx, false, window, cx)
    }

    fn new_inner(
        initial_files: Vec<PathBuf>,
        ipc_rx: Option<mpsc::Receiver<IncomingIpc>>,
        wait_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let command_state = cx.new(|cx| CommandState::new(window, cx));
        let quick_open_state = cx.new(|cx| CommandState::new(window, cx));
        let ai_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Ask Antigravity, or `/RUN <cmd>` to execute...")
        });
        let ai_input_sub = cx.subscribe_in(&ai_input, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { shift: false, .. }) {
                this.submit_ai_prompt(window, cx);
            } else if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let focus_handle = cx.focus_handle();

        let mut bookmarks = DirectoryBookmarks::load();
        let saved_soft_wrap = bookmarks.soft_wrap.unwrap_or(true);

        let working_dir = initial_files
            .first()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
            .or_else(|| {
                bookmarks
                    .last_working_dir
                    .clone()
                    .filter(|d| d.is_dir())
            })
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .filter(|d| d != Path::new("/"))
            })
            .or_else(|| std::env::var("HOME").ok().map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."));

        if !wait_mode {
            bookmarks.record_visit(&working_dir);
        }
        let ai_models_rx = if wait_mode {
            None
        } else {
            Some(fetch_agy_models_async())
        };

        let mut ws = Self {
            wait_mode,
            tabs: Vec::new(),
            active_tab: 0,
            next_tab_id: 1,
            layout: LayoutMode::Buffer,
            preview_mode: PreviewMode::Auto,
            show_outline: false,
            soft_wrap: saved_soft_wrap,
            palette_open: false,
            shortcuts_open: false,
            command_state,
            working_dir,
            bookmarks,
            sidebar_open: !wait_mode,
            quick_open_open: false,
            quick_open_state,
            quick_open_query: String::new(),
            quick_files: Vec::new(),
            quick_dir_pool: Vec::new(),
            quick_dir_matches: Vec::new(),
            run_card: None,
            ai_chat_open: false,
            ai_input,
            ai_messages: Vec::new(),
            ai_running: None,
            ai_conversation_id: None,
            ai_live_status: None,
            ai_models: default_models(),
            ai_selected_model: "gemini-4-neon-low".into(),
            ai_model_picker_open: false,
            ai_models_rx,
            _ai_input_sub: ai_input_sub,
            focus_handle,
            status_message: None,
        };

        if initial_files.is_empty() {
            if wait_mode {
                ws.open_untitled_with_content("untitled.txt", "", window, cx);
            } else {
                ws.open_untitled_with_content("welcome.md", WELCOME_MARKDOWN, window, cx);
            }
        } else {
            for path in initial_files {
                ws.open_path(path, None, window, cx);
            }
        }

        // Poll IPC channel + running AI chat / /RUN streams every 50ms,
        // and check open files for external disk changes every 500ms.
        let weak_self = cx.entity().downgrade();
        cx.spawn_in(window, async move |_, cx| {
            let mut tick: u64 = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                tick = tick.wrapping_add(1);
                let check_disk = tick % 10 == 0;
                let mut batch = Vec::new();
                if let Some(rx) = ipc_rx.as_ref() {
                    while let Ok(req) = rx.try_recv() {
                        batch.push(req);
                    }
                }
                let alive = cx
                    .update(|window, cx| {
                        if let Some(entity) = weak_self.upgrade() {
                            let mut should_activate = false;
                            entity.update(cx, |this, cx| {
                                for msg in batch {
                                    match msg {
                                        IncomingIpc::Open { files, wait_handle } => {
                                            should_activate = true;
                                            this.handle_ipc_open(files, wait_handle, window, cx);
                                        }
                                        IncomingIpc::Rpc { request, responder } => {
                                            if matches!(request, IpcRequest::FocusBuffer { .. }) {
                                                should_activate = true;
                                            }
                                            this.handle_ipc_rpc(request, responder, window, cx);
                                        }
                                    }
                                }
                                this.poll_ai_chat(cx);
                                this.poll_run_card(window, cx);
                                if check_disk {
                                    this.poll_disk_changes(window, cx);
                                }
                            });
                            if should_activate {
                                window.activate_window();
                            }
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();

        ws
    }

    fn handle_ipc_open(
        &mut self,
        files: Vec<PathBuf>,
        wait_handle: Option<WaitHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if files.is_empty() {
            let id = self.open_untitled_with_content("untitled.md", "", window, cx);
            if let Some(handle) = wait_handle
                && let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id)
            {
                tab.wait_handles.push(handle);
            }
        } else {
            for path in files {
                self.open_path(path, wait_handle.clone(), window, cx);
            }
        }
        cx.notify();
    }

    fn resolve_tab_index(&self, id: Option<u64>) -> Option<usize> {
        match id {
            Some(target_id) => self.tabs.iter().position(|t| t.id == target_id),
            None => (self.active_tab < self.tabs.len()).then_some(self.active_tab),
        }
    }

    fn tab_meta(&self, idx: usize, cx: &App) -> BufferMeta {
        let tab = &self.tabs[idx];
        let ed = tab.editor.read(cx);
        let value = ed.value();
        let text = value.as_ref();
        let pos = ed.cursor_position();
        let sel = ed.selected_range();
        let (start_line, start_col) = byte_offset_to_line_col(text, sel.start);
        let (end_line, end_col) = byte_offset_to_line_col(text, sel.end);

        BufferMeta {
            id: tab.id,
            active: idx == self.active_tab,
            title: tab.title.to_string(),
            path: tab.path.as_ref().map(|p| p.display().to_string()),
            dirty: tab.is_dirty(cx),
            lines: text.lines().count().max(1),
            chars: text.chars().count(),
            bytes: text.len(),
            cursor: CursorCoord {
                line: pos.line as usize + 1,
                col: pos.character as usize + 1,
                offset: sel.end,
            },
            selection: SelectionCoord {
                start_offset: sel.start,
                end_offset: sel.end,
                start_line,
                start_col,
                end_line,
                end_col,
                text: ed.selected_text().to_string(),
            },
        }
    }

    fn format_active_coord(&self, cx: &App) -> Option<String> {
        if self.active_tab >= self.tabs.len() {
            return None;
        }
        let meta = self.tab_meta(self.active_tab, cx);
        if meta.selection.start_offset != meta.selection.end_offset {
            Some(format!(
                "buf:{} L{}:C{}-L{}:C{} (bytes {}..{})",
                meta.id,
                meta.selection.start_line,
                meta.selection.start_col,
                meta.selection.end_line,
                meta.selection.end_col,
                meta.selection.start_offset,
                meta.selection.end_offset,
            ))
        } else {
            Some(format!(
                "buf:{} L{}:C{} (byte {})",
                meta.id, meta.cursor.line, meta.cursor.col, meta.cursor.offset
            ))
        }
    }

    fn handle_ipc_rpc(
        &mut self,
        request: IpcRequest,
        responder: RpcResponder,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        logger::info("ipc", format!("RPC request: {:?}", std::mem::discriminant(&request)));
        let response = match request {
            IpcRequest::Open { .. } => IpcResponse::err("Unexpected Open in RPC handler"),
            IpcRequest::ListBuffers => {
                let list = (0..self.tabs.len())
                    .map(|idx| self.tab_meta(idx, cx))
                    .collect();
                IpcResponse::ok_buffers(list)
            }
            IpcRequest::BufferInfo { id } => match self.resolve_tab_index(id) {
                Some(idx) => IpcResponse::ok_buffer(self.tab_meta(idx, cx)),
                None => IpcResponse::err(format!("Buffer {:?} not found", id)),
            },
            IpcRequest::ReadBuffer {
                id,
                start_line,
                end_line,
                selection_only,
            } => match self.resolve_tab_index(id) {
                Some(idx) => {
                    let meta = self.tab_meta(idx, cx);
                    if selection_only {
                        IpcResponse::ok_text(meta.selection.text.clone(), meta)
                    } else {
                        let full = self.tabs[idx].editor.read(cx).value().to_string();
                        if let (Some(s), Some(e)) = (start_line, end_line) {
                            match line_range_to_byte_range(&full, s, e) {
                                Some(range) => IpcResponse::ok_text(full[range].to_string(), meta),
                                None => IpcResponse::err(format!(
                                    "Invalid line range {s}:{e} (buffer has {} lines)",
                                    meta.lines
                                )),
                            }
                        } else {
                            IpcResponse::ok_text(full, meta)
                        }
                    }
                }
                None => IpcResponse::err(format!("Buffer {:?} not found", id)),
            },
            IpcRequest::WriteBuffer { id, text } => match self.resolve_tab_index(id) {
                Some(idx) => {
                    let editor = self.tabs[idx].editor.clone();
                    editor.update(cx, |state, cx| {
                        let len = state.value().len();
                        state.replace_ranges([(0..len, text)], window, cx);
                    });
                    cx.notify();
                    IpcResponse::ok_buffer(self.tab_meta(idx, cx))
                }
                None => IpcResponse::err(format!("Buffer {:?} not found", id)),
            },
            IpcRequest::ReplaceBuffer { id, target, text } => match self.resolve_tab_index(id) {
                Some(idx) => {
                    let editor = self.tabs[idx].editor.clone();
                    let full = editor.read(cx).value().to_string();
                    let range_res = match target {
                        ReplaceTarget::Lines { start, end } => {
                            line_range_to_byte_range(&full, start, end).ok_or_else(|| {
                                format!("Invalid line range {start}:{end}")
                            })
                        }
                        ReplaceTarget::Bytes { start, end } => {
                            if start <= end && end <= full.len() {
                                Ok(start..end)
                            } else {
                                Err(format!(
                                    "Invalid byte range {start}..{end} (buffer len {})",
                                    full.len()
                                ))
                            }
                        }
                        ReplaceTarget::Selection => Ok(editor.read(cx).selected_range()),
                    };
                    match range_res {
                        Ok(range) => {
                            editor.update(cx, |state, cx| {
                                state.replace_ranges([(range, text)], window, cx);
                            });
                            cx.notify();
                            IpcResponse::ok_buffer(self.tab_meta(idx, cx))
                        }
                        Err(msg) => IpcResponse::err(msg),
                    }
                }
                None => IpcResponse::err(format!("Buffer {:?} not found", id)),
            },
            IpcRequest::InsertBuffer { id, position, text } => match self.resolve_tab_index(id) {
                Some(idx) => {
                    let editor = self.tabs[idx].editor.clone();
                    let full = editor.read(cx).value().to_string();
                    let offset_res = match position {
                        InsertPosition::Cursor => Ok(editor.read(cx).selected_range().end),
                        InsertPosition::Append => Ok(full.len()),
                        InsertPosition::Line { line } => {
                            if line == 0 {
                                Err("Line number must be >= 1".to_string())
                            } else if let Some(r) = line_range_to_byte_range(&full, line, line) {
                                Ok(r.start)
                            } else {
                                Ok(full.len())
                            }
                        }
                    };
                    match offset_res {
                        Ok(offset) => {
                            editor.update(cx, |state, cx| {
                                state.replace_ranges([(offset..offset, text)], window, cx);
                            });
                            cx.notify();
                            IpcResponse::ok_buffer(self.tab_meta(idx, cx))
                        }
                        Err(msg) => IpcResponse::err(msg),
                    }
                }
                None => IpcResponse::err(format!("Buffer {:?} not found", id)),
            },
            IpcRequest::SaveBuffer { id } => match self.resolve_tab_index(id) {
                Some(idx) => {
                    let tab = &mut self.tabs[idx];
                    if let Some(path) = tab.path.clone() {
                        let content = tab.editor.read(cx).value().to_string();
                        match std::fs::write(&path, &content) {
                            Ok(()) => {
                                tab.saved_content = content;
                                let (mtime, len) = file_disk_stamp(&path);
                                tab.disk_mtime = mtime;
                                tab.disk_len = len;
                                self.set_status(format!("Saved {}", path.display()), cx);
                                IpcResponse::ok_buffer(self.tab_meta(idx, cx))
                            }
                            Err(err) => IpcResponse::err(format!("Save failed: {err}")),
                        }
                    } else {
                        IpcResponse::err("Buffer has no file path yet (untitled)")
                    }
                }
                None => IpcResponse::err(format!("Buffer {:?} not found", id)),
            },
            IpcRequest::FocusBuffer { id } => match self.resolve_tab_index(Some(id)) {
                Some(idx) => {
                    self.active_tab = idx;
                    self.focus_active_editor(window, cx);
                    cx.notify();
                    IpcResponse::ok_buffer(self.tab_meta(idx, cx))
                }
                None => IpcResponse::err(format!("Buffer {id} not found")),
            },
            IpcRequest::CloseBuffer { id } => match self.resolve_tab_index(id) {
                Some(idx) => {
                    let closed_id = self.tabs[idx].id;
                    self.close_tab_at(idx, window, cx);
                    IpcResponse::ok_message(format!("Closed buf:{closed_id}"))
                }
                None => IpcResponse::err(format!("Buffer {:?} not found", id)),
            },
            IpcRequest::ChatSend { prompt, model } => {
                if let Some(cmd) = strip_run_prefix(&prompt) {
                    self.ai_chat_open = true;
                    self.start_run_command(cmd.to_string(), cx);
                    IpcResponse::ok_chat(self.chat_status_dto())
                } else if self.ai_running.is_some() {
                    IpcResponse::err("AI chat is already running; stop it first")
                } else if prompt.trim().is_empty() {
                    IpcResponse::err("Prompt cannot be empty")
                } else {
                    self.ai_chat_open = true;
                    if let Some(m) = model
                        && !m.trim().is_empty()
                    {
                        self.ai_selected_model = m;
                    }
                    self.start_ai_prompt(prompt, cx);
                    IpcResponse::ok_chat(self.chat_status_dto())
                }
            }
            IpcRequest::ChatStatus => IpcResponse::ok_chat(self.chat_status_dto()),
            IpcRequest::ChatStop => {
                self.stop_ai_chat(cx);
                IpcResponse::ok_chat(self.chat_status_dto())
            }
            IpcRequest::ChatClear => {
                self.clear_ai_chat(cx);
                IpcResponse::ok_chat(self.chat_status_dto())
            }
        };
        responder.send(response);
    }

    fn create_editor(
        &self,
        initial_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<EditorState>, Entity<CalcitViewerView>, Subscription) {
        let soft_wrap = self.soft_wrap;
        let text = initial_text.to_string();
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .default_value(text.clone())
                .line_number(true)
                .soft_wrap(soft_wrap)
        });
        let calcit_viewer = cx.new(|_| CalcitViewerView::new(&text));
        let viewer_clone = calcit_viewer.clone();
        let subscription =
            cx.subscribe_in(&editor, window, move |this, ed, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let val = ed.read(cx).value();
                    viewer_clone.update(cx, |v, cx| {
                        v.sync_source(val.as_ref());
                        cx.notify();
                    });
                    this.status_message = None;
                    cx.notify();
                }
            });
        (editor, calcit_viewer, subscription)
    }

    fn open_untitled_with_content(
        &mut self,
        title: &str,
        content: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let (editor, calcit_viewer, subscription) = self.create_editor(content, window, cx);
        self.tabs.push(TabDoc {
            id,
            path: None,
            title: title.to_string().into(),
            editor,
            calcit_viewer,
            saved_content: content.to_string(),
            disk_mtime: None,
            disk_len: 0,
            wait_handles: Vec::new(),
            _subscription: subscription,
        });
        self.active_tab = self.tabs.len() - 1;
        self.focus_active_editor(window, cx);
        id
    }

    fn open_path(
        &mut self,
        path: PathBuf,
        wait_handle: Option<WaitHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let canonical = std::fs::canonicalize(&path).unwrap_or(path);

        if let Some(idx) = self
            .tabs
            .iter()
            .position(|t| t.path.as_ref() == Some(&canonical))
        {
            if let Some(handle) = wait_handle {
                self.tabs[idx].wait_handles.push(handle);
            }
            self.active_tab = idx;
            self.focus_active_editor(window, cx);
            cx.notify();
            return;
        }

        let content = std::fs::read_to_string(&canonical).unwrap_or_default();
        let title = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("untitled.md")
            .to_string();

        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let (editor, calcit_viewer, subscription) = self.create_editor(&content, window, cx);
        let is_snapshot = is_cirru_path(Some(&canonical)) && calcit_viewer.read(cx).is_snapshot();
        let mut wait_handles = Vec::new();
        if let Some(handle) = wait_handle {
            wait_handles.push(handle);
        }

        let (disk_mtime, disk_len) = file_disk_stamp(&canonical);

        self.tabs.push(TabDoc {
            id,
            path: Some(canonical),
            title: title.into(),
            editor,
            calcit_viewer,
            saved_content: content,
            disk_mtime,
            disk_len,
            wait_handles,
            _subscription: subscription,
        });
        self.active_tab = self.tabs.len() - 1;
        if is_snapshot && !self.wait_mode {
            self.layout = LayoutMode::Preview;
        } else {
            if self
                .tabs
                .get(self.active_tab)
                .and_then(|t| t.resolved_preview(self.preview_mode, cx))
                .is_none()
            {
                self.layout = LayoutMode::Buffer;
            }
            self.focus_active_editor(window, cx);
        }
        cx.notify();
    }

    fn poll_disk_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut status_update: Option<String> = None;
        let mut changed = false;

        for tab in &mut self.tabs {
            let Some(path) = tab.path.clone() else {
                continue;
            };
            let (mtime, len) = file_disk_stamp(&path);
            if mtime == tab.disk_mtime && len == tab.disk_len {
                continue;
            }
            tab.disk_mtime = mtime;
            tab.disk_len = len;

            let Ok(disk_text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if disk_text == tab.saved_content {
                continue;
            }

            if tab.is_dirty(cx) {
                logger::info(
                    "watch",
                    format!(
                        "External change on {} ignored (buffer has unsaved edits)",
                        path.display()
                    ),
                );
                status_update = Some(format!(
                    "External change on {} (kept unsaved edits)",
                    tab.title
                ));
                changed = true;
            } else {
                tab.saved_content = disk_text.clone();
                tab.editor.update(cx, |ed, cx| {
                    ed.set_value(disk_text.clone(), window, cx);
                });
                tab.calcit_viewer.update(cx, |v, cx| {
                    v.sync_source(&disk_text);
                    cx.notify();
                });
                logger::info("watch", format!("Auto-reloaded {}", path.display()));
                status_update = Some(format!("Reloaded {}", tab.title));
                changed = true;
            }
        }

        if let Some(msg) = status_update {
            self.status_message = Some(msg.into());
        }
        if changed {
            cx.notify();
        }
    }

    fn focus_active_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.layout != LayoutMode::Preview
            && let Some(tab) = self.tabs.get(self.active_tab)
        {
            let focus = tab.editor.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        }
    }

    fn set_status(&mut self, msg: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.status_message = Some(msg.into());
        cx.notify();
    }

    fn wrap_selection(
        &mut self,
        prefix: &str,
        suffix: &str,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        let editor = tab.editor.clone();
        editor.update(cx, |state, cx| {
            let range = state.selected_range();
            let selected = state.selected_text().to_string();
            let replacement = if selected.is_empty() {
                format!("{prefix}{placeholder}{suffix}")
            } else if selected.starts_with(prefix)
                && selected.ends_with(suffix)
                && selected.len() >= prefix.len() + suffix.len()
            {
                selected[prefix.len()..selected.len() - suffix.len()].to_string()
            } else {
                format!("{prefix}{selected}{suffix}")
            };
            state.replace_ranges([(range, replacement)], window, cx);
        });
        self.focus_active_editor(window, cx);
    }

    fn insert_snippet(&mut self, snippet: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        let editor = tab.editor.clone();
        editor.update(cx, |state, cx| {
            let range = state.selected_range();
            state.replace_ranges([(range, snippet)], window, cx);
        });
        self.focus_active_editor(window, cx);
    }

    // --- Actions ---

    fn on_new_file(&mut self, _: &NewFile, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.open_untitled_with_content("untitled.md", "", window, cx);
        cx.notify();
    }

    fn on_open_file(&mut self, _: &OpenFile, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Open file".into()),
        });
        let weak = cx.entity().downgrade();
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                let _ = cx.update(|window, cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            for path in paths {
                                this.open_path(path, None, window, cx);
                            }
                        });
                    }
                });
            }
        })
        .detach();
    }

    fn on_save_file(&mut self, _: &SaveFile, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        let Some(tab) = self.tabs.get_mut(self.active_tab) else {
            return;
        };
        let content = tab.editor.read(cx).value().to_string();

        if let Some(path) = tab.path.clone() {
            match std::fs::write(&path, &content) {
                Ok(()) => {
                    tab.saved_content = content;
                    let (mtime, len) = file_disk_stamp(&path);
                    tab.disk_mtime = mtime;
                    tab.disk_len = len;
                    self.set_status(format!("Saved {}", path.display()), cx);
                }
                Err(err) => {
                    self.set_status(format!("Save failed: {err}"), cx);
                }
            }
        } else {
            let dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let default_name = tab.title.to_string();
            let receiver = cx.prompt_for_new_path(&dir, Some(&default_name));
            let tab_id = tab.id;
            let weak = cx.entity().downgrade();
            cx.spawn_in(window, async move |_, cx| {
                if let Ok(Ok(Some(path))) = receiver.await {
                    let _ = cx.update(|_, cx| {
                        if let Some(entity) = weak.upgrade() {
                            entity.update(cx, |this, cx| {
                                if let Some(tab) = this.tabs.iter_mut().find(|t| t.id == tab_id) {
                                    let latest = tab.editor.read(cx).value().to_string();
                                    match std::fs::write(&path, &latest) {
                                        Ok(()) => {
                                            tab.saved_content = latest;
                                            let (mtime, len) = file_disk_stamp(&path);
                                            tab.disk_mtime = mtime;
                                            tab.disk_len = len;
                                            tab.title = path
                                                .file_name()
                                                .and_then(|n| n.to_str())
                                                .unwrap_or("untitled.md")
                                                .to_string()
                                                .into();
                                            tab.path = Some(path.clone());
                                            this.set_status(format!("Saved {}", path.display()), cx);
                                        }
                                        Err(err) => {
                                            this.set_status(format!("Save failed: {err}"), cx);
                                        }
                                    }
                                }
                            });
                        }
                    });
                }
            })
            .detach();
        }
    }

    fn close_tab_at(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if idx >= self.tabs.len() {
            return;
        }
        // Dropping TabDoc drops any `--wait` WaitHandles, unblocking waiting CLI processes.
        self.tabs.remove(idx);

        if self.tabs.is_empty() {
            if self.wait_mode {
                window.remove_window();
                return;
            }
            self.open_untitled_with_content("untitled.md", "", window, cx);
        } else if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
            self.focus_active_editor(window, cx);
        } else {
            self.focus_active_editor(window, cx);
        }
        cx.notify();
    }

    fn on_close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        let idx = self.active_tab;
        self.close_tab_at(idx, window, cx);
    }

    fn select_tab_index(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if idx < self.tabs.len() {
            self.active_tab = idx;
            self.ensure_valid_layout_for_active_tab(cx);
            self.focus_active_editor(window, cx);
            cx.notify();
        }
    }

    fn on_dismiss_overlay(&mut self, _: &DismissOverlay, window: &mut Window, cx: &mut Context<Self>) {
        let mut dismissed = false;
        if self.shortcuts_open {
            self.shortcuts_open = false;
            dismissed = true;
        }
        if self.palette_open {
            self.palette_open = false;
            dismissed = true;
        }
        if self.quick_open_open {
            self.quick_open_open = false;
            dismissed = true;
        }
        if self.ai_model_picker_open {
            self.ai_model_picker_open = false;
            dismissed = true;
        }
        if dismissed {
            self.focus_active_editor(window, cx);
            cx.notify();
        }
    }

    fn on_next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() > 1 {
            let next = (self.active_tab + 1) % self.tabs.len();
            self.select_tab_index(next, window, cx);
        }
    }

    fn on_prev_tab(&mut self, _: &PrevTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() > 1 {
            let prev = (self.active_tab + self.tabs.len() - 1) % self.tabs.len();
            self.select_tab_index(prev, window, cx);
        }
    }

    fn on_toggle_palette(
        &mut self,
        _: &ToggleCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quick_open_open = false;
        self.palette_open = !self.palette_open;
        if self.palette_open {
            self.command_state.update(cx, |state, cx| {
                state.set_query("", window, cx);
                state.focus(window, cx);
            });
        } else {
            self.focus_active_editor(window, cx);
        }
        cx.notify();
    }

    fn switch_working_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
        self.working_dir = canonical.clone();
        self.bookmarks.record_visit(&canonical);
        self.quick_files = scan_directory_files(&canonical, 2000);
        self.quick_dir_pool = collect_directory_candidates(&canonical, &self.bookmarks, 400);
        self.quick_dir_matches = self.quick_dir_pool.clone();
        self.set_status(format!("Folder: {}", short_dir_label(&canonical)), cx);
    }

    fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.sidebar_open = !self.sidebar_open;
        cx.notify();
    }

    fn on_pin_current_folder(
        &mut self,
        _: &PinCurrentFolder,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        let dir = self.working_dir.clone();
        let pinned = self.bookmarks.toggle_pin(&dir);
        if pinned {
            self.sidebar_open = true;
            self.set_status(format!("Pinned {}", short_dir_label(&dir)), cx);
        } else {
            self.set_status(format!("Unpinned {}", short_dir_label(&dir)), cx);
        }
        cx.notify();
    }

    fn on_toggle_quick_open(
        &mut self,
        _: &ToggleQuickOpen,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        self.quick_open_open = !self.quick_open_open;
        if self.quick_open_open {
            self.quick_open_query.clear();
            self.quick_files = scan_directory_files(&self.working_dir, 2000);
            self.quick_dir_pool =
                collect_directory_candidates(&self.working_dir, &self.bookmarks, 400);
            self.quick_dir_matches = self.quick_dir_pool.clone();
            self.quick_open_state.update(cx, |state, cx| {
                state.set_query("", window, cx);
                state.focus(window, cx);
            });
        } else {
            self.focus_active_editor(window, cx);
        }
        cx.notify();
    }

    fn on_open_folder(&mut self, _: &OpenFolder, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.quick_open_open = false;
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select working folder".into()),
        });
        let weak = cx.entity().downgrade();
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = cx.update(|window, cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            this.switch_working_dir(dir, cx);
                            this.quick_open_open = true;
                            this.quick_open_state.update(cx, |state, cx| {
                                state.set_query("", window, cx);
                                state.focus(window, cx);
                            });
                            cx.notify();
                        });
                    }
                });
            }
        })
        .detach();
    }

    fn start_run_command(&mut self, raw_cmd: String, cx: &mut Context<Self>) {
        let cmd = raw_cmd.trim().to_string();
        if cmd.is_empty() {
            return;
        }

        // Handle `/RUN cd <dir>` natively so working_dir & Cmd+P stay synced.
        if cmd == "cd" || cmd.starts_with("cd ") {
            let arg = cmd.strip_prefix("cd").unwrap_or("").trim();
            let target = if arg.is_empty() {
                resolve_dir_target(&self.working_dir, "~")
            } else {
                resolve_dir_target(&self.working_dir, arg)
            };
            let (out, code) = match std::fs::canonicalize(&target) {
                Ok(canonical) if canonical.is_dir() => {
                    self.switch_working_dir(canonical.clone(), cx);
                    (format!("cwd -> {}\n", canonical.display()), 0)
                }
                _ => (format!("cd: no such directory: {}\n", target.display()), 1),
            };
            self.run_card = Some(RunCardState {
                command: cmd,
                cwd: self.working_dir.clone(),
                output: out,
                exit_code: Some(code),
                running: None,
                output_tab_id: None,
            });
            cx.notify();
            return;
        }

        if let Some(prev) = self.run_card.as_mut()
            && let Some(running) = prev.running.take()
        {
            running.cancel();
        }

        let cwd = self.working_dir.clone();
        let running = spawn_shell_command(cmd.clone(), cwd.clone());
        self.run_card = Some(RunCardState {
            command: cmd,
            cwd,
            output: String::new(),
            exit_code: None,
            running: Some(running),
            output_tab_id: None,
        });
        cx.notify();
    }

    fn stop_run_card(&mut self, cx: &mut Context<Self>) {
        if let Some(card) = self.run_card.as_mut()
            && let Some(running) = card.running.take()
        {
            running.cancel();
            card.output.push_str("\n[stopped]\n");
            card.exit_code = Some(130);
            cx.notify();
        }
    }

    fn open_run_card_as_buffer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(card) = self.run_card.as_ref() else {
            return;
        };
        let full_text = format!(
            "$ {}\n# cwd: {}\n\n{}",
            card.command,
            short_dir_label(&card.cwd),
            card.output
        );
        let existing_id = card.output_tab_id;
        let cmd_short: String = card.command.chars().take(24).collect();
        let title = format!("run: {cmd_short}");

        if let Some(tid) = existing_id
            && let Some(idx) = self.tabs.iter().position(|t| t.id == tid)
        {
            let editor = self.tabs[idx].editor.clone();
            editor.update(cx, |state, cx| {
                state.set_value(full_text.clone(), window, cx);
            });
            self.tabs[idx].saved_content = full_text;
            self.active_tab = idx;
            self.focus_active_editor(window, cx);
            cx.notify();
            return;
        }

        let tab_id = self.open_untitled_with_content(&title, &full_text, window, cx);
        if let Some(card) = self.run_card.as_mut() {
            card.output_tab_id = Some(tab_id);
        }
        cx.notify();
    }

    fn insert_run_output_to_buffer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.run_card.as_ref().map(|c| c.output.clone()) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.insert_snippet(&text, window, cx);
        self.set_status("Inserted command output into buffer", cx);
    }

    fn poll_run_card(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut finished: Option<i32> = None;
        let mut changed = false;
        let mut sync_tab: Option<(u64, String)> = None;

        if let Some(card) = self.run_card.as_mut() {
            if let Some(running) = card.running.as_ref() {
                while let Ok(ev) = running.rx.try_recv() {
                    changed = true;
                    match ev {
                        ShellEvent::Output(chunk) => {
                            card.output.push_str(&chunk);
                        }
                        ShellEvent::Done(code) => {
                            finished = Some(code);
                        }
                    }
                }
            }
            if let Some(code) = finished {
                card.running = None;
                card.exit_code = Some(code);
                changed = true;
            }
            if changed
                && let Some(tid) = card.output_tab_id
            {
                let full_text = format!(
                    "$ {}\n# cwd: {}\n\n{}",
                    card.command,
                    short_dir_label(&card.cwd),
                    card.output
                );
                sync_tab = Some((tid, full_text));
            }
        }

        if let Some((tid, full_text)) = sync_tab
            && let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tid)
        {
            tab.editor.update(cx, |state, cx| {
                state.set_value(full_text.clone(), window, cx);
            });
            tab.saved_content = full_text;
        }

        if changed {
            cx.notify();
        }
    }

    fn active_supports_preview(&self, cx: &App) -> bool {
        self.tabs
            .get(self.active_tab)
            .and_then(|t| t.resolved_preview(self.preview_mode, cx))
            .is_some()
    }

    fn ensure_valid_layout_for_active_tab(&mut self, cx: &App) {
        if self.layout == LayoutMode::Preview && !self.active_supports_preview(cx) {
            self.layout = LayoutMode::Buffer;
        }
    }

    fn on_toggle_preview(&mut self, _: &TogglePreview, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        if !self.active_supports_preview(cx) {
            self.layout = LayoutMode::Buffer;
            self.set_status("Preview is only enabled for Markdown & Cirru files", cx);
            return;
        }
        self.layout = self.layout.toggled();
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    fn on_layout_buffer(&mut self, _: &LayoutBuffer, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.layout = LayoutMode::Buffer;
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    fn on_layout_preview(&mut self, _: &LayoutPreview, _: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        if !self.active_supports_preview(cx) {
            self.set_status("Preview is only enabled for Markdown & Cirru files", cx);
            return;
        }
        self.layout = LayoutMode::Preview;
        cx.notify();
    }

    fn on_preview_auto(&mut self, _: &PreviewModeAuto, _: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.preview_mode = PreviewMode::Auto;
        self.layout = LayoutMode::Preview;
        cx.notify();
    }

    fn on_preview_cirru(&mut self, _: &PreviewModeCirru, _: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.preview_mode = PreviewMode::Cirru;
        self.layout = LayoutMode::Preview;
        cx.notify();
    }

    fn on_preview_markdown(
        &mut self,
        _: &PreviewModeMarkdown,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        self.preview_mode = PreviewMode::Markdown;
        self.layout = LayoutMode::Preview;
        cx.notify();
    }

    fn on_toggle_outline(&mut self, _: &ToggleOutline, _: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.show_outline = !self.show_outline;
        if self.show_outline {
            self.layout = LayoutMode::Preview;
        }
        cx.notify();
    }

    fn on_toggle_theme(&mut self, _: &ToggleTheme, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        let next_dark = !cx.theme().is_dark();
        let next = if next_dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        Theme::change(next, Some(window), cx);
        self.bookmarks.dark_mode = Some(next_dark);
        self.bookmarks.save();
        cx.notify();
    }

    fn on_toggle_soft_wrap(
        &mut self,
        _: &ToggleSoftWrap,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        self.soft_wrap = !self.soft_wrap;
        let wrap = self.soft_wrap;
        self.bookmarks.soft_wrap = Some(wrap);
        self.bookmarks.save();
        for tab in &self.tabs {
            tab.editor.update(cx, |ed, cx| {
                ed.set_soft_wrap(wrap, window, cx);
            });
        }
        self.set_status(
            if wrap {
                "Soft wrap: ON"
            } else {
                "Soft wrap: OFF"
            },
            cx,
        );
    }

    fn on_format_bold(&mut self, _: &FormatBold, window: &mut Window, cx: &mut Context<Self>) {
        self.wrap_selection("**", "**", "bold", window, cx);
    }

    fn on_format_italic(&mut self, _: &FormatItalic, window: &mut Window, cx: &mut Context<Self>) {
        self.wrap_selection("*", "*", "italic", window, cx);
    }

    fn on_format_inline_code(
        &mut self,
        _: &FormatInlineCode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.wrap_selection("`", "`", "code", window, cx);
    }

    fn on_format_link(&mut self, _: &FormatLink, window: &mut Window, cx: &mut Context<Self>) {
        self.wrap_selection("[", "](https://)", "link text", window, cx);
    }

    fn on_insert_heading(
        &mut self,
        _: &InsertHeading,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.insert_snippet("## ", window, cx);
    }

    fn on_insert_code_block(
        &mut self,
        _: &InsertCodeBlock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.insert_snippet("```\n\n```\n", window, cx);
    }

    fn on_insert_table(&mut self, _: &InsertTable, window: &mut Window, cx: &mut Context<Self>) {
        self.insert_snippet(
            "| Column 1 | Column 2 |\n| :--- | :--- |\n| Value 1 | Value 2 |\n",
            window,
            cx,
        );
    }

    fn on_copy_buffer_coord(
        &mut self,
        _: &CopyBufferCoord,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        if let Some(coord) = self.format_active_coord(cx) {
            cx.write_to_clipboard(ClipboardItem::new_string(coord.clone()));
            self.set_status(format!("Copied: {coord}"), cx);
        }
    }

    fn on_toggle_ai_chat(&mut self, _: &ToggleAiChat, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.ai_chat_open = !self.ai_chat_open;
        if self.ai_chat_open {
            let focus = self.ai_input.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        } else {
            self.focus_active_editor(window, cx);
        }
        cx.notify();
    }

    fn chat_status_dto(&self) -> ChatStatusDto {
        ChatStatusDto {
            open: self.ai_chat_open,
            running: self.ai_running.is_some(),
            model: self.ai_selected_model.clone(),
            conversation_id: self.ai_conversation_id.clone(),
            live_status: self.ai_live_status.clone(),
            messages: self
                .ai_messages
                .iter()
                .map(|m| ChatMessageDto {
                    role: match m.role {
                        ChatRole::User => "user".into(),
                        ChatRole::Assistant => "assistant".into(),
                        ChatRole::System => "system".into(),
                    },
                    content: m.content.clone(),
                })
                .collect(),
        }
    }

    fn start_ai_prompt(&mut self, prompt: String, cx: &mut Context<Self>) {
        let coord = self
            .format_active_coord(cx)
            .unwrap_or_else(|| "buf:1".to_string());
        let file_path = self
            .tabs
            .get(self.active_tab)
            .and_then(|t| t.path.as_ref())
            .map(|p| p.display().to_string());
        let cwd = self
            .tabs
            .get(self.active_tab)
            .and_then(|t| t.path.as_ref())
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok());
        let exe_path = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "sapium".to_string());

        let full_prompt =
            build_agent_prompt(&prompt, &coord, file_path.as_deref(), &exe_path);

        self.ai_messages.push(ChatMessage {
            role: ChatRole::User,
            content: prompt,
        });
        self.ai_messages.push(ChatMessage {
            role: ChatRole::Assistant,
            content: String::new(),
        });

        let running = spawn_agy_turn(
            full_prompt,
            Some(self.ai_selected_model.clone()),
            self.ai_conversation_id.clone(),
            cwd,
        );
        self.ai_running = Some(running);
        self.ai_live_status = Some("Starting agy...".into());
        self.ai_model_picker_open = false;
        self.set_status("Antigravity (agy) is running...", cx);
    }

    fn submit_ai_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = self.ai_input.read(cx).value().trim().to_string();
        if prompt.is_empty() {
            return;
        }

        // `/RUN <command>` (case-insensitive) activates inline shell command mode.
        if let Some(cmd) = strip_run_prefix(&prompt) {
            self.ai_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
            self.start_run_command(cmd.to_string(), cx);
            return;
        }

        if self.ai_running.is_some() {
            return;
        }

        self.ai_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.start_ai_prompt(prompt, cx);
    }

    fn stop_ai_chat(&mut self, cx: &mut Context<Self>) {
        if let Some(running) = self.ai_running.take() {
            running.cancel();
            self.ai_live_status = None;
            self.ai_messages.push(ChatMessage {
                role: ChatRole::System,
                content: "Stopped by user.".into(),
            });
            self.set_status("Antigravity stopped", cx);
        }
    }

    fn clear_ai_chat(&mut self, cx: &mut Context<Self>) {
        if let Some(running) = self.ai_running.take() {
            running.cancel();
        }
        self.ai_messages.clear();
        self.ai_conversation_id = None;
        self.ai_live_status = None;
        cx.notify();
    }

    fn selected_model_label(&self) -> String {
        self.ai_models
            .iter()
            .find(|m| m.id == self.ai_selected_model)
            .map(|m| m.label.clone())
            .unwrap_or_else(|| self.ai_selected_model.clone())
    }

    fn poll_ai_chat(&mut self, cx: &mut Context<Self>) {
        let mut finished: Option<i32> = None;
        let mut changed = false;

        if let Some(rx) = self.ai_models_rx.as_ref()
            && let Ok(models) = rx.try_recv()
        {
            if !models.is_empty() {
                if !models.iter().any(|m| m.id == self.ai_selected_model) {
                    self.ai_selected_model = models[0].id.clone();
                }
                self.ai_models = models;
                changed = true;
            }
            self.ai_models_rx = None;
        }

        if let Some(running) = self.ai_running.as_ref() {
            while let Ok(ev) = running.rx.try_recv() {
                changed = true;
                match ev {
                    ChatEvent::ConversationId(cid) => {
                        self.ai_conversation_id = Some(cid);
                    }
                    ChatEvent::Status(status) => {
                        self.ai_live_status = Some(status);
                    }
                    ChatEvent::Chunk(chunk) => {
                        self.ai_live_status = None;
                        if let Some(last) = self.ai_messages.last_mut()
                            && last.role == ChatRole::Assistant
                        {
                            last.content.push_str(&chunk);
                        } else {
                            self.ai_messages.push(ChatMessage {
                                role: ChatRole::Assistant,
                                content: chunk,
                            });
                        }
                    }
                    ChatEvent::Error(err) => {
                        self.ai_messages.push(ChatMessage {
                            role: ChatRole::System,
                            content: err,
                        });
                    }
                    ChatEvent::Done(code) => {
                        finished = Some(code);
                    }
                }
            }
        }

        if let Some(code) = finished {
            self.ai_running = None;
            self.ai_live_status = None;
            if code == 0 {
                self.status_message = Some("Antigravity finished".into());
            } else {
                self.status_message = Some(format!("Antigravity exited ({code})").into());
            }
            changed = true;
        }

        if changed {
            cx.notify();
        }
    }

    fn on_show_shortcuts(&mut self, _: &ShowShortcuts, _: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.quick_open_open = false;
        self.shortcuts_open = !self.shortcuts_open;
        cx.notify();
    }

    fn on_open_bookmarks_config(
        &mut self,
        _: &OpenBookmarksConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        self.shortcuts_open = false;
        self.bookmarks.save();
        let path = DirectoryBookmarks::config_path();
        self.open_path(path, None, window, cx);
    }

    fn on_open_log_file(&mut self, _: &OpenLogFile, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.shortcuts_open = false;
        let path = logger::log_file_path();
        self.open_path(path, None, window, cx);
    }

    fn on_quit(&mut self, _: &Quit, _: &mut Window, cx: &mut Context<Self>) {
        self.tabs.clear();
        cx.quit();
    }

    // --- UI Rendering ---

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let tab_bar_bg = theme.tab_bar;
        let active_bg = theme.background;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let accent = theme.primary;

        if self.wait_mode {
            let title = self
                .tabs
                .get(self.active_tab)
                .map(|t| {
                    let dirty = if t.is_dirty(cx) { "● " } else { "" };
                    format!("{dirty}{}", t.title)
                })
                .unwrap_or_else(|| "Sapium Text (--wait)".into());

            return div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .w_full()
                .h(px(36.0))
                .bg(tab_bar_bg)
                .border_b_1()
                .border_color(border)
                .child(
                    div()
                        .w(px(78.0))
                        .h_full()
                        .window_control_area(WindowControlArea::Drag),
                )
                .child(
                    div()
                        .flex_1()
                        .h_full()
                        .flex()
                        .items_center()
                        .window_control_area(WindowControlArea::Drag)
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .child(title),
                )
                .child(
                    div()
                        .px_3()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(muted_fg)
                        .child("⌘S Save · ⌘W Close"),
                );
        }

        let mut tabs_row = div()
            .flex()
            .flex_row()
            .items_center()
            .overflow_x_hidden();

        for (idx, tab) in self.tabs.iter().enumerate() {
            let is_active = idx == self.active_tab;
            let dirty = tab.is_dirty(cx);
            let title = tab.title.clone();
            let waiting = !tab.wait_handles.is_empty();

            tabs_row = tabs_row.child(
                div()
                    .id(ElementId::Name(format!("tab-{}", tab.id).into()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .px_3()
                    .h(px(38.0))
                    .border_r_1()
                    .border_color(border)
                    .cursor_pointer()
                    .bg(if is_active { active_bg } else { tab_bar_bg })
                    .text_xs()
                    .text_color(if is_active { fg } else { muted_fg })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.active_tab = idx;
                        this.ensure_valid_layout_for_active_tab(cx);
                        this.focus_active_editor(window, cx);
                        cx.notify();
                    }))
                    .child(if dirty {
                        div().text_color(accent).child("●").into_any_element()
                    } else {
                        div().into_any_element()
                    })
                    .child(
                        div()
                            .text_color(muted_fg.opacity(0.75))
                            .font_family("Menlo")
                            .child(format!("#{}", tab.id)),
                    )
                    .child(title)
                    .when(waiting, |el| {
                        el.child(
                            div()
                                .px_1()
                                .rounded_sm()
                                .bg(accent.opacity(0.15))
                                .text_color(accent)
                                .text_xs()
                                .child("wait"),
                        )
                    })
                    .child(
                        div()
                            .id(ElementId::Name(format!("tab-close-{}", tab.id).into()))
                            .ml_1()
                            .px_1()
                            .rounded_sm()
                            .text_color(muted_fg)
                            .hover(|s| s.text_color(fg))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab_at(idx, window, cx);
                            }))
                            .child("×"),
                    ),
            );
        }

        tabs_row = tabs_row.child(
            div()
                .id("new-tab-btn")
                .px_2p5()
                .h(px(38.0))
                .flex()
                .items_center()
                .cursor_pointer()
                .text_sm()
                .text_color(muted_fg)
                .hover(|s| s.text_color(fg))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.on_new_file(&NewFile, window, cx);
                }))
                .child("+"),
        );

        let drag_spacer = div()
            .flex_1()
            .h_full()
            .min_w(px(24.0))
            .window_control_area(WindowControlArea::Drag);

        let layout_switcher = div()
            .flex()
            .flex_row()
            .items_center()
            .rounded_sm()
            .border_1()
            .border_color(border)
            .overflow_hidden()
            .children([LayoutMode::Buffer, LayoutMode::Preview].map(|mode| {
                let selected = self.layout == mode;
                div()
                    .id(ElementId::Name(format!("layout-{}", mode.label()).into()))
                    .px_2()
                    .py_0p5()
                    .cursor_pointer()
                    .text_xs()
                    .bg(if selected {
                        accent.opacity(0.18)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .text_color(if selected { accent } else { muted_fg })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.layout = mode;
                        this.focus_active_editor(window, cx);
                        cx.notify();
                    }))
                    .child(mode.label())
            }));

        let active_preview = self
            .tabs
            .get(self.active_tab)
            .and_then(|t| t.resolved_preview(self.preview_mode, cx));
        let supports_preview = active_preview.is_some();
        let is_markdown = active_preview == Some(ResolvedPreview::Markdown);

        let right_controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .px_2()
            .child(
                div()
                    .id("toggle-sidebar-btn")
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_xs()
                    .bg(if self.sidebar_open {
                        accent.opacity(0.18)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .text_color(if self.sidebar_open { accent } else { muted_fg })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.on_toggle_sidebar(&ToggleSidebar, window, cx);
                    }))
                    .child("★"),
            )
            .when(supports_preview, |el| el.child(layout_switcher))
            .when(is_markdown, |el| {
                el.child(
                    div()
                        .id("toggle-outline-btn")
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_xs()
                        .bg(if self.show_outline {
                            accent.opacity(0.15)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .text_color(if self.show_outline { accent } else { muted_fg })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.on_toggle_outline(&ToggleOutline, window, cx);
                        }))
                        .child("TOC"),
                )
            })
            .child(
                div()
                    .id("toggle-ai-btn")
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_xs()
                    .bg(if self.ai_chat_open {
                        accent.opacity(0.18)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .text_color(if self.ai_chat_open { accent } else { muted_fg })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.on_toggle_ai_chat(&ToggleAiChat, window, cx);
                    }))
                    .child(if self.ai_running.is_some() {
                        "AI…"
                    } else {
                        "AI ⌘L"
                    }),
            )
            .child(
                div()
                    .id("open-palette-btn")
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(muted_fg)
                    .hover(|s| s.text_color(fg))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.on_toggle_palette(&ToggleCommandPalette, window, cx);
                    }))
                    .child("⌘⇧P"),
            );

        // Unified custom titlebar + tab bar (clears macOS traffic lights on the left).
        div()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .h(px(38.0))
            .bg(tab_bar_bg)
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .w(px(78.0))
                    .h_full()
                    .border_r_1()
                    .border_color(border)
                    .window_control_area(WindowControlArea::Drag),
            )
            .child(tabs_row)
            .child(drag_spacer)
            .child(right_controls)
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let accent = theme.primary;
        let muted_fg = theme.muted_foreground;
        let fg = theme.foreground;

        let (path_text, coord_badge, stats_text, preview_kind) =
            if let Some(tab) = self.tabs.get(self.active_tab) {
                let ed = tab.editor.read(cx);
                let stats = compute_stats(ed.value().as_ref());
                let path = tab
                    .path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| tab.title.to_string());
                let resolved = match tab.resolved_preview(self.preview_mode, cx) {
                    Some(ResolvedPreview::Cirru) => {
                        if tab.calcit_viewer.read(cx).is_snapshot() {
                            "Calcit Snapshot"
                        } else {
                            "Cirru"
                        }
                    }
                    Some(ResolvedPreview::Markdown) => "Markdown",
                    None => "Plain Text",
                };
                let coord = self
                    .format_active_coord(cx)
                    .unwrap_or_else(|| format!("buf:{}", tab.id));
                (
                    path,
                    coord,
                    format!("{} words · {} chars", stats.words, stats.chars),
                    resolved,
                )
            } else {
                (String::new(), String::new(), String::new(), "")
            };

        let left_text = self
            .status_message
            .as_ref()
            .map(|s| s.to_string())
            .unwrap_or(path_text);

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .h(px(24.0))
            .px_3()
            .bg(theme.tab_bar)
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(muted_fg)
            .child(div().truncate().child(left_text))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .id("copy-coord-badge")
                            .px_1p5()
                            .rounded_sm()
                            .bg(accent.opacity(0.14))
                            .text_color(accent)
                            .font_family("Menlo")
                            .cursor_pointer()
                            .hover(|s| s.text_color(fg))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_copy_buffer_coord(&CopyBufferCoord, window, cx);
                            }))
                            .child(coord_badge),
                    )
                    .child(stats_text)
                    .child(preview_kind)
                    .child(if self.soft_wrap { "Wrap" } else { "No Wrap" }),
            )
    }

    fn render_preview_pane(&self, tab: &TabDoc, cx: &mut Context<Self>) -> AnyElement {
        let Some(resolved) = tab.resolved_preview(self.preview_mode, cx) else {
            return div()
                .size_full()
                .min_w_0()
                .child(
                    Editor::new(&tab.editor)
                        .bordered(false)
                        .appearance(false)
                        .h_full(),
                )
                .into_any_element();
        };
        if resolved == ResolvedPreview::Cirru {
            // Full-bleed authentic Calcit Viewer (has its own sidebar, breadcrumbs & panels).
            return div()
                .size_full()
                .child(tab.calcit_viewer.clone())
                .into_any_element();
        }

        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.background;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let source = tab.editor.read(cx).value();
        let body = render_markdown_preview(
            ElementId::Name(format!("md-preview-{}", tab.id).into()),
            source.as_ref(),
            tab.editor.clone(),
            true,
            self.show_outline,
            cx,
        );

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_1p5()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(muted_fg)
                            .child("Markdown Preview"),
                    )
                    .child(
                        div()
                            .id("preview-close-btn")
                            .px_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(muted_fg)
                            .hover(|s| s.text_color(fg))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_layout_buffer(&LayoutBuffer, window, cx);
                            }))
                            .child("×"),
                    ),
            )
            .child(
                div()
                    .id("preview-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(body),
            )
            .into_any_element()
    }

    fn render_ai_chat_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.background;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let accent = theme.primary;
        let is_running = self.ai_running.is_some();

        let coord_hint = self
            .format_active_coord(cx)
            .unwrap_or_else(|| "buf:1".to_string());

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child("Antigravity (agy)")
                    .when(is_running, |el| {
                        el.child(div().text_color(accent).child("running..."))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("ai-clear-btn")
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(muted_fg)
                            .hover(|s| s.text_color(fg))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_ai_chat(cx);
                            }))
                            .child("Clear"),
                    )
                    .child(
                        div()
                            .id("ai-close-btn")
                            .px_1()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(muted_fg)
                            .hover(|s| s.text_color(fg))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_toggle_ai_chat(&ToggleAiChat, window, cx);
                            }))
                            .child("×"),
                    ),
            );

        let model_label = self.selected_model_label();
        let model_bar = div()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(border)
            .bg(theme.tab_bar)
            .child(
                div()
                    .id("ai-model-selector-btn")
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_1()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(muted_fg)
                    .hover(|s| s.text_color(fg))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ai_model_picker_open = !this.ai_model_picker_open;
                        cx.notify();
                    }))
                    .child(format!("Model: {model_label}"))
                    .child(if self.ai_model_picker_open { "▲" } else { "▼" }),
            )
            .when(self.ai_model_picker_open, |el| {
                let mut list = div()
                    .id("ai-model-list")
                    .max_h(px(220.0))
                    .overflow_y_scroll()
                    .border_t_1()
                    .border_color(border)
                    .bg(theme.popover)
                    .flex()
                    .flex_col();
                for (i, m) in self.ai_models.iter().enumerate() {
                    let selected = m.id == self.ai_selected_model;
                    let mid = m.id.clone();
                    list = list.child(
                        div()
                            .id(ElementId::Name(format!("ai-model-opt-{i}").into()))
                            .px_3()
                            .py_1p5()
                            .cursor_pointer()
                            .text_xs()
                            .bg(if selected {
                                accent.opacity(0.16)
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .text_color(if selected { accent } else { fg })
                            .hover(|s| s.bg(theme.muted.opacity(0.5)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.ai_selected_model = mid.clone();
                                this.ai_model_picker_open = false;
                                cx.notify();
                            }))
                            .child(m.label.clone()),
                    );
                }
                el.child(list)
            });

        let mut messages_col = div().flex().flex_col().gap_3().p_3();

        if self.ai_messages.is_empty() {
            messages_col = messages_col.child(
                div()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(theme.muted.opacity(0.25))
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("Prompt Antigravity (`agy`) directly from here.")
                    .child("It automatically receives your current buffer coordinate & CLI path so it can read and edit your live buffer (with ⌘Z undo)."),
            );
        } else {
            for (idx, msg) in self.ai_messages.iter().enumerate() {
                let (role_label, bubble_bg, text_col) = match msg.role {
                    ChatRole::User => ("You", accent.opacity(0.12), fg),
                    ChatRole::Assistant => ("Antigravity", theme.muted.opacity(0.35), fg),
                    ChatRole::System => ("System", theme.danger.opacity(0.10), theme.danger),
                };

                let content_el: AnyElement = if msg.role == ChatRole::Assistant {
                    if msg.content.is_empty() {
                        let status_text = self
                            .ai_live_status
                            .clone()
                            .unwrap_or_else(|| "Thinking...".into());
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child(status_text)
                            .into_any_element()
                    } else {
                        TextView::markdown(
                            ElementId::Name(format!("ai-msg-{idx}").into()),
                            msg.content.clone(),
                        )
                        .selectable(true)
                        .into_any_element()
                    }
                } else {
                    div()
                        .text_xs()
                        .text_color(text_col)
                        .child(msg.content.clone())
                        .into_any_element()
                };

                messages_col = messages_col.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_2p5()
                        .rounded_md()
                        .bg(bubble_bg)
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if msg.role == ChatRole::User {
                                    accent
                                } else {
                                    muted_fg
                                })
                                .child(role_label),
                        )
                        .child(content_el),
                );
            }
        }

        let current_input = self.ai_input.read(cx).value();
        let is_run_mode = strip_run_prefix(current_input.as_ref()).is_some();
        let context_label = if is_run_mode {
            format!("/RUN · {}", short_dir_label(&self.working_dir))
        } else {
            format!("Context: {coord_hint}")
        };

        let input_area = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .p_2p5()
            .border_t_1()
            .border_color(border)
            .bg(theme.tab_bar)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .text_color(if is_run_mode { accent } else { muted_fg })
                    .child(div().font_family("Menlo").truncate().child(context_label))
                    .when(!is_run_mode && self.ai_conversation_id.is_some(), |el| {
                        el.child(div().text_color(accent).child("session active"))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(div().flex_1().min_w_0().child(Input::new(&self.ai_input)))
                    .child(if is_running {
                        div()
                            .id("ai-stop-btn")
                            .px_2p5()
                            .py_1p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .bg(theme.danger)
                            .text_xs()
                            .text_color(rgb(0xffffff))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.stop_ai_chat(cx);
                            }))
                            .child("Stop")
                            .into_any_element()
                    } else {
                        div()
                            .id("ai-send-btn")
                            .px_2p5()
                            .py_1p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .bg(accent)
                            .text_xs()
                            .text_color(theme.primary_foreground)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_ai_prompt(window, cx);
                            }))
                            .child("Send")
                            .into_any_element()
                    }),
            );

        let run_card = self.render_run_card(cx);

        div()
            .w(px(360.0))
            .min_w(px(300.0))
            .h_full()
            .border_l_1()
            .border_color(border)
            .bg(bg)
            .flex()
            .flex_col()
            .child(header)
            .child(model_bar)
            .when_some(run_card, |el, card| el.child(card))
            .child(
                div()
                    .id("ai-chat-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(messages_col),
            )
            .child(input_area)
            .into_any_element()
    }

    fn render_run_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let card = self.run_card.as_ref()?;
        let theme = cx.theme();
        let border = theme.border;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let accent = theme.primary;
        let is_running = card.running.is_some();
        let has_output = !card.output.is_empty();

        let (status_label, status_color) = if is_running {
            ("Running…".to_string(), accent)
        } else if card.exit_code == Some(0) {
            ("✓ 0".to_string(), rgb(0x22c55e).into())
        } else {
            (
                format!("✗ {}", card.exit_code.unwrap_or(1)),
                theme.danger,
            )
        };

        let tail = card.tail_preview(3);
        let cmd_title = format!("$ {}", card.command);

        Some(
            div()
                .mx_2p5()
                .mt_2()
                .rounded_md()
                .border_1()
                .border_color(border)
                .bg(theme.tab_bar)
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_1p5()
                        .px_2p5()
                        .py_1p5()
                        .border_b_1()
                        .border_color(border)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(status_color)
                                        .child(status_label),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_family("Menlo")
                                        .text_color(fg)
                                        .truncate()
                                        .child(cmd_title),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .when(is_running, |el| {
                                    el.child(
                                        div()
                                            .id("run-card-stop")
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .bg(theme.danger.opacity(0.18))
                                            .text_xs()
                                            .text_color(theme.danger)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.stop_run_card(cx);
                                            }))
                                            .child("Stop"),
                                    )
                                })
                                .when(has_output, |el| {
                                    el.child(
                                        div()
                                            .id("run-card-insert")
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .hover(|s| s.text_color(fg))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.insert_run_output_to_buffer(window, cx);
                                            }))
                                            .child("Insert"),
                                    )
                                })
                                .child(
                                    div()
                                        .id("run-card-open-buf")
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .bg(accent.opacity(0.16))
                                        .text_xs()
                                        .text_color(accent)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_run_card_as_buffer(window, cx);
                                        }))
                                        .child("Buffer"),
                                )
                                .child(
                                    div()
                                        .id("run-card-dismiss")
                                        .px_1()
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(muted_fg)
                                        .hover(|s| s.text_color(fg))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(c) = this.run_card.take()
                                                && let Some(r) = c.running
                                            {
                                                r.cancel();
                                            }
                                            cx.notify();
                                        }))
                                        .child("×"),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("run-card-tail")
                        .px_2p5()
                        .py_1p5()
                        .cursor_pointer()
                        .font_family("Menlo")
                        .text_xs()
                        .text_color(muted_fg)
                        .hover(|s| s.text_color(fg))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_run_card_as_buffer(window, cx);
                        }))
                        .child(tail),
                )
                .into_any_element(),
        )
    }

    fn render_pinned_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.tab_bar;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let accent = theme.primary;
        let current_is_pinned = self.bookmarks.is_pinned(&self.working_dir);

        let current_dir_bar = div()
            .px_2()
            .py_1p5()
            .border_b_1()
            .border_color(border)
            .bg(theme.background.opacity(0.45))
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .font_family("Menlo")
                    .text_color(fg)
                    .truncate()
                    .child(short_dir_label(&self.working_dir)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("sidebar-up-dir-btn")
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .bg(theme.muted.opacity(0.45))
                            .text_xs()
                            .text_color(muted_fg)
                            .hover(|s| s.text_color(fg))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(parent) = this.working_dir.parent().map(Path::to_path_buf)
                                {
                                    this.switch_working_dir(parent, cx);
                                    cx.notify();
                                }
                            }))
                            .child("↑ Up"),
                    )
                    .child(
                        div()
                            .id("sidebar-browse-dir-btn")
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .bg(accent.opacity(0.14))
                            .text_xs()
                            .text_color(accent)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_open_folder(&OpenFolder, window, cx);
                            }))
                            .child("Browse…"),
                    ),
            );

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px_2p5()
            .py_1p5()
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(muted_fg)
                    .child("PINNED DIRS"),
            )
            .child(
                div()
                    .id("sidebar-add-folder-btn")
                    .px_1()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(muted_fg)
                    .hover(|s| s.text_color(fg))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.on_open_folder(&OpenFolder, window, cx);
                    }))
                    .child("+"),
            );

        let mut list = div()
            .id("pinned-dirs-scroll")
            .flex_1()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_0p5()
            .p_1p5();

        if self.bookmarks.pinned.is_empty() {
            list = list.child(
                div()
                    .p_2()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("Pin frequent folders below for one-click jump."),
            );
        } else {
            for (idx, dir) in self.bookmarks.pinned.iter().enumerate() {
                let is_current = *dir == self.working_dir;
                let dir_click = dir.clone();
                let dir_unpin = dir.clone();
                let name = dir_basename(dir);
                let short = short_dir_label(dir);

                list = list.child(
                    div()
                        .id(ElementId::Name(format!("pinned-dir-{idx}").into()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .px_2()
                        .py_1p5()
                        .rounded_sm()
                        .cursor_pointer()
                        .bg(if is_current {
                            accent.opacity(0.16)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| s.bg(theme.muted.opacity(0.45)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.switch_working_dir(dir_click.clone(), cx);
                            this.quick_open_open = true;
                            this.quick_open_state.update(cx, |state, cx| {
                                state.set_query("", window, cx);
                                state.focus(window, cx);
                            });
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(if is_current {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if is_current { accent } else { fg })
                                        .truncate()
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted_fg.opacity(0.75))
                                        .truncate()
                                        .child(short),
                                ),
                        )
                        .child(
                            div()
                                .id(ElementId::Name(format!("unpin-dir-{idx}").into()))
                                .px_1()
                                .text_xs()
                                .text_color(muted_fg)
                                .hover(|s| s.text_color(fg))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.bookmarks.remove_pin(&dir_unpin);
                                    cx.notify();
                                }))
                                .child("×"),
                        ),
                );
            }
        }

        let footer = div()
            .p_1p5()
            .border_t_1()
            .border_color(border)
            .child(
                div()
                    .id("pin-current-dir-btn")
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .bg(accent.opacity(0.12))
                    .text_xs()
                    .text_color(accent)
                    .truncate()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.on_pin_current_folder(&PinCurrentFolder, window, cx);
                    }))
                    .child(if current_is_pinned {
                        format!("★ Unpin {}", dir_basename(&self.working_dir))
                    } else {
                        format!("+ Pin {}", dir_basename(&self.working_dir))
                    }),
            );

        div()
            .w(px(176.0))
            .h_full()
            .border_r_1()
            .border_color(border)
            .bg(bg)
            .flex()
            .flex_col()
            .child(current_dir_bar)
            .child(header)
            .child(list)
            .child(footer)
            .into_any_element()
    }

    fn render_quick_open(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.quick_open_open {
            return div().into_any_element();
        }

        let theme = cx.theme();
        let bg = theme.popover;
        let border = theme.border;
        let muted_fg = theme.muted_foreground;
        let accent = theme.primary;
        let dir_label = short_dir_label(&self.working_dir);
        let current_is_pinned = self.bookmarks.is_pinned(&self.working_dir);
        let dir_mode = self.quick_open_query.contains('/');
        let weak_query = cx.entity().downgrade();
        let weak_confirm = cx.entity().downgrade();
        let weak_cancel = cx.entity().downgrade();

        let mut palette = Command::new(&self.quick_open_state)
            .placeholder(format!(
                "Type to open file in {dir_label} — include `/` to jump folders..."
            ))
            .max_h(px(400.0))
            .on_query(move |q, _, cx| {
                let q_owned = q.to_string();
                if let Some(entity) = weak_query.upgrade() {
                    entity.update(cx, |this, cx| {
                        this.quick_open_query = q_owned.clone();
                        if q_owned.contains('/') {
                            this.quick_dir_matches = filter_dirs_by_slash_query(
                                &this.quick_dir_pool,
                                &this.working_dir,
                                &q_owned,
                            );
                        }
                        cx.notify();
                    });
                }
            });

        if dir_mode {
            // Directory-only mode: show ONLY folders matched by `/` segments (no files).
            let mut dir_group = CommandGroup::new().label("Jump to Folder (Enter to switch cwd)");
            for cand in &self.quick_dir_matches {
                let prefix = match cand.source {
                    DirSource::Pinned => "★ ",
                    DirSource::Recent => "↳ ",
                    DirSource::Discovered => "📁 ",
                };
                dir_group =
                    dir_group.item(CommandItem::new().label(format!("{prefix}{}", cand.display)));
            }
            palette = palette
                .filterable(false)
                .highlight_matches(false)
                .group(dir_group);
        } else {
            // File mode: show ONLY first-level files in current working_dir;
            // hide dotfiles unless the user explicitly typed `.`.
            let show_hidden = self.quick_open_query.contains('.');
            let mut file_group = CommandGroup::new().label(format!("Files in {dir_label}"));
            for f in &self.quick_files {
                if !show_hidden && f.rel_path.starts_with('.') {
                    continue;
                }
                file_group = file_group.item(CommandItem::new().label(f.rel_path.clone()));
            }
            palette = palette
                .filterable(true)
                .highlight_matches(true)
                .group(file_group);
        }

        palette = palette
            .on_confirm(move |index, window, cx| {
                if let Some(entity) = weak_confirm.upgrade() {
                    entity.update(cx, |this, cx| {
                        if this.quick_open_query.contains('/') {
                            if let Some(cand) = this.quick_dir_matches.get(index.row).cloned() {
                                this.switch_working_dir(cand.path, cx);
                                this.quick_open_query.clear();
                                this.quick_open_state.update(cx, |state, cx| {
                                    state.set_query("", window, cx);
                                    state.focus(window, cx);
                                });
                            }
                        } else {
                            let show_hidden = this.quick_open_query.contains('.');
                            let entry = this
                                .quick_files
                                .iter()
                                .filter(|f| show_hidden || !f.rel_path.starts_with('.'))
                                .nth(index.row)
                                .cloned();
                            this.quick_open_open = false;
                            if let Some(entry) = entry {
                                this.open_path(entry.abs_path, None, window, cx);
                            }
                        }
                        cx.notify();
                    });
                }
            })
            .on_cancel(move |window, cx| {
                if let Some(entity) = weak_cancel.upgrade() {
                    entity.update(cx, |this, cx| {
                        this.quick_open_open = false;
                        this.focus_active_editor(window, cx);
                        cx.notify();
                    });
                }
            });

        div()
            .id("quick-open-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(0x00000055))
            .flex()
            .justify_center()
            .items_start()
            .pt(px(56.0))
            .on_click(cx.listener(|this, _, window, cx| {
                this.quick_open_open = false;
                this.focus_active_editor(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .w(px(600.0))
                    .rounded_lg()
                    .bg(bg)
                    .shadow_xl()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_3()
                            .py_1p5()
                            .border_b_1()
                            .border_color(border)
                            .text_xs()
                            .text_color(muted_fg)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(if dir_mode {
                                                accent.opacity(0.2)
                                            } else {
                                                theme.muted.opacity(0.5)
                                            })
                                            .text_color(if dir_mode { accent } else { muted_fg })
                                            .child(if dir_mode { "Folders (/)" } else { "Files" }),
                                    )
                                    .child(div().font_family("Menlo").truncate().child(dir_label)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .id("quick-open-pin-dir")
                                            .px_2()
                                            .py_0p5()
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .bg(if current_is_pinned {
                                                accent.opacity(0.22)
                                            } else {
                                                theme.muted.opacity(0.5)
                                            })
                                            .text_color(if current_is_pinned {
                                                accent
                                            } else {
                                                muted_fg
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.on_pin_current_folder(
                                                    &PinCurrentFolder,
                                                    window,
                                                    cx,
                                                );
                                                this.quick_dir_pool = collect_directory_candidates(
                                                    &this.working_dir,
                                                    &this.bookmarks,
                                                    400,
                                                );
                                                this.quick_dir_matches = filter_dirs_by_slash_query(
                                                    &this.quick_dir_pool,
                                                    &this.working_dir,
                                                    &this.quick_open_query,
                                                );
                                            }))
                                            .child(if current_is_pinned {
                                                "★ Pinned"
                                            } else {
                                                "☆ Pin"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("quick-open-switch-dir")
                                            .px_2()
                                            .py_0p5()
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .bg(accent.opacity(0.14))
                                            .text_color(accent)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.on_open_folder(&OpenFolder, window, cx);
                                            }))
                                            .child("Browse…"),
                                    ),
                            ),
                    )
                    .child(palette),
            )
            .into_any_element()
    }

    fn render_shortcuts_modal(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.shortcuts_open {
            return div().into_any_element();
        }

        let theme = cx.theme();
        let bg = theme.popover;
        let border = theme.border;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let accent = theme.primary;

        let rows: &[(&str, &str)] = &[
            ("Quick Open (Files / `/` for Folders)", "⌘P"),
            ("Command Palette", "⌘⇧P"),
            ("Toggle Preview (Markdown / Calcit)", "⌘⇧V"),
            ("Toggle Pinned Folders Sidebar", "⌘\\"),
            ("Toggle AI Chat (`agy` & `/RUN`)", "⌘L"),
            ("Toggle Markdown Outline (TOC)", "⌘⇧O"),
            ("Copy Buffer Coordinates", "⌘⇧C"),
            ("Keyboard Shortcuts", "⌘/"),
            ("New / Open / Save / Close Tab", "⌘N / ⌘O / ⌘S / ⌘W"),
            ("Next / Previous Tab", "⌘⌥→ / ⌘⌥← · ⌘1–⌘9"),
            ("Markdown Bold / Italic / Code", "⌘B / ⌘I / ⌘E"),
            ("Markdown Link / Heading", "⌘⇧K / ⌘⇧H"),
            ("Find / Select Next Occurrence / Undo", "⌘F / ⌘D / ⌘Z"),
        ];

        let mut list = div().flex().flex_col().gap_1().p_4();
        for (label, key) in rows {
            list = list.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .py_1()
                    .border_b_1()
                    .border_color(border.opacity(0.4))
                    .child(div().text_xs().text_color(fg).child(*label))
                    .child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(accent.opacity(0.14))
                            .font_family("Menlo")
                            .text_xs()
                            .text_color(accent)
                            .child(*key),
                    ),
            );
        }

        div()
            .id("shortcuts-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(0x00000055))
            .flex()
            .justify_center()
            .items_start()
            .pt(px(64.0))
            .on_click(cx.listener(|this, _, window, cx| {
                this.shortcuts_open = false;
                this.focus_active_editor(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .w(px(480.0))
                    .rounded_lg()
                    .border_1()
                    .border_color(border)
                    .bg(bg)
                    .shadow_xl()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px_4()
                            .py_2p5()
                            .border_b_1()
                            .border_color(border)
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child("Keyboard Shortcuts"),
                            )
                            .child(
                                div()
                                    .id("shortcuts-close-btn")
                                    .px_1p5()
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .hover(|s| s.text_color(fg))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.shortcuts_open = false;
                                        this.focus_active_editor(window, cx);
                                        cx.notify();
                                    }))
                                    .child("×"),
                            ),
                    )
                    .child(list),
            )
            .into_any_element()
    }

    fn render_command_palette(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.palette_open {
            return div().into_any_element();
        }

        let theme = cx.theme();
        let bg = theme.popover;
        let weak = cx.entity().downgrade();
        let weak_cancel = weak.clone();

        let palette = Command::new(&self.command_state)
            .placeholder("Type a command...")
            .highlight_matches(true)
            .max_h(px(380.0))
            .group(
                CommandGroup::new()
                    .label("File")
                    .item(
                        CommandItem::new()
                            .label("New File")
                            .keywords(["untitled", "create"])
                            .action(Box::new(NewFile)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Open File...")
                            .keywords(["load", "browse"])
                            .action(Box::new(OpenFile)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Save File")
                            .keywords(["write"])
                            .action(Box::new(SaveFile)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Close Tab")
                            .keywords(["wait", "done"])
                            .action(Box::new(CloseTab)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Quick Open File in Folder (⌘P)")
                            .keywords(["goto", "jump", "file", "dir"])
                            .action(Box::new(ToggleQuickOpen)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Switch Working Folder...")
                            .keywords(["directory", "cd", "folder", "project"])
                            .action(Box::new(OpenFolder)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Pin / Unpin Current Folder to Sidebar")
                            .keywords(["bookmark", "star", "favorite", "dir"])
                            .action(Box::new(PinCurrentFolder)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Toggle Pinned Folders Sidebar (⌘\\)")
                            .keywords(["bookmarks", "rail", "dirs"])
                            .action(Box::new(ToggleSidebar)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Toggle AI Chat (Antigravity / agy)")
                            .keywords(["ai", "chat", "agy", "antigravity", "agent"])
                            .action(Box::new(ToggleAiChat)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Copy Buffer Coordinates (for AI Agent)")
                            .keywords(["coord", "buf", "agent", "id"])
                            .action(Box::new(CopyBufferCoord)),
                    ),
            )
            .group(
                CommandGroup::new()
                    .label("Markdown")
                    .item(
                        CommandItem::new()
                            .label("Format: Bold")
                            .keywords(["strong", "**"])
                            .action(Box::new(FormatBold)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Format: Italic")
                            .keywords(["em", "*"])
                            .action(Box::new(FormatItalic)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Format: Inline Code")
                            .keywords(["backtick", "mono"])
                            .action(Box::new(FormatInlineCode)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Insert: Link")
                            .keywords(["url", "href"])
                            .action(Box::new(FormatLink)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Insert: Heading (H2)")
                            .keywords(["title", "##"])
                            .action(Box::new(InsertHeading)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Insert: Code Block")
                            .keywords(["fence", "```"])
                            .action(Box::new(InsertCodeBlock)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Insert: Table")
                            .keywords(["grid", "columns"])
                            .action(Box::new(InsertTable)),
                    ),
            )
            .group(
                CommandGroup::new()
                    .label("View & Layout")
                    .item(
                        CommandItem::new()
                            .label("Mode: Buffer (Editor)")
                            .keywords(["write", "edit", "buffer"])
                            .action(Box::new(LayoutBuffer)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Mode: Preview (Markdown / Calcit Viewer)")
                            .keywords(["read", "preview", "viewer"])
                            .action(Box::new(LayoutPreview)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Toggle Markdown Outline (TOC)")
                            .keywords(["headings", "toc"])
                            .action(Box::new(ToggleOutline)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Preview: Auto Detect (calcit.cirru / Markdown)")
                            .keywords(["auto"])
                            .action(Box::new(PreviewModeAuto)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Preview: Markdown")
                            .keywords(["md", "doc"])
                            .action(Box::new(PreviewModeMarkdown)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Preview: Cirru / Calcit Viewer")
                            .keywords(["ast", "calcit", "cirru"])
                            .action(Box::new(PreviewModeCirru)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Toggle Soft Wrap")
                            .keywords(["word wrap"])
                            .action(Box::new(ToggleSoftWrap)),
                    )
                    .item(
                        CommandItem::new()
                            .label("Toggle Light / Dark Theme")
                            .keywords(["appearance", "color"])
                            .action(Box::new(ToggleTheme)),
                    ),
            )
            .group(
                CommandGroup::new()
                    .label("Tabs")
                    .item(CommandItem::new().label("Next Tab").action(Box::new(NextTab)))
                    .item(
                        CommandItem::new()
                            .label("Previous Tab")
                            .action(Box::new(PrevTab)),
                    ),
            )
            .on_confirm(move |_, window, cx| {
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |this, cx| {
                        this.palette_open = false;
                        this.focus_active_editor(window, cx);
                        cx.notify();
                    });
                }
            })
            .on_cancel(move |window, cx| {
                if let Some(entity) = weak_cancel.upgrade() {
                    entity.update(cx, |this, cx| {
                        this.palette_open = false;
                        this.focus_active_editor(window, cx);
                        cx.notify();
                    });
                }
            });

        div()
            .id("palette-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(0x00000055))
            .flex()
            .justify_center()
            .items_start()
            .pt(px(56.0))
            .on_click(cx.listener(|this, _, window, cx| {
                this.palette_open = false;
                this.focus_active_editor(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .w(px(540.0))
                    .rounded_lg()
                    .bg(bg)
                    .shadow_xl()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(palette),
            )
            .into_any_element()
    }
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let fg = theme.foreground;

        let main_content: AnyElement = if let Some(tab) = self.tabs.get(self.active_tab) {
            match self.layout {
                LayoutMode::Buffer => div()
                    .size_full()
                    .min_w_0()
                    .child(
                        Editor::new(&tab.editor)
                            .bordered(false)
                            .appearance(false)
                            .h_full(),
                    )
                    .into_any_element(),
                LayoutMode::Preview => self.render_preview_pane(tab, cx),
            }
        } else {
            div().flex_1().into_any_element()
        };

        div()
            .relative()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_new_file))
            .on_action(cx.listener(Self::on_open_file))
            .on_action(cx.listener(Self::on_save_file))
            .on_action(cx.listener(Self::on_close_tab))
            .on_action(cx.listener(Self::on_next_tab))
            .on_action(cx.listener(Self::on_prev_tab))
            .on_action(cx.listener(|this, _: &SelectTab1, w, cx| this.select_tab_index(0, w, cx)))
            .on_action(cx.listener(|this, _: &SelectTab2, w, cx| this.select_tab_index(1, w, cx)))
            .on_action(cx.listener(|this, _: &SelectTab3, w, cx| this.select_tab_index(2, w, cx)))
            .on_action(cx.listener(|this, _: &SelectTab4, w, cx| this.select_tab_index(3, w, cx)))
            .on_action(cx.listener(|this, _: &SelectTab5, w, cx| this.select_tab_index(4, w, cx)))
            .on_action(cx.listener(|this, _: &SelectTab6, w, cx| this.select_tab_index(5, w, cx)))
            .on_action(cx.listener(|this, _: &SelectTab7, w, cx| this.select_tab_index(6, w, cx)))
            .on_action(cx.listener(|this, _: &SelectTab8, w, cx| this.select_tab_index(7, w, cx)))
            .on_action(cx.listener(|this, _: &SelectTab9, w, cx| this.select_tab_index(8, w, cx)))
            .on_action(cx.listener(Self::on_dismiss_overlay))
            .on_action(cx.listener(Self::on_toggle_palette))
            .on_action(cx.listener(Self::on_toggle_quick_open))
            .on_action(cx.listener(Self::on_open_folder))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_pin_current_folder))
            .on_action(cx.listener(Self::on_toggle_preview))
            .on_action(cx.listener(Self::on_layout_buffer))
            .on_action(cx.listener(Self::on_layout_preview))
            .on_action(cx.listener(Self::on_preview_auto))
            .on_action(cx.listener(Self::on_preview_cirru))
            .on_action(cx.listener(Self::on_preview_markdown))
            .on_action(cx.listener(Self::on_toggle_outline))
            .on_action(cx.listener(Self::on_toggle_theme))
            .on_action(cx.listener(Self::on_toggle_soft_wrap))
            .on_action(cx.listener(Self::on_format_bold))
            .on_action(cx.listener(Self::on_format_italic))
            .on_action(cx.listener(Self::on_format_inline_code))
            .on_action(cx.listener(Self::on_format_link))
            .on_action(cx.listener(Self::on_insert_heading))
            .on_action(cx.listener(Self::on_insert_code_block))
            .on_action(cx.listener(Self::on_insert_table))
            .on_action(cx.listener(Self::on_copy_buffer_coord))
            .on_action(cx.listener(Self::on_toggle_ai_chat))
            .on_action(cx.listener(Self::on_show_shortcuts))
            .on_action(cx.listener(Self::on_open_bookmarks_config))
            .on_action(cx.listener(Self::on_open_log_file))
            .on_action(cx.listener(Self::on_quit))
            .flex()
            .flex_col()
            .size_full()
            .bg(bg)
            .text_color(fg)
            .child(self.render_tab_bar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_row()
                    .when(!self.wait_mode && self.sidebar_open, |el| {
                        el.child(self.render_pinned_sidebar(cx))
                    })
                    .child(div().flex_1().min_w_0().h_full().child(main_content))
                    .when(!self.wait_mode && self.ai_chat_open, |el| {
                        el.child(self.render_ai_chat_panel(cx))
                    }),
            )
            .child(self.render_status_bar(cx))
            .child(self.render_command_palette(cx))
            .child(self.render_quick_open(cx))
            .child(self.render_shortcuts_modal(cx))
    }
}

fn strip_run_prefix(input: &str) -> Option<&str> {
    let trimmed = input.trim_start();
    if trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("/run") {
        let rest = &trimmed[4..];
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            return Some(rest.trim());
        }
    }
    None
}
