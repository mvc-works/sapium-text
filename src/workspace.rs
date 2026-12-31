use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::input::{Editor, EditorState, InputEvent, Textarea, TextareaState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, Theme, ThemeMode};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::actions::*;
use crate::ai_chat::{
    AgentContext, ChatEvent, ModelEffort, ModelGroup, ModelOption, RunningChat, build_agent_prompt,
    default_models, fetch_agy_models_async, group_models, spawn_agy_turn,
};
use crate::bookmarks::{DirectoryBookmarks, dir_basename, short_dir_label};
use crate::cirru_view::CalcitViewerView;
use crate::ipc::{
    BufferMeta, ChatMessageDto, ChatStatusDto, CursorCoord, IncomingIpc, InsertPosition,
    IpcRequest, IpcResponse, ReplaceTarget, RpcResponder, SelectionCoord, WaitHandle,
    WorkspaceInfoDto, WorkspaceSummaryDto, byte_offset_to_line_col, line_range_to_byte_range,
};
use crate::logger;
use crate::markdown_view::{compute_stats, render_markdown_preview};
use crate::quick_open::{
    DirCandidate, DirSource, DirTree, QuickFileEntry, collect_directory_candidates,
    filter_dirs_by_slash_query, resolve_dir_target, scan_dir_tree, scan_directory_files,
};
use crate::shell_runner::{RunningShell, ShellEvent, spawn_shell_command};
use crate::voice::{RunningVoice, VoiceEvent, spawn_voice_dictation};

const WELCOME_MARKDOWN: &str = r#"# Sapium Text

Fast, quiet, GPU-accelerated editor.

- `⌘P` — Open file (`/` to jump folders)
- `⌘⇧P` — Command palette
- `⌘⇧V` — Toggle preview (Markdown & `.cirru`)
- `⌘L` — Tasks & Interaction (AI or `$ <cmd>`)
- `⌘/` — All shortcuts
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutMode {
    Buffer,
    Preview,
}

impl LayoutMode {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskKind {
    Ai,
    Run,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskStatus {
    Running,
    Done(i32),
    Failed,
}

struct InteractionTask {
    id: u64,
    kind: TaskKind,
    title: String,
    cwd: PathBuf,
    model: Option<String>,
    output: String,
    live_status: Option<String>,
    status: TaskStatus,
    ai_runner: Option<RunningChat>,
    shell_runner: Option<RunningShell>,
    output_tab_id: Option<u64>,
}

impl InteractionTask {
    fn is_running(&self) -> bool {
        matches!(self.status, TaskStatus::Running)
    }

    fn cancel(&mut self) {
        if let Some(r) = self.ai_runner.take() {
            r.cancel();
        }
        if let Some(r) = self.shell_runner.take() {
            r.cancel();
        }
        if self.is_running() {
            self.status = TaskStatus::Done(130);
            self.live_status = None;
            self.output.push_str("\n[stopped]\n");
        }
    }

    fn tail_preview(&self, max_lines: usize) -> String {
        let lines: Vec<&str> = self
            .output
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect();
        if lines.is_empty() {
            return self
                .live_status
                .clone()
                .unwrap_or_else(|| {
                    if self.is_running() {
                        "Running…".into()
                    } else {
                        "(no output)".into()
                    }
                });
        }
        let start = lines.len().saturating_sub(max_lines);
        lines[start..].join("\n")
    }

    /// Format the full task record as structured Markdown so opening it as a buffer
    /// gives both raw text (`Buffer`) and structured (`Preview`) views automatically.
    fn to_markdown_document(&self) -> String {
        let kind_label = match self.kind {
            TaskKind::Ai => "AI Task",
            TaskKind::Run => "Command Task",
        };
        let status_label = match self.status {
            TaskStatus::Running => "Running".to_string(),
            TaskStatus::Done(0) => "Completed (0)".to_string(),
            TaskStatus::Done(code) => format!("Exited ({code})"),
            TaskStatus::Failed => "Failed".to_string(),
        };
        let mut meta = format!(
            "# {kind_label} #{}\n\n- **Status**: {status_label}\n- **Directory**: `{}`\n",
            self.id,
            short_dir_label(&self.cwd)
        );
        if let Some(m) = &self.model {
            meta.push_str(&format!("- **Model**: `{m}`\n"));
        }
        match self.kind {
            TaskKind::Ai => {
                meta.push_str(&format!(
                    "\n## Prompt\n\n{}\n\n## Response\n\n{}\n",
                    self.title, self.output
                ));
            }
            TaskKind::Run => {
                meta.push_str(&format!(
                    "\n## Command\n\n```sh\n{}\n```\n\n## Output\n\n```\n{}\n```\n",
                    self.title, self.output
                ));
            }
        }
        meta
    }

    fn buffer_title(&self) -> String {
        let prefix = match self.kind {
            TaskKind::Ai => "ai",
            TaskKind::Run => "run",
        };
        format!("{prefix}-{}.md", self.id)
    }
}

struct WorkspaceSpace {
    root_dir: PathBuf,
    tabs: Vec<TabDoc>,
    active_tab: usize,
    layout: LayoutMode,
    dir_tree: DirTree,
    collapsed_dirs: HashSet<PathBuf>,
    tasks: Vec<InteractionTask>,
    ai_conversation_id: Option<String>,
}

impl WorkspaceSpace {
    fn new_empty(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            tabs: Vec::new(),
            active_tab: 0,
            layout: LayoutMode::Buffer,
            dir_tree: DirTree::default(),
            collapsed_dirs: HashSet::new(),
            tasks: Vec::new(),
            ai_conversation_id: None,
        }
    }
}

pub struct Workspace {
    wait_mode: bool,
    spaces: Vec<WorkspaceSpace>,
    active_space: usize,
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
    dir_tree: DirTree,
    collapsed_dirs: HashSet<PathBuf>,
    sidebar_open: bool,
    quick_open_open: bool,
    quick_open_state: Entity<CommandState>,
    quick_open_query: String,
    quick_files: Vec<QuickFileEntry>,
    quick_dir_pool: Vec<DirCandidate>,
    quick_dir_matches: Vec<DirCandidate>,
    tasks: Vec<InteractionTask>,
    next_task_id: u64,
    ai_chat_open: bool,
    ai_input: Entity<TextareaState>,
    ai_conversation_id: Option<String>,
    ai_models: Vec<ModelOption>,
    ai_model_groups: Vec<ModelGroup>,
    ai_selected_base_model: String,
    ai_model_effort: ModelEffort,
    ai_selected_model: String,
    ai_model_picker_open: bool,
    ai_effort_picker_open: bool,
    ai_models_rx: Option<mpsc::Receiver<Vec<ModelOption>>>,
    voice_running: Option<RunningVoice>,
    voice_base_text: String,
    voice_last_partial: String,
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
            TextareaState::new(window, cx)
                .auto_grow(1, 6)
                .soft_wrap(true)
                .submit_on_enter(true)
                .placeholder("Type or dictate for AI, or `$ <cmd>`…")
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

        let canonical_working = std::fs::canonicalize(&working_dir).unwrap_or(working_dir);
        let dir_tree = if wait_mode {
            DirTree::default()
        } else {
            scan_dir_tree(&canonical_working, 24, 10)
        };

        let mut spaces: Vec<WorkspaceSpace> = Vec::new();
        let mut active_space = 0usize;
        if !wait_mode {
            for pinned_dir in &bookmarks.pinned {
                let canon = std::fs::canonicalize(pinned_dir).unwrap_or_else(|_| pinned_dir.clone());
                if !spaces.iter().any(|s| s.root_dir == canon) {
                    spaces.push(WorkspaceSpace::new_empty(canon));
                }
            }
            if let Some(pos) = spaces.iter().position(|s| s.root_dir == canonical_working) {
                active_space = pos;
            } else {
                spaces.push(WorkspaceSpace::new_empty(canonical_working.clone()));
                active_space = spaces.len() - 1;
            }
        } else {
            spaces.push(WorkspaceSpace::new_empty(canonical_working.clone()));
        }

        let initial_models = default_models();
        let initial_groups = group_models(&initial_models);
        let initial_base = initial_groups
            .first()
            .map(|g| g.base_label.clone())
            .unwrap_or_else(|| "Gemini Neon".into());
        let initial_effort = ModelEffort::Medium;
        let initial_model_id = initial_groups
            .first()
            .map(|g| g.resolve_id(initial_effort))
            .unwrap_or_else(|| "gemini-4-neon-medium".into());

        let mut ws = Self {
            wait_mode,
            spaces,
            active_space,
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
            working_dir: canonical_working,
            bookmarks,
            dir_tree,
            collapsed_dirs: HashSet::new(),
            sidebar_open: !wait_mode,
            quick_open_open: false,
            quick_open_state,
            quick_open_query: String::new(),
            quick_files: Vec::new(),
            quick_dir_pool: Vec::new(),
            quick_dir_matches: Vec::new(),
            tasks: Vec::new(),
            next_task_id: 1,
            ai_chat_open: !wait_mode,
            ai_input,
            ai_conversation_id: None,
            ai_models: initial_models,
            ai_model_groups: initial_groups,
            ai_selected_base_model: initial_base,
            ai_model_effort: initial_effort,
            ai_selected_model: initial_model_id,
            ai_model_picker_open: false,
            ai_effort_picker_open: false,
            ai_models_rx,
            voice_running: None,
            voice_base_text: String::new(),
            voice_last_partial: String::new(),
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

        // Poll IPC channel + running AI / shell task streams every 50ms,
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
                                this.poll_tasks(window, cx);
                                this.poll_voice(window, cx);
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
            IpcRequest::WorkspaceInfo => IpcResponse::ok_workspace(self.workspace_info_dto(cx)),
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
                    self.start_run_task(cmd.to_string(), cx);
                    IpcResponse::ok_chat(self.chat_status_dto())
                } else if prompt.trim().is_empty() {
                    IpcResponse::err("Prompt cannot be empty")
                } else {
                    self.ai_chat_open = true;
                    if let Some(m) = model
                        && !m.trim().is_empty()
                    {
                        self.ai_selected_model = m;
                    }
                    self.start_ai_task(prompt, cx);
                    IpcResponse::ok_chat(self.chat_status_dto())
                }
            }
            IpcRequest::ChatStatus => IpcResponse::ok_chat(self.chat_status_dto()),
            IpcRequest::ChatStop => {
                self.stop_all_tasks(cx);
                IpcResponse::ok_chat(self.chat_status_dto())
            }
            IpcRequest::ChatClear => {
                self.clear_tasks(cx);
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
        if self.ai_effort_picker_open {
            self.ai_effort_picker_open = false;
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
        let old_dir = self.working_dir.clone();
        self.working_dir = canonical.clone();
        if let Some(space) = self.spaces.get_mut(self.active_space) {
            space.root_dir = canonical.clone();
        }
        // If the old root was pinned, update the pin to the new root so the bookmark follows it.
        if old_dir != canonical && self.bookmarks.is_pinned(&old_dir) {
            self.bookmarks.remove_pin(&old_dir);
            if !self.bookmarks.is_pinned(&canonical) {
                self.bookmarks.toggle_pin(&canonical);
            }
        }
        self.bookmarks.record_visit(&canonical);
        self.dir_tree = scan_dir_tree(&canonical, 24, 10);
        self.collapsed_dirs.clear();
        self.quick_files = scan_directory_files(&canonical, 2000);
        self.quick_dir_pool = collect_directory_candidates(&canonical, &self.bookmarks, 400);
        self.quick_dir_matches = self.quick_dir_pool.clone();
        self.set_status(format!("Workspace root: {}", short_dir_label(&canonical)), cx);
    }

    fn switch_to_space(&mut self, target_idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if target_idx == self.active_space || target_idx >= self.spaces.len() {
            return;
        }
        // Save active workspace fields back into its Bookmark slot.
        if let Some(cur) = self.spaces.get_mut(self.active_space) {
            cur.root_dir = self.working_dir.clone();
            cur.tabs = std::mem::take(&mut self.tabs);
            cur.active_tab = self.active_tab;
            cur.layout = self.layout;
            cur.dir_tree = std::mem::take(&mut self.dir_tree);
            cur.collapsed_dirs = std::mem::take(&mut self.collapsed_dirs);
            cur.tasks = std::mem::take(&mut self.tasks);
            cur.ai_conversation_id = self.ai_conversation_id.take();
        }

        // Load target Bookmark slot into active workspace fields.
        self.active_space = target_idx;
        let target = &mut self.spaces[target_idx];
        let next_root = target.root_dir.clone();
        self.working_dir = next_root.clone();
        self.tabs = std::mem::take(&mut target.tabs);
        self.active_tab = target.active_tab;
        self.layout = target.layout;
        self.dir_tree = std::mem::take(&mut target.dir_tree);
        self.collapsed_dirs = std::mem::take(&mut target.collapsed_dirs);
        self.tasks = std::mem::take(&mut target.tasks);
        self.ai_conversation_id = target.ai_conversation_id.take();

        if self.dir_tree.nodes.is_empty() {
            self.dir_tree = scan_dir_tree(&next_root, 24, 10);
        }
        if self.tabs.is_empty() {
            self.open_untitled_with_content("untitled.md", "", window, cx);
        } else if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }

        self.bookmarks.record_visit(&next_root);
        self.quick_files = scan_directory_files(&next_root, 2000);
        self.quick_dir_pool = collect_directory_candidates(&next_root, &self.bookmarks, 400);
        self.quick_dir_matches = self.quick_dir_pool.clone();
        self.ensure_valid_layout_for_active_tab(cx);
        self.focus_active_editor(window, cx);
        self.set_status(format!("Workspace: {}", short_dir_label(&next_root)), cx);
    }

    fn add_new_bookmark_space(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.quick_open_open = false;
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("New Workspace — Choose Root Folder".into()),
        });
        let weak = cx.entity().downgrade();
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = cx.update(|window, cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
                            if !this.bookmarks.is_pinned(&canonical) {
                                this.bookmarks.toggle_pin(&canonical);
                            }
                            if let Some(existing) = this
                                .spaces
                                .iter()
                                .position(|s| s.root_dir == canonical)
                            {
                                this.switch_to_space(existing, window, cx);
                            } else {
                                this.spaces.push(WorkspaceSpace::new_empty(canonical));
                                let new_idx = this.spaces.len() - 1;
                                this.switch_to_space(new_idx, window, cx);
                            }
                            cx.notify();
                        });
                    }
                });
            }
        })
        .detach();
    }

    fn unpin_space_at(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(dir) = self.spaces.get(idx).map(|s| s.root_dir.clone()) else {
            return;
        };
        self.bookmarks.remove_pin(&dir);
        // Active bookmark stays open as an unpinned workspace; inactive unpinned bookmarks
        // are removed from the top bar so they don't pile up.
        if idx != self.active_space && self.spaces.len() > 1 {
            self.spaces.remove(idx);
            if idx < self.active_space {
                self.active_space -= 1;
            }
        }
        self.set_status(format!("Unpinned {}", short_dir_label(&dir)), cx);
        cx.notify();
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
                let _ = cx.update(|_window, cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            this.switch_working_dir(dir, cx);
                            this.sidebar_open = true;
                            cx.notify();
                        });
                    }
                });
            }
        })
        .detach();
    }

    fn has_running_task(&self) -> bool {
        self.tasks.iter().any(|t| t.is_running())
    }

    fn start_run_task(&mut self, raw_cmd: String, cx: &mut Context<Self>) {
        let cmd = raw_cmd.trim().to_string();
        if cmd.is_empty() {
            return;
        }

        let id = self.next_task_id;
        self.next_task_id += 1;

        // Handle `$ cd <dir>` natively so working_dir & Cmd+P stay synced.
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
            self.tasks.push(InteractionTask {
                id,
                kind: TaskKind::Run,
                title: cmd,
                cwd: self.working_dir.clone(),
                model: None,
                output: out,
                live_status: None,
                status: TaskStatus::Done(code),
                ai_runner: None,
                shell_runner: None,
                output_tab_id: None,
            });
            cx.notify();
            return;
        }

        let cwd = self.working_dir.clone();
        let running = spawn_shell_command(cmd.clone(), cwd.clone());
        self.tasks.push(InteractionTask {
            id,
            kind: TaskKind::Run,
            title: cmd,
            cwd,
            model: None,
            output: String::new(),
            live_status: Some("Running…".into()),
            status: TaskStatus::Running,
            ai_runner: None,
            shell_runner: Some(running),
            output_tab_id: None,
        });
        cx.notify();
    }

    fn workspace_info_dto(&self, cx: &App) -> WorkspaceInfoDto {
        let open_buffers: Vec<BufferMeta> = (0..self.tabs.len())
            .map(|i| self.tab_meta(i, cx))
            .collect();
        let active_buffer = open_buffers.get(self.active_tab).cloned();
        let workspaces = self
            .spaces
            .iter()
            .enumerate()
            .map(|(idx, space)| {
                let active = idx == self.active_space;
                let dir = if active {
                    &self.working_dir
                } else {
                    &space.root_dir
                };
                let count = if active {
                    self.tabs.len()
                } else {
                    space.tabs.len()
                };
                WorkspaceSummaryDto {
                    name: dir_basename(dir),
                    root_dir: dir.display().to_string(),
                    active,
                    open_buffers: count,
                }
            })
            .collect();

        WorkspaceInfoDto {
            name: dir_basename(&self.working_dir),
            root_dir: self.working_dir.display().to_string(),
            active_buffer,
            open_buffers,
            workspaces,
        }
    }

    fn start_ai_task(&mut self, prompt: String, cx: &mut Context<Self>) {
        let coord = self
            .format_active_coord(cx)
            .unwrap_or_else(|| "buf:1".to_string());
        let active_meta = self
            .tabs
            .get(self.active_tab)
            .map(|_| self.tab_meta(self.active_tab, cx));
        let active_title = active_meta
            .as_ref()
            .map(|m| m.title.clone())
            .unwrap_or_else(|| "untitled.md".to_string());
        let active_file_path = active_meta.as_ref().and_then(|m| m.path.clone());
        let selected_text = active_meta
            .as_ref()
            .filter(|m| m.selection.start_offset != m.selection.end_offset)
            .map(|m| m.selection.text.clone());
        let open_buffers: Vec<String> = (0..self.tabs.len())
            .map(|i| {
                let m = self.tab_meta(i, cx);
                let marker = if m.active { "*" } else { " " };
                let dirty = if m.dirty { " [dirty]" } else { "" };
                let loc = m.path.as_deref().unwrap_or(&m.title);
                format!("{marker} buf:{} {} ({loc}){dirty}", m.id, m.title)
            })
            .collect();
        let cwd = self.working_dir.clone();
        let exe_path = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "sapium".to_string());

        let agent_ctx = AgentContext {
            workspace_name: dir_basename(&self.working_dir),
            workspace_root: self.working_dir.display().to_string(),
            buffer_coord: coord,
            active_title,
            active_file_path,
            selected_text,
            open_buffers,
            sapium_exe: exe_path,
        };
        let full_prompt = build_agent_prompt(&prompt, &agent_ctx);

        let id = self.next_task_id;
        self.next_task_id += 1;
        let model = self.ai_selected_model.clone();
        let running = spawn_agy_turn(
            full_prompt,
            Some(model.clone()),
            self.ai_conversation_id.clone(),
            Some(cwd.clone()),
        );
        self.tasks.push(InteractionTask {
            id,
            kind: TaskKind::Ai,
            title: prompt,
            cwd,
            model: Some(model),
            output: String::new(),
            live_status: Some("Starting agy…".into()),
            status: TaskStatus::Running,
            ai_runner: Some(running),
            shell_runner: None,
            output_tab_id: None,
        });
        self.ai_model_picker_open = false;
        self.set_status(format!("Started AI task #{id}"), cx);
    }

    fn stop_task(&mut self, task_id: u64, cx: &mut Context<Self>) {
        if let Some(task) = self.tasks.iter_mut().find(|t| t.id == task_id) {
            task.cancel();
            self.set_status(format!("Stopped task #{task_id}"), cx);
        }
    }

    fn stop_all_tasks(&mut self, cx: &mut Context<Self>) {
        let mut stopped = false;
        for task in &mut self.tasks {
            if task.is_running() {
                task.cancel();
                stopped = true;
            }
        }
        if stopped {
            self.set_status("Stopped running tasks", cx);
        }
    }

    fn remove_task(&mut self, task_id: u64, cx: &mut Context<Self>) {
        if let Some(pos) = self.tasks.iter().position(|t| t.id == task_id) {
            self.tasks[pos].cancel();
            self.tasks.remove(pos);
            cx.notify();
        }
    }

    fn clear_tasks(&mut self, cx: &mut Context<Self>) {
        for task in &mut self.tasks {
            task.cancel();
        }
        self.tasks.clear();
        self.ai_conversation_id = None;
        cx.notify();
    }

    fn open_task_as_buffer(&mut self, task_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(task) = self.tasks.iter().find(|t| t.id == task_id) else {
            return;
        };
        let full_text = task.to_markdown_document();
        let existing_id = task.output_tab_id;
        let title = task.buffer_title();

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
        if let Some(task) = self.tasks.iter_mut().find(|t| t.id == task_id) {
            task.output_tab_id = Some(tab_id);
        }
        cx.notify();
    }

    fn insert_task_output_to_buffer(
        &mut self,
        task_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(text) = self
            .tasks
            .iter()
            .find(|t| t.id == task_id)
            .map(|t| t.output.clone())
        else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.insert_snippet(&text, window, cx);
        self.set_status(format!("Inserted task #{task_id} output"), cx);
    }

    fn poll_tasks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = false;
        let mut sync_tabs: Vec<(u64, String)> = Vec::new();
        let mut status_update: Option<String> = None;

        if let Some(rx) = self.ai_models_rx.as_ref()
            && let Ok(models) = rx.try_recv()
        {
            if !models.is_empty() {
                let groups = group_models(&models);
                if !groups
                    .iter()
                    .any(|g| g.base_label == self.ai_selected_base_model)
                    && let Some(first) = groups.first()
                {
                    self.ai_selected_base_model = first.base_label.clone();
                }
                self.ai_models = models;
                self.ai_model_groups = groups;
                self.sync_selected_model_id();
                changed = true;
            }
            self.ai_models_rx = None;
        }

        for task in &mut self.tasks {
            let mut task_changed = false;

            if let Some(running) = task.shell_runner.as_ref() {
                let mut finished: Option<i32> = None;
                while let Ok(ev) = running.rx.try_recv() {
                    task_changed = true;
                    match ev {
                        ShellEvent::Output(chunk) => {
                            task.live_status = None;
                            task.output.push_str(&chunk);
                        }
                        ShellEvent::Done(code) => {
                            finished = Some(code);
                        }
                    }
                }
                if let Some(code) = finished {
                    task.shell_runner = None;
                    task.live_status = None;
                    task.status = TaskStatus::Done(code);
                    task_changed = true;
                }
            }

            if let Some(running) = task.ai_runner.as_ref() {
                let mut finished: Option<i32> = None;
                while let Ok(ev) = running.rx.try_recv() {
                    task_changed = true;
                    match ev {
                        ChatEvent::ConversationId(cid) => {
                            self.ai_conversation_id = Some(cid);
                        }
                        ChatEvent::Status(status) => {
                            task.live_status = Some(status);
                        }
                        ChatEvent::Chunk(chunk) => {
                            task.live_status = None;
                            task.output.push_str(&chunk);
                        }
                        ChatEvent::Error(err) => {
                            if !task.output.is_empty() && !task.output.ends_with('\n') {
                                task.output.push('\n');
                            }
                            task.output.push_str(&format!("[error] {err}\n"));
                            task.status = TaskStatus::Failed;
                        }
                        ChatEvent::Done(code) => {
                            finished = Some(code);
                        }
                    }
                }
                if let Some(code) = finished {
                    task.ai_runner = None;
                    task.live_status = None;
                    if task.status != TaskStatus::Failed {
                        task.status = TaskStatus::Done(code);
                    }
                    status_update = Some(if code == 0 {
                        format!("Task #{} completed", task.id)
                    } else {
                        format!("Task #{} exited ({code})", task.id)
                    });
                    task_changed = true;
                }
            }

            if task_changed {
                changed = true;
                if let Some(tid) = task.output_tab_id {
                    sync_tabs.push((tid, task.to_markdown_document()));
                }
            }
        }

        for (tid, full_text) in sync_tabs {
            if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tid) {
                tab.editor.update(cx, |state, cx| {
                    state.set_value(full_text.clone(), window, cx);
                });
                tab.saved_content = full_text;
            }
        }

        // Also drain running tasks in inactive Bookmark spaces so background work keeps progressing.
        for (sidx, space) in self.spaces.iter_mut().enumerate() {
            if sidx == self.active_space {
                continue;
            }
            for task in &mut space.tasks {
                if let Some(running) = task.shell_runner.as_ref() {
                    let mut finished: Option<i32> = None;
                    while let Ok(ev) = running.rx.try_recv() {
                        match ev {
                            ShellEvent::Output(chunk) => {
                                task.live_status = None;
                                task.output.push_str(&chunk);
                            }
                            ShellEvent::Done(code) => finished = Some(code),
                        }
                    }
                    if let Some(code) = finished {
                        task.shell_runner = None;
                        task.live_status = None;
                        task.status = TaskStatus::Done(code);
                    }
                }
                if let Some(running) = task.ai_runner.as_ref() {
                    let mut finished: Option<i32> = None;
                    while let Ok(ev) = running.rx.try_recv() {
                        match ev {
                            ChatEvent::ConversationId(cid) => {
                                space.ai_conversation_id = Some(cid);
                            }
                            ChatEvent::Status(status) => task.live_status = Some(status),
                            ChatEvent::Chunk(chunk) => {
                                task.live_status = None;
                                task.output.push_str(&chunk);
                            }
                            ChatEvent::Error(err) => {
                                task.output.push_str(&format!("\n[error] {err}\n"));
                                task.status = TaskStatus::Failed;
                            }
                            ChatEvent::Done(code) => finished = Some(code),
                        }
                    }
                    if let Some(code) = finished {
                        task.ai_runner = None;
                        task.live_status = None;
                        if task.status != TaskStatus::Failed {
                            task.status = TaskStatus::Done(code);
                        }
                    }
                }
            }
        }

        if let Some(msg) = status_update {
            self.status_message = Some(msg.into());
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
        let running = self.has_running_task();
        let live_status = self
            .tasks
            .iter()
            .rev()
            .find_map(|t| t.live_status.clone());
        let mut messages = Vec::new();
        for task in &self.tasks {
            let prefix = match task.kind {
                TaskKind::Ai => "",
                TaskKind::Run => "$ ",
            };
            messages.push(ChatMessageDto {
                role: "user".into(),
                content: format!("{prefix}{}", task.title),
            });
            if !task.output.is_empty() {
                messages.push(ChatMessageDto {
                    role: "assistant".into(),
                    content: task.output.clone(),
                });
            }
        }
        ChatStatusDto {
            open: self.ai_chat_open,
            running,
            model: self.ai_selected_model.clone(),
            conversation_id: self.ai_conversation_id.clone(),
            live_status,
            messages,
        }
    }

    fn sync_selected_model_id(&mut self) {
        if let Some(group) = self
            .ai_model_groups
            .iter()
            .find(|g| g.base_label == self.ai_selected_base_model)
        {
            self.ai_selected_model = group.resolve_id(self.ai_model_effort);
        }
    }

    fn current_model_group(&self) -> Option<&ModelGroup> {
        self.ai_model_groups
            .iter()
            .find(|g| g.base_label == self.ai_selected_base_model)
            .or_else(|| self.ai_model_groups.first())
    }

    fn toggle_voice_dictation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(running) = self.voice_running.take() {
            running.stop();
            if !self.voice_last_partial.is_empty() {
                let last = std::mem::take(&mut self.voice_last_partial);
                self.voice_base_text = append_voice_segment(&self.voice_base_text, &last);
            }
            self.set_status("Voice dictation stopped", cx);
            return;
        }
        let existing = self.ai_input.read(cx).value().to_string();
        self.voice_base_text = existing;
        self.voice_last_partial.clear();
        self.voice_running = Some(spawn_voice_dictation("zh-CN"));
        let focus = self.ai_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        self.set_status("Starting voice dictation…", cx);
    }

    fn poll_voice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut events = Vec::new();
        if let Some(running) = self.voice_running.as_ref() {
            while let Ok(ev) = running.rx.try_recv() {
                events.push(ev);
            }
        }
        if events.is_empty() {
            return;
        }

        let mut finished = false;
        for ev in events {
            match ev {
                VoiceEvent::Ready => {
                    self.status_message = Some("Listening (zh-CN / EN)…".into());
                }
                VoiceEvent::Partial(text) => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    // Guard against recognizer resetting its buffer after a pause:
                    // commit the prior partial segment so previous speech is NEVER erased.
                    if !self.voice_last_partial.is_empty()
                        && is_new_utterance_reset(&self.voice_last_partial, &text)
                    {
                        let prev = std::mem::take(&mut self.voice_last_partial);
                        self.voice_base_text = append_voice_segment(&self.voice_base_text, &prev);
                    }
                    self.voice_last_partial = text.clone();
                    let combined = append_voice_segment(&self.voice_base_text, &text);
                    self.ai_input.update(cx, |input, cx| {
                        input.set_value(combined, window, cx);
                    });
                }
                VoiceEvent::Final(text) => {
                    self.voice_last_partial.clear();
                    if !text.trim().is_empty() {
                        self.voice_base_text = append_voice_segment(&self.voice_base_text, &text);
                        let committed = self.voice_base_text.clone();
                        self.ai_input.update(cx, |input, cx| {
                            input.set_value(committed, window, cx);
                        });
                    }
                }
                VoiceEvent::Error(msg) => {
                    self.status_message = Some(format!("Voice: {msg}").into());
                }
                VoiceEvent::Done => {
                    finished = true;
                }
            }
        }
        if finished {
            if !self.voice_last_partial.is_empty() {
                let last = std::mem::take(&mut self.voice_last_partial);
                self.voice_base_text = append_voice_segment(&self.voice_base_text, &last);
            }
            self.voice_running = None;
        }
        cx.notify();
    }

    fn submit_ai_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(running) = self.voice_running.take() {
            running.stop();
        }
        self.voice_base_text.clear();
        self.voice_last_partial.clear();
        let prompt = self.ai_input.read(cx).value().trim().to_string();
        if prompt.is_empty() {
            return;
        }

        self.ai_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });

        // `$ <command>` launches a command task; plain text launches an AI task.
        if let Some(cmd) = strip_run_prefix(&prompt) {
            self.start_run_task(cmd.to_string(), cx);
        } else {
            self.start_ai_task(prompt, cx);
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

        let any_task_running = self.has_running_task();

        // Level 1 Top Bar: Bookmark Workspaces (each owns its sidebar, buffers, and tasks) + `+`.
        let mut bookmarks_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_0p5()
            .px_1p5()
            .overflow_x_hidden();

        // Sidebar (Open Documents & Directory Tree) toggle icon
        bookmarks_row = bookmarks_row.child(
            div()
                .id("toggle-sidebar-btn")
                .p_1p5()
                .rounded_sm()
                .cursor_pointer()
                .text_color(if self.sidebar_open { fg } else { muted_fg })
                .hover(|s| s.bg(theme.muted.opacity(0.45)).text_color(fg))
                .tooltip(|window, cx| Tooltip::new("Toggle Sidebar (⌘\\)").build(window, cx))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.on_toggle_sidebar(&ToggleSidebar, window, cx);
                }))
                .child(
                    Icon::new(if self.sidebar_open {
                        IconName::PanelLeftClose
                    } else {
                        IconName::PanelLeftOpen
                    })
                    .xsmall(),
                ),
        );

        // Bookmark Workspaces: switching swaps the entire workspace below (sidebar, buffers, tasks).
        for (idx, space) in self.spaces.iter().enumerate() {
            let is_current = idx == self.active_space;
            let dir = if is_current {
                &self.working_dir
            } else {
                &space.root_dir
            };
            let is_pinned = self.bookmarks.is_pinned(dir);
            let name = dir_basename(dir);
            let full_tip = short_dir_label(dir);

            bookmarks_row = bookmarks_row.child(
                div()
                    .id(ElementId::Name(format!("top-bm-{idx}").into()))
                    .min_w(px(76.0))
                    .h(px(28.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_2p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .bg(if is_current {
                        active_bg
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .text_size(px(12.5))
                    .text_color(if is_current { fg } else { muted_fg })
                    .hover(|s| s.bg(theme.muted.opacity(0.35)).text_color(fg))
                    .tooltip(move |window, cx| Tooltip::new(full_tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.switch_to_space(idx, window, cx);
                    }))
                    .child(div().truncate().child(name))
                    .child(
                        div()
                            .id(ElementId::Name(format!("top-bm-pin-{idx}").into()))
                            .p_0p5()
                            .rounded_sm()
                            .text_color(if is_current {
                                muted_fg
                            } else {
                                muted_fg.opacity(0.45)
                            })
                            .hover(|s| s.text_color(fg))
                            .tooltip(move |window, cx| {
                                let label = if is_pinned {
                                    "Unpin Workspace"
                                } else {
                                    "Pin Workspace"
                                };
                                Tooltip::new(label).build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                if is_pinned {
                                    this.unpin_space_at(idx, cx);
                                } else if is_current {
                                    this.on_pin_current_folder(&PinCurrentFolder, window, cx);
                                }
                            }))
                            .child(
                                Icon::new(if is_pinned {
                                    IconName::StarFill
                                } else {
                                    IconName::Star
                                })
                                .size(px(11.0)),
                            ),
                    ),
            );
        }

        // `+` button: add a new Bookmark Workspace by choosing its base folder
        bookmarks_row = bookmarks_row.child(
            div()
                .id("top-add-bm-btn")
                .p_1p5()
                .rounded_sm()
                .cursor_pointer()
                .text_color(muted_fg.opacity(0.75))
                .hover(|s| s.bg(theme.muted.opacity(0.45)).text_color(fg))
                .tooltip(|window, cx| {
                    Tooltip::new("New Workspace…").build(window, cx)
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.add_new_bookmark_space(window, cx);
                }))
                .child(Icon::new(IconName::Plus).size(px(12.0))),
        );

        let drag_spacer = div()
            .flex_1()
            .h_full()
            .min_w(px(24.0))
            .window_control_area(WindowControlArea::Drag);

        let right_controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .px_2()
            .child(
                div()
                    .id("toggle-ai-btn")
                    .p_1p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .bg(if self.ai_chat_open {
                        accent.opacity(0.16)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .text_color(if self.ai_chat_open || any_task_running {
                        accent
                    } else {
                        muted_fg
                    })
                    .hover(|s| s.bg(theme.muted.opacity(0.45)).text_color(fg))
                    .tooltip(|window, cx| {
                        Tooltip::new("Interaction & Tasks (⌘L)").build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.on_toggle_ai_chat(&ToggleAiChat, window, cx);
                    }))
                    .child(Icon::new(IconName::SquareTerminal).xsmall()),
            )
            .child(
                div()
                    .id("open-palette-btn")
                    .p_1p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_color(muted_fg)
                    .hover(|s| s.bg(theme.muted.opacity(0.45)).text_color(fg))
                    .tooltip(|window, cx| Tooltip::new("Command Palette (⌘⇧P)").build(window, cx))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.on_toggle_palette(&ToggleCommandPalette, window, cx);
                    }))
                    .child(Icon::new(IconName::Search).xsmall()),
            );

        // Unified custom titlebar (Level 1: Directory Bookmarks + minimal icon controls).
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
                    .window_control_area(WindowControlArea::Drag),
            )
            .child(bookmarks_row)
            .child(drag_spacer)
            .child(right_controls)
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted_fg = theme.muted_foreground;
        let quiet = muted_fg.opacity(0.42);

        let (left_label, compact_coord, stats_short) =
            if let Some(tab) = self.tabs.get(self.active_tab) {
                let ed = tab.editor.read(cx);
                let pos = ed.cursor_position();
                let stats = compute_stats(ed.value().as_ref());
                let name = self
                    .status_message
                    .as_ref()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| {
                        tab.path
                            .as_ref()
                            .map(|p| short_dir_label(p))
                            .unwrap_or_else(|| tab.title.to_string())
                    });
                (
                    name,
                    format!("#{} · {}:{}", tab.id, pos.line + 1, pos.character + 1),
                    format!("{}w", stats.words),
                )
            } else {
                (String::new(), String::new(), String::new())
            };

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .h(px(22.0))
            .px_3()
            .bg(theme.background)
            .border_t_1()
            .border_color(theme.border.opacity(0.45))
            .text_xs()
            .text_color(quiet)
            .hover(|s| s.text_color(muted_fg))
            .child(div().truncate().child(left_label))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .id("copy-coord-badge")
                            .font_family("Menlo")
                            .cursor_pointer()
                            .hover(|s| s.text_color(theme.foreground))
                            .tooltip(|window, cx| {
                                Tooltip::new("Copy Buffer Coordinates (⌘⇧C)").build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_copy_buffer_coord(&CopyBufferCoord, window, cx);
                            }))
                            .child(compact_coord),
                    )
                    .child(stats_short),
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
        let bg = theme.background;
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
            .id("preview-scroll")
            .size_full()
            .bg(bg)
            .overflow_y_scroll()
            .child(body)
            .into_any_element()
    }

    fn render_center_floating_controls(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.wait_mode {
            return None;
        }
        let active_preview = self
            .tabs
            .get(self.active_tab)
            .and_then(|t| t.resolved_preview(self.preview_mode, cx))?;

        let theme = cx.theme();
        let border = theme.border;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let accent = theme.primary;
        let is_preview = self.layout == LayoutMode::Preview;
        let is_markdown_preview = is_preview && active_preview == ResolvedPreview::Markdown;

        Some(
            div()
                .absolute()
                .top_2()
                .right_3()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .p_0p5()
                .rounded_md()
                .bg(theme.tab_bar.opacity(0.92))
                .border_1()
                .border_color(border.opacity(0.85))
                .shadow_sm()
                .when(is_markdown_preview, |el| {
                    let outline_on = self.show_outline;
                    el.child(
                        div()
                            .id("center-outline-btn")
                            .p_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .bg(if outline_on {
                                accent.opacity(0.16)
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .text_color(if outline_on { accent } else { muted_fg })
                            .hover(|s| s.bg(theme.muted.opacity(0.5)).text_color(fg))
                            .tooltip(|window, cx| {
                                Tooltip::new("Toggle Outline (⌘⇧O)").build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_toggle_outline(&ToggleOutline, window, cx);
                            }))
                            .child(Icon::new(IconName::BookOpen).size(px(13.0))),
                    )
                })
                .child(
                    div()
                        .id("center-preview-toggle-btn")
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .px_1p5()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .bg(if is_preview {
                            accent.opacity(0.14)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .text_xs()
                        .text_color(if is_preview { accent } else { muted_fg })
                        .hover(|s| s.bg(theme.muted.opacity(0.5)).text_color(fg))
                        .tooltip(move |window, cx| {
                            let label = if is_preview {
                                "Switch to Buffer (⌘⇧V)"
                            } else {
                                "Preview (⌘⇧V)"
                            };
                            Tooltip::new(label).build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.on_toggle_preview(&TogglePreview, window, cx);
                        }))
                        .child(
                            Icon::new(if is_preview {
                                IconName::FileText
                            } else {
                                IconName::Eye
                            })
                            .size(px(13.0)),
                        )
                        .child(if is_preview { "Buffer" } else { "Preview" }),
                )
                .into_any_element(),
        )
    }

    fn render_interaction_rail(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.background;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let accent = theme.primary;
        let secondary = theme.secondary;
        let muted = theme.muted;
        let popover = theme.popover;
        let tab_bar = theme.tab_bar;
        let danger = theme.danger;
        let running_count = self.tasks.iter().filter(|t| t.is_running()).count();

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
                    .child("Tasks")
                    .when(running_count > 0, |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(accent)
                                .child(format!("{running_count} running")),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .when(!self.tasks.is_empty(), |el| {
                        el.child(
                            div()
                                .id("tasks-clear-btn")
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .cursor_pointer()
                                .text_xs()
                                .text_color(muted_fg)
                                .hover(|s| s.text_color(fg))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_tasks(cx);
                                }))
                                .child("Clear"),
                        )
                    })
                    .child(
                        div()
                            .id("rail-close-btn")
                            .p_0p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_color(muted_fg)
                            .hover(|s| s.text_color(fg))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_toggle_ai_chat(&ToggleAiChat, window, cx);
                            }))
                            .child(Icon::new(IconName::Close).size(px(12.0))),
                    ),
            );

        let mut cards_col = div().flex().flex_col().gap_2().p_2p5();
        if self.tasks.is_empty() {
            cards_col = cards_col.child(
                div()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(border.opacity(0.6))
                    .bg(tab_bar.opacity(0.5))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("Dispatch an AI prompt or `$ <cmd>` below.")
                    .child("Each run creates a task card here — click any card to open it as a Buffer (with Preview)."),
            );
        } else {
            // Newest task cards at top for immediate visibility.
            for task in self.tasks.iter().rev() {
                cards_col = cards_col.child(self.render_task_card(task, cx));
            }
        }

        let current_input = self.ai_input.read(cx).value();
        let is_run_mode = strip_run_prefix(current_input.as_ref()).is_some();
        let base_model_label = self.ai_selected_base_model.clone();
        let available_efforts = self
            .current_model_group()
            .map(|g| g.available_efforts())
            .unwrap_or_default();
        let has_efforts = available_efforts.len() > 1;
        let effort_label = self.ai_model_effort.short_label();

        let is_listening = self.voice_running.is_some();
        let bottom_controls = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_1p5()
            .child(if is_run_mode {
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .text_xs()
                    .child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(secondary)
                            .text_color(fg)
                            .font_family("Menlo")
                            .child("RUN"),
                    )
                    .child(
                        div()
                            .font_family("Menlo")
                            .text_color(muted_fg)
                            .truncate()
                            .child(short_dir_label(&self.working_dir)),
                    )
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("composer-model-btn")
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(muted_fg)
                            .hover(|s| s.bg(muted.opacity(0.45)).text_color(fg))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.ai_model_picker_open = !this.ai_model_picker_open;
                                this.ai_effort_picker_open = false;
                                cx.notify();
                            }))
                            .child(div().truncate().child(base_model_label))
                            .child(if self.ai_model_picker_open { "▲" } else { "▼" }),
                    )
                    .when(has_efforts, |el| {
                        el.child(
                            div()
                                .id("composer-effort-btn")
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .border_1()
                                .border_color(border.opacity(0.75))
                                .bg(secondary)
                                .cursor_pointer()
                                .text_xs()
                                .text_color(muted_fg)
                                .hover(|s| s.bg(muted).text_color(fg))
                                .tooltip(|window, cx| {
                                    Tooltip::new("Reasoning Effort (Low / Med / High)")
                                        .build(window, cx)
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.ai_effort_picker_open = !this.ai_effort_picker_open;
                                    this.ai_model_picker_open = false;
                                    cx.notify();
                                }))
                                .child(effort_label),
                        )
                    })
                    .into_any_element()
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .id("ai-voice-btn")
                            .p_1p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(if is_listening {
                                danger.opacity(0.6)
                            } else {
                                border
                            })
                            .cursor_pointer()
                            .bg(if is_listening {
                                danger.opacity(0.18)
                            } else {
                                secondary
                            })
                            .text_color(if is_listening { danger } else { muted_fg })
                            .hover(|s| {
                                s.bg(if is_listening {
                                    danger.opacity(0.28)
                                } else {
                                    muted
                                })
                                .text_color(if is_listening { danger } else { fg })
                            })
                            .tooltip(move |window, cx| {
                                let tip = if is_listening {
                                    "Stop Voice Dictation"
                                } else {
                                    "Voice Input (macOS Speech · zh-CN / EN)"
                                };
                                Tooltip::new(tip).build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_voice_dictation(window, cx);
                            }))
                            .child(
                                Icon::new(if is_listening {
                                    IconName::Square
                                } else {
                                    IconName::Mic
                                })
                                .size(px(12.0)),
                            ),
                    )
                    .child(
                        div()
                            .id("ai-send-btn")
                            .px_2p5()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(border)
                            .cursor_pointer()
                            .bg(secondary)
                            .text_xs()
                            .text_color(fg)
                            .hover(|s| s.bg(muted).border_color(muted_fg.opacity(0.6)))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_ai_prompt(window, cx);
                            }))
                            .child(if is_run_mode { "Run" } else { "Send" }),
                    ),
            );

        let model_picker = if self.ai_model_picker_open && !is_run_mode {
            let mut list = div()
                .id("ai-model-list")
                .max_h(px(200.0))
                .overflow_y_scroll()
                .rounded_sm()
                .border_1()
                .border_color(border)
                .bg(popover)
                .flex()
                .flex_col();
            for (i, g) in self.ai_model_groups.iter().enumerate() {
                let selected = g.base_label == self.ai_selected_base_model;
                let base_name = g.base_label.clone();
                list = list.child(
                    div()
                        .id(ElementId::Name(format!("ai-model-opt-{i}").into()))
                        .px_2p5()
                        .py_1()
                        .cursor_pointer()
                        .text_xs()
                        .bg(if selected {
                            accent.opacity(0.16)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .text_color(if selected { accent } else { fg })
                        .hover(|s| s.bg(muted.opacity(0.5)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.ai_selected_base_model = base_name.clone();
                            this.sync_selected_model_id();
                            this.ai_model_picker_open = false;
                            cx.notify();
                        }))
                        .child(g.base_label.clone()),
                );
            }
            Some(list.into_any_element())
        } else if self.ai_effort_picker_open && !is_run_mode && has_efforts {
            let mut row = div()
                .id("ai-effort-list")
                .p_1()
                .rounded_sm()
                .border_1()
                .border_color(border)
                .bg(popover)
                .flex()
                .flex_row()
                .items_center()
                .gap_1();
            for (i, eff) in available_efforts.iter().copied().enumerate() {
                let selected = eff == self.ai_model_effort;
                row = row.child(
                    div()
                        .id(ElementId::Name(format!("ai-effort-opt-{i}").into()))
                        .flex_1()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .flex()
                        .justify_center()
                        .text_xs()
                        .bg(if selected {
                            accent.opacity(0.18)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .text_color(if selected { accent } else { fg })
                        .hover(|s| s.bg(muted.opacity(0.5)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.ai_model_effort = eff;
                            this.sync_selected_model_id();
                            this.ai_effort_picker_open = false;
                            cx.notify();
                        }))
                        .child(eff.short_label()),
                );
            }
            Some(row.into_any_element())
        } else {
            None
        };

        let composer = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .p_2p5()
            .border_t_1()
            .border_color(border)
            .bg(tab_bar)
            .when_some(model_picker, |el, picker| el.child(picker))
            .child(
                div()
                    .w_full()
                    .font_family("Menlo")
                    .child(Textarea::new(&self.ai_input)),
            )
            .child(bottom_controls);

        div()
            .w(px(340.0))
            .min_w(px(280.0))
            .h_full()
            .border_l_1()
            .border_color(border)
            .bg(bg)
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id("tasks-rail-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(cards_col),
            )
            .child(composer)
            .into_any_element()
    }

    fn render_task_card(&self, task: &InteractionTask, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let accent = theme.primary;

        let task_id = task.id;
        let is_running = task.is_running();
        let has_output = !task.output.is_empty();
        let kind_badge = match task.kind {
            TaskKind::Ai => "AI",
            TaskKind::Run => "RUN",
        };
        let (status_label, status_color) = match task.status {
            TaskStatus::Running => ("Running…".to_string(), accent),
            TaskStatus::Done(0) => ("✓".to_string(), rgb(0x22c55e).into()),
            TaskStatus::Done(code) => (format!("✗ {code}"), theme.danger),
            TaskStatus::Failed => ("✗".to_string(), theme.danger),
        };
        let title_text = match task.kind {
            TaskKind::Ai => task.title.clone(),
            TaskKind::Run => format!("$ {}", task.title),
        };
        let tail = task.tail_preview(3);

        div()
            .rounded_md()
            .border_1()
            .border_color(if is_running {
                accent.opacity(0.45)
            } else {
                border.opacity(0.85)
            })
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
                    .border_color(border.opacity(0.65))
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
                                    .px_1()
                                    .rounded_sm()
                                    .bg(theme.secondary)
                                    .text_size(px(10.0))
                                    .font_family("Menlo")
                                    .text_color(muted_fg)
                                    .child(kind_badge),
                            )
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
                                    .text_color(fg)
                                    .truncate()
                                    .child(title_text),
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
                                        .id(ElementId::Name(format!("task-stop-{task_id}").into()))
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .bg(theme.danger.opacity(0.16))
                                        .text_xs()
                                        .text_color(theme.danger)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.stop_task(task_id, cx);
                                        }))
                                        .child("Stop"),
                                )
                            })
                            .when(has_output, |el| {
                                el.child(
                                    div()
                                        .id(ElementId::Name(format!("task-insert-{task_id}").into()))
                                        .px_1()
                                        .py_0p5()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(muted_fg)
                                        .hover(|s| s.text_color(fg))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("Insert output into active buffer")
                                                .build(window, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.insert_task_output_to_buffer(task_id, window, cx);
                                        }))
                                        .child("Insert"),
                                )
                            })
                            .child(
                                div()
                                    .id(ElementId::Name(format!("task-open-{task_id}").into()))
                                    .p_0p5()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .text_color(muted_fg)
                                    .hover(|s| s.text_color(fg))
                                    .tooltip(|window, cx| {
                                        Tooltip::new("Open as Buffer (supports Preview)")
                                            .build(window, cx)
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_task_as_buffer(task_id, window, cx);
                                    }))
                                    .child(Icon::new(IconName::FileText).size(px(12.0))),
                            )
                            .child(
                                div()
                                    .id(ElementId::Name(format!("task-dismiss-{task_id}").into()))
                                    .p_0p5()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .text_color(muted_fg.opacity(0.65))
                                    .hover(|s| s.text_color(fg))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_task(task_id, cx);
                                    }))
                                    .child(Icon::new(IconName::Close).size(px(11.0))),
                            ),
                    ),
            )
            .child(
                div()
                    .id(ElementId::Name(format!("task-tail-{task_id}").into()))
                    .px_2p5()
                    .py_1p5()
                    .cursor_pointer()
                    .font_family("Menlo")
                    .text_xs()
                    .text_color(muted_fg)
                    .hover(|s| s.text_color(fg))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_task_as_buffer(task_id, window, cx);
                    }))
                    .child(tail),
            )
            .into_any_element()
    }

    /// Level 2 Left Sidebar: Open Documents / Buffers (clean, quiet vertical list).
    fn render_pinned_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.tab_bar;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let accent = theme.primary;

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px_2p5()
            .py_1p5()
            .child(
                div()
                    .text_xs()
                    .text_color(muted_fg.opacity(0.55))
                    .child("OPEN"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_0p5()
                    .child(
                        div()
                            .id("sidebar-quick-open-btn")
                            .p_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_color(muted_fg.opacity(0.7))
                            .hover(|s| s.text_color(fg))
                            .tooltip(|window, cx| {
                                Tooltip::new("Quick Open File (⌘P)").build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_toggle_quick_open(&ToggleQuickOpen, window, cx);
                            }))
                            .child(Icon::new(IconName::Search).size(px(12.0))),
                    )
                    .child(
                        div()
                            .id("sidebar-new-doc-btn")
                            .p_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_color(muted_fg.opacity(0.7))
                            .hover(|s| s.text_color(fg))
                            .tooltip(|window, cx| Tooltip::new("New File (⌘N)").build(window, cx))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_new_file(&NewFile, window, cx);
                            }))
                            .child(Icon::new(IconName::Plus).size(px(12.0))),
                    ),
            );

        let mut list = div()
            .id("open-docs-scroll")
            .max_h(px(200.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_0p5()
            .px_1p5()
            .pb_1p5();

        for (idx, tab) in self.tabs.iter().enumerate() {
            let is_active = idx == self.active_tab;
            let dirty = tab.is_dirty(cx);
            let title = tab.title.clone();
            let full_tip = tab
                .path
                .as_ref()
                .map(|p| short_dir_label(p))
                .unwrap_or_else(|| title.to_string());

            list = list.child(
                div()
                    .id(ElementId::Name(format!("doc-item-{}", tab.id).into()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .px_2()
                    .py_1p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .bg(if is_active {
                        theme.background
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme.muted.opacity(0.4)))
                    .tooltip(move |window, cx| Tooltip::new(full_tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_tab_index(idx, window, cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .when(dirty, |el| {
                                el.child(div().text_xs().text_color(accent).child("●"))
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if is_active { fg } else { muted_fg })
                                    .truncate()
                                    .child(title),
                            ),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(format!("doc-close-{}", tab.id).into()))
                            .p_0p5()
                            .rounded_sm()
                            .text_color(muted_fg.opacity(0.5))
                            .hover(|s| s.text_color(fg))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab_at(idx, window, cx);
                            }))
                            .child(Icon::new(IconName::Close).size(px(12.0))),
                    ),
            );
        }

        let dir_header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px_2p5()
            .py_1p5()
            .border_t_1()
            .border_color(border.opacity(0.65))
            .child(
                div()
                    .text_xs()
                    .text_color(muted_fg.opacity(0.65))
                    .truncate()
                    .child(dir_basename(&self.working_dir)),
            )
            .child(
                div()
                    .id("sidebar-change-root-btn")
                    .p_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_color(muted_fg.opacity(0.5))
                    .hover(|s| s.text_color(fg))
                    .tooltip(|window, cx| {
                        Tooltip::new("Change Workspace Root Folder…").build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.on_open_folder(&OpenFolder, window, cx);
                    }))
                    .child(Icon::new(IconName::FolderOpen).size(px(11.0))),
            );

        let active_path = self.tabs.get(self.active_tab).and_then(|t| t.path.clone());
        let mut tree_list = div()
            .id("dir-tree-scroll")
            .flex_1()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_0p5()
            .px_1p5()
            .pb_2();

        // Collect all level-1 folder paths so expanding one can cleanly fold its siblings.
        let sibling_dirs: Vec<PathBuf> = self
            .dir_tree
            .nodes
            .iter()
            .filter(|n| n.is_dir)
            .map(|n| n.path.clone())
            .collect();

        for (i, node) in self.dir_tree.nodes.iter().enumerate() {
            if node.is_dir {
                let collapsed = self.collapsed_dirs.contains(&node.path);
                let toggle_path = node.path.clone();
                let siblings_for_click = sibling_dirs.clone();

                tree_list = tree_list.child(
                    div()
                        .id(ElementId::Name(format!("tree-dir-{i}").into()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .px_1p5()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(muted_fg)
                        .hover(|s| s.bg(theme.muted.opacity(0.35)).text_color(fg))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.collapsed_dirs.contains(&toggle_path) {
                                // Expanding this folder: collapse its siblings to keep the tree focused,
                                // while keeping the bookmark root strictly anchored.
                                for sib in &siblings_for_click {
                                    if sib != &toggle_path {
                                        this.collapsed_dirs.insert(sib.clone());
                                    }
                                }
                                this.collapsed_dirs.remove(&toggle_path);
                            } else {
                                this.collapsed_dirs.insert(toggle_path.clone());
                            }
                            cx.notify();
                        }))
                        .child(
                            div()
                                .w(px(10.0))
                                .text_size(px(10.0))
                                .text_color(muted_fg.opacity(0.65))
                                .child(if collapsed { "▸" } else { "▾" }),
                        )
                        .child(div().truncate().child(node.name.clone())),
                );

                if !collapsed {
                    for (j, child) in node.children.iter().enumerate() {
                        let cpath = child.path.clone();
                        let is_open_active = active_path.as_ref() == Some(&child.path);
                        let is_dir = child.is_dir;

                        tree_list = tree_list.child(
                            div()
                                .id(ElementId::Name(format!("tree-child-{i}-{j}").into()))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .pl_5()
                                .pr_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .cursor_pointer()
                                .bg(if is_open_active {
                                    theme.background
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .text_xs()
                                .text_color(if is_open_active {
                                    fg
                                } else if is_dir {
                                    muted_fg.opacity(0.65)
                                } else {
                                    muted_fg.opacity(0.78)
                                })
                                .hover(|s| s.bg(theme.muted.opacity(0.35)).text_color(fg))
                                .when(is_dir, |el| {
                                    el.tooltip(|window, cx| {
                                        Tooltip::new("Subfolder (use ⌘P to open deeper files)")
                                            .build(window, cx)
                                    })
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if !is_dir {
                                        this.open_path(cpath.clone(), None, window, cx);
                                    }
                                }))
                                .when(is_dir, |el| {
                                    el.child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(muted_fg.opacity(0.5))
                                            .child("▸"),
                                    )
                                })
                                .child(div().truncate().child(child.name.clone())),
                        );
                    }

                    if node.truncated_children > 0 {
                        let count = node.truncated_children;
                        tree_list = tree_list.child(
                            div()
                                .id(ElementId::Name(format!("tree-more-{i}").into()))
                                .pl_5()
                                .pr_2()
                                .py_0p5()
                                .cursor_pointer()
                                .text_size(px(11.0))
                                .text_color(muted_fg.opacity(0.55))
                                .hover(|s| s.text_color(fg))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.on_toggle_quick_open(&ToggleQuickOpen, window, cx);
                                }))
                                .child(format!("… +{count} more")),
                        );
                    }
                }
            } else {
                let fpath = node.path.clone();
                let is_open_active = active_path.as_ref() == Some(&node.path);

                tree_list = tree_list.child(
                    div()
                        .id(ElementId::Name(format!("tree-file-{i}").into()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .pl_4()
                        .pr_1p5()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .bg(if is_open_active {
                            theme.background
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .text_xs()
                        .text_color(if is_open_active { fg } else { muted_fg })
                        .hover(|s| s.bg(theme.muted.opacity(0.35)).text_color(fg))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_path(fpath.clone(), None, window, cx);
                        }))
                        .child(div().truncate().child(node.name.clone())),
                );
            }
        }

        if self.dir_tree.truncated_top > 0 {
            let count = self.dir_tree.truncated_top;
            tree_list = tree_list.child(
                div()
                    .id("tree-more-top")
                    .mx_1p5()
                    .mt_1()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(theme.secondary.opacity(0.55))
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .text_color(muted_fg.opacity(0.75))
                    .hover(|s| s.bg(theme.muted.opacity(0.5)).text_color(fg))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.on_toggle_quick_open(&ToggleQuickOpen, window, cx);
                    }))
                    .child(format!("… +{count} more (⌘P)")),
            );
        }

        div()
            .w(px(210.0))
            .h_full()
            .border_r_1()
            .border_color(border.opacity(0.75))
            .bg(bg)
            .flex()
            .flex_col()
            .child(header)
            .child(list)
            .child(dir_header)
            .child(tree_list)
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
            ("Toggle Interaction & Tasks (AI / `$ <cmd>`)", "⌘L"),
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

        let center_floating = self.render_center_floating_controls(cx);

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
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .relative()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .child(main_content)
                                    .when_some(center_floating, |el, pill| el.child(pill)),
                            )
                            .child(self.render_status_bar(cx)),
                    )
                    .when(!self.wait_mode && self.ai_chat_open, |el| {
                        el.child(self.render_interaction_rail(cx))
                    }),
            )
            .child(self.render_command_palette(cx))
            .child(self.render_quick_open(cx))
            .child(self.render_shortcuts_modal(cx))
    }
}

fn strip_run_prefix(input: &str) -> Option<&str> {
    let trimmed = input.trim_start();
    trimmed.strip_prefix('$').map(str::trim)
}

fn append_voice_segment(base: &str, seg: &str) -> String {
    let seg_trimmed = seg.trim();
    if seg_trimmed.is_empty() {
        return base.to_string();
    }
    if base.trim().is_empty() {
        return seg_trimmed.to_string();
    }
    if base.ends_with('\n') || base.ends_with(' ') {
        format!("{base}{seg_trimmed}")
    } else {
        format!("{base} {seg_trimmed}")
    }
}

/// Detect when macOS Speech Recognition silently resets its rolling transcript buffer
/// for a new utterance after a pause, so we commit the previous segment instead of wiping it.
fn is_new_utterance_reset(prev: &str, next: &str) -> bool {
    let prev_chars: Vec<char> = prev.trim().chars().collect();
    let next_chars: Vec<char> = next.trim().chars().collect();
    if prev_chars.len() < 4 || next_chars.is_empty() {
        return false;
    }
    let prefix_match = prev_chars
        .iter()
        .zip(next_chars.iter())
        .take_while(|(a, b)| a == b)
        .count();
    prefix_match == 0 && next_chars.len() * 2 <= prev_chars.len()
}

#[cfg(test)]
mod tests {
    use super::{append_voice_segment, is_new_utterance_reset, strip_run_prefix};
    use crate::ai_chat::{ModelEffort, default_models, group_models};

    #[::core::prelude::v1::test]
    fn parses_dollar_run_prefix() {
        assert_eq!(strip_run_prefix("$ ls -la"), Some("ls -la"));
        assert_eq!(strip_run_prefix("  $echo hi"), Some("echo hi"));
        assert_eq!(strip_run_prefix("$"), Some(""));
        assert_eq!(strip_run_prefix("explain this file"), None);
    }

    #[::core::prelude::v1::test]
    fn appends_voice_segments_without_erasing() {
        assert_eq!(append_voice_segment("", "你好"), "你好");
        assert_eq!(append_voice_segment("你好", "world"), "你好 world");
        assert!(is_new_utterance_reset("请帮我重构这个模块", "还有"));
        assert!(!is_new_utterance_reset("请帮我重构", "请帮我重构这个模块"));
    }

    #[::core::prelude::v1::test]
    fn groups_models_by_base_and_resolves_medium_default() {
        let groups = group_models(&default_models());
        let neon = groups
            .iter()
            .find(|g| g.base_label == "Gemini Neon")
            .expect("Gemini Neon group");
        assert_eq!(
            neon.resolve_id(ModelEffort::Medium),
            "gemini-4-neon-medium"
        );
        assert_eq!(neon.resolve_id(ModelEffort::High), "gemini-4-neon-high");
        assert_eq!(neon.resolve_id(ModelEffort::Low), "gemini-4-neon-low");
    }
}
