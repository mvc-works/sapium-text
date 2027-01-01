use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::input::{Editor, EditorState, InputEvent, Textarea, TextareaState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, Theme, ThemeMode};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::actions::*;
use crate::ai_chat::{
    AgentContext, ChatEvent, ModelEffort, ModelGroup, ModelOption, RunningChat, build_agent_prompt,
    default_models, fetch_agy_models_async, group_models, spawn_agy_turn,
};
use crate::binary_view::{BinaryKind, BinaryPreviewView, probe_binary_file};
use crate::bookmarks::{DirectoryBookmarks, dir_basename, short_dir_label};
use crate::cirru_view::CalcitViewerView;
use crate::dir_view::{DirViewEvent, DirViewMode, DirectoryView, format_file_size, reveal_in_finder};
use crate::env_view::{ENV_PROTECTED_MARKER, EnvPreviewView, is_env_file};
use crate::ipc::{
    ActiveFeatureStateDto, BufferMeta, ChatMessageDto, ChatStatusDto, ComposerContextDto,
    ContextSnapshotDto, CursorCoord, IncomingIpc, InsertPosition, IpcRequest, IpcResponse,
    ReplaceTarget, RpcResponder, SelectionCoord, TabSummaryDto, TaskInfoDto, WaitHandle,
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
    Env,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedPreview {
    Cirru,
    Markdown,
    Env,
}

struct TabDoc {
    id: u64,
    path: Option<PathBuf>,
    title: SharedString,
    is_scratch: bool,
    editor: Entity<EditorState>,
    calcit_viewer: Entity<CalcitViewerView>,
    env_viewer: Entity<EnvPreviewView>,
    dir_viewer: Option<Entity<DirectoryView>>,
    binary_viewer: Option<Entity<BinaryPreviewView>>,
    saved_content: String,
    disk_mtime: Option<SystemTime>,
    disk_len: u64,
    wait_handles: Vec<WaitHandle>,
    _subscription: Subscription,
    _dir_subscription: Option<Subscription>,
}

fn file_disk_stamp(path: &Path) -> (Option<SystemTime>, u64) {
    match std::fs::metadata(path) {
        Ok(meta) => (meta.modified().ok(), meta.len()),
        Err(_) => (None, 0),
    }
}

impl TabDoc {
    fn is_dir(&self) -> bool {
        self.dir_viewer.is_some()
    }

    fn is_binary(&self) -> bool {
        self.binary_viewer.is_some()
    }

    fn is_dirty(&self, cx: &App) -> bool {
        if self.is_dir() || self.is_binary() {
            return false;
        }
        self.editor.read(cx).value().as_ref() != self.saved_content.as_str()
    }

    fn is_protected_env(&self) -> bool {
        !self.is_dir() && !self.is_binary() && is_env_file(self.path.as_deref(), self.title.as_ref())
    }

    fn resolved_preview(&self, mode: PreviewMode, cx: &App) -> Option<ResolvedPreview> {
        if self.is_dir() || self.is_binary() || self.is_scratch {
            return None;
        }
        match mode {
            PreviewMode::Cirru => Some(ResolvedPreview::Cirru),
            PreviewMode::Markdown => Some(ResolvedPreview::Markdown),
            PreviewMode::Env => Some(ResolvedPreview::Env),
            PreviewMode::Auto => {
                if is_cirru_path(self.path.as_deref()) || self.calcit_viewer.read(cx).is_snapshot() {
                    Some(ResolvedPreview::Cirru)
                } else if is_markdown_tab(self.path.as_deref(), self.title.as_ref()) {
                    Some(ResolvedPreview::Markdown)
                } else if self.is_protected_env() {
                    Some(ResolvedPreview::Env)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingTaskConfirm {
    Stop(u64),
    Close(u64),
}

impl PendingTaskConfirm {
    fn task_id(self) -> u64 {
        match self {
            Self::Stop(id) | Self::Close(id) => id,
        }
    }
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

    fn pid(&self) -> Option<u32> {
        self.shell_runner.as_ref().and_then(|r| r.pid())
    }

    fn to_dto(&self) -> TaskInfoDto {
        let kind = match self.kind {
            TaskKind::Ai => "ai",
            TaskKind::Run => "cmd",
        };
        let (status, exit_code) = match self.status {
            TaskStatus::Running => ("running", None),
            TaskStatus::Done(code) => ("done", Some(code)),
            TaskStatus::Failed => ("failed", None),
        };
        TaskInfoDto {
            ref_id: format!("task:{}", self.id),
            id: self.id,
            kind: kind.to_string(),
            title: self.title.clone(),
            cwd: self.cwd.display().to_string(),
            status: status.to_string(),
            exit_code,
            pid: self.pid(),
            output_buffer_id: self.output_tab_id,
            output_bytes: self.output.len(),
            output_lines: if self.output.is_empty() {
                0
            } else {
                self.output.lines().count()
            },
            tail: self.tail_preview(5),
        }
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
    expanded_dirs: HashSet<PathBuf>,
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
            expanded_dirs: HashSet::new(),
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
    expanded_dirs: HashSet<PathBuf>,
    sidebar_open: bool,
    open_docs_scroll_handle: ScrollHandle,
    quick_open_open: bool,
    quick_open_state: Entity<CommandState>,
    quick_open_query: String,
    quick_files: Vec<QuickFileEntry>,
    quick_dir_pool: Vec<DirCandidate>,
    quick_dir_matches: Vec<DirCandidate>,
    tasks: Vec<InteractionTask>,
    next_task_id: u64,
    tasks_scroll_handle: ScrollHandle,
    pending_task_confirm: Option<PendingTaskConfirm>,
    ai_chat_open: bool,
    composer_cmd_mode: bool,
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

/// Reserved visible slot count in the left sidebar's OPEN buffers section (6 rows total,
/// including the resident `untitled` temp entry) so opening/closing files does not push or
/// shift the directory tree vertically.
const SIDEBAR_OPEN_RESERVED_ROWS: usize = 6;
const SIDEBAR_OPEN_ROW_HEIGHT_PX: f32 = 26.0;
const SIDEBAR_OPEN_ROW_GAP_PX: f32 = 2.0;
const SIDEBAR_OPEN_BOTTOM_PAD_PX: f32 = 6.0;
const SIDEBAR_OPEN_RESERVED_HEIGHT_PX: f32 = (SIDEBAR_OPEN_RESERVED_ROWS as f32)
    * SIDEBAR_OPEN_ROW_HEIGHT_PX
    + ((SIDEBAR_OPEN_RESERVED_ROWS - 1) as f32) * SIDEBAR_OPEN_ROW_GAP_PX
    + SIDEBAR_OPEN_BOTTOM_PAD_PX;

fn set_textarea_value_cursor_end(
    input: &mut TextareaState,
    value: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut Context<TextareaState>,
) {
    let value: SharedString = value.into();
    if input.value() != value {
        input.select_all(window, cx);
        input.replace(value, window, cx);
    }
    let end = input.text().len();
    if input.selected_range() != (end..end) {
        input.set_selected_range(end..end, cx);
    }
}

fn set_editor_value_cursor_end(
    state: &mut EditorState,
    value: String,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) {
    if state.value().as_ref() != value.as_str() {
        state.select_all(window, cx);
        state.replace(value, window, cx);
    } else {
        let end = state.text().len();
        if state.selected_range() != (end..end) {
            state.set_selected_range(end..end, cx);
        }
    }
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
        let default_group = initial_groups
            .iter()
            .find(|g| g.base_label.to_ascii_lowercase().contains("helium"))
            .or_else(|| initial_groups.first());
        let initial_base = default_group
            .map(|g| g.base_label.clone())
            .unwrap_or_else(|| "Gemini Helium".into());
        let initial_effort = ModelEffort::Medium;
        let initial_model_id = default_group
            .map(|g| g.resolve_id(initial_effort))
            .unwrap_or_else(|| "gemini-helium-medium".into());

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
            expanded_dirs: HashSet::new(),
            sidebar_open: !wait_mode,
            open_docs_scroll_handle: ScrollHandle::new(),
            quick_open_open: false,
            quick_open_state,
            quick_open_query: String::new(),
            quick_files: Vec::new(),
            quick_dir_pool: Vec::new(),
            quick_dir_matches: Vec::new(),
            tasks: Vec::new(),
            next_task_id: 1,
            tasks_scroll_handle: ScrollHandle::new(),
            pending_task_confirm: None,
            ai_chat_open: !wait_mode,
            composer_cmd_mode: false,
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
            ws.open_or_focus_scratch_buffer(window, cx);
            ws.status_message = None;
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
            let id = self.open_or_focus_scratch_buffer(window, cx);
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

    fn tab_feature_kind(&self, idx: usize, cx: &App) -> &'static str {
        let Some(tab) = self.tabs.get(idx) else {
            return "none";
        };
        if tab.is_dir() {
            return "dir_view";
        }
        if tab.is_binary() {
            return "binary_view";
        }
        if idx == self.active_tab && self.layout == LayoutMode::Preview {
            return match tab.resolved_preview(self.preview_mode, cx) {
                Some(ResolvedPreview::Markdown) => "markdown_preview",
                Some(ResolvedPreview::Cirru) => {
                    if tab.calcit_viewer.read(cx).is_snapshot() {
                        "calcit_viewer"
                    } else {
                        "cirru_preview"
                    }
                }
                Some(ResolvedPreview::Env) => "env_preview",
                None => "text_editor",
            };
        }
        "text_editor"
    }

    fn linked_task_ref_for_tab(&self, tab_id: u64) -> Option<String> {
        self.tasks
            .iter()
            .find(|t| t.output_tab_id == Some(tab_id))
            .map(|t| format!("task:{}", t.id))
    }

    fn tab_meta(&self, idx: usize, cx: &App) -> BufferMeta {
        let tab = &self.tabs[idx];
        let view_kind = self.tab_feature_kind(idx, cx).to_string();
        let ref_id = format!("buf:{}", tab.id);
        if tab.is_dir() || tab.is_binary() {
            return BufferMeta {
                ref_id,
                id: tab.id,
                active: idx == self.active_tab,
                view_kind,
                title: tab.title.to_string(),
                path: tab.path.as_ref().map(|p| p.display().to_string()),
                dirty: false,
                temporary: false,
                protected: false,
                lines: 0,
                chars: 0,
                bytes: if tab.is_binary() {
                    tab.disk_len as usize
                } else {
                    0
                },
                cursor: CursorCoord {
                    line: 1,
                    col: 1,
                    offset: 0,
                },
                selection: SelectionCoord {
                    start_offset: 0,
                    end_offset: 0,
                    start_line: 1,
                    start_col: 1,
                    end_line: 1,
                    end_col: 1,
                    text: String::new(),
                },
            };
        }
        let protected = tab.is_protected_env();
        let ed = tab.editor.read(cx);
        let value = ed.value();
        let text = value.as_ref();
        let pos = ed.cursor_position();
        let sel = ed.selected_range();
        let (start_line, start_col) = byte_offset_to_line_col(text, sel.start);
        let (end_line, end_col) = byte_offset_to_line_col(text, sel.end);
        let sel_text = if protected {
            if sel.start != sel.end {
                ENV_PROTECTED_MARKER.to_string()
            } else {
                String::new()
            }
        } else {
            ed.selected_text().to_string()
        };

        BufferMeta {
            ref_id,
            id: tab.id,
            active: idx == self.active_tab,
            view_kind,
            title: tab.title.to_string(),
            path: tab.path.as_ref().map(|p| p.display().to_string()),
            dirty: tab.is_dirty(cx),
            temporary: tab.is_scratch,
            protected,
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
                text: sel_text,
            },
        }
    }

    fn format_active_coord(&self, cx: &App) -> Option<String> {
        let tab = self.tabs.get(self.active_tab)?;
        let feature = self.tab_feature_kind(self.active_tab, cx);
        match feature {
            "dir_view" => {
                if let Some(dv) = &tab.dir_viewer {
                    let view = dv.read(cx);
                    let q = view.active_query_text();
                    let base = view.short_status_label(SystemTime::now());
                    if q.is_empty() {
                        Some(format!("buf:{} [{base}]", tab.id))
                    } else {
                        Some(format!("buf:{} [{base} query=\"{q}\"]", tab.id))
                    }
                } else {
                    Some(format!("buf:{} [dir_view]", tab.id))
                }
            }
            "binary_view" => {
                if let Some(bv) = &tab.binary_viewer {
                    Some(format!("buf:{} [{}]", tab.id, bv.read(cx).short_status_label()))
                } else {
                    Some(format!("buf:{} [binary_view]", tab.id))
                }
            }
            "env_preview" => {
                let mode = tab.env_viewer.read(cx).mask_mode_str();
                Some(format!("buf:{} [env_preview:{mode}]", tab.id))
            }
            "calcit_viewer" | "cirru_preview" => {
                let (_, _, _, sel_ref, _) = tab.calcit_viewer.read(cx).context_info(tab.id);
                if let Some(sr) = sel_ref {
                    Some(sr)
                } else {
                    Some(format!("buf:{} [{feature}]", tab.id))
                }
            }
            "markdown_preview" => Some(format!("buf:{} [markdown_preview]", tab.id)),
            _ => {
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
        }
    }

    fn effective_active_dir(&self, cx: &App) -> PathBuf {
        let dir_view_dir = self
            .tabs
            .get(self.active_tab)
            .and_then(|t| t.dir_viewer.as_ref())
            .map(|dv| dv.read(cx).active_directory());
        resolve_effective_active_dir(&self.working_dir, dir_view_dir.as_deref())
    }

    fn context_snapshot_dto(&self, cx: &App) -> ContextSnapshotDto {
        let now = SystemTime::now();
        let workspace_ref = format!("ws:{}", self.active_space + 1);
        let workspace_name = dir_basename(&self.working_dir);
        let workspace_root = self.working_dir.display().to_string();
        let active_dir = self.effective_active_dir(cx).display().to_string();

        let (active_tab_ref, active_feature, feature_state) =
            if let Some(tab) = self.tabs.get(self.active_tab) {
                let tab_ref = format!("buf:{}", tab.id);
                let feature = self.tab_feature_kind(self.active_tab, cx);
                let state = match feature {
                    "dir_view" => {
                        if let Some(dv) = &tab.dir_viewer {
                            ActiveFeatureStateDto::DirView(dv.read(cx).status_dto(tab.id, now))
                        } else {
                            ActiveFeatureStateDto::None
                        }
                    }
                    "binary_view" => {
                        if let Some(bv) = &tab.binary_viewer {
                            bv.read(cx)
                                .context_info(tab_ref.clone(), tab.title.to_string())
                        } else {
                            ActiveFeatureStateDto::None
                        }
                    }
                    "env_preview" => {
                        let (mask_mode, entry_count, sensitive_count, keys) =
                            tab.env_viewer.read(cx).context_info();
                        ActiveFeatureStateDto::EnvPreview {
                            tab_ref: tab_ref.clone(),
                            title: tab.title.to_string(),
                            path: tab.path.as_ref().map(|p| p.display().to_string()),
                            protected: true,
                            mask_mode: mask_mode.to_string(),
                            entry_count,
                            sensitive_count,
                            keys,
                        }
                    }
                    "calcit_viewer" | "cirru_preview" => {
                        let (is_snapshot, package, open_panels, selected_ref, selected_expr) =
                            tab.calcit_viewer.read(cx).context_info(tab.id);
                        ActiveFeatureStateDto::CirruView {
                            tab_ref: tab_ref.clone(),
                            title: tab.title.to_string(),
                            path: tab.path.as_ref().map(|p| p.display().to_string()),
                            is_snapshot,
                            package,
                            open_panels,
                            selected_ref,
                            selected_expr,
                        }
                    }
                    "markdown_preview" => {
                        let src = tab.editor.read(cx).value();
                        let headings: Vec<String> = src
                            .lines()
                            .filter(|l| l.trim_start().starts_with('#'))
                            .take(30)
                            .map(|l| l.trim().to_string())
                            .collect();
                        ActiveFeatureStateDto::MarkdownPreview {
                            tab_ref: tab_ref.clone(),
                            title: tab.title.to_string(),
                            path: tab.path.as_ref().map(|p| p.display().to_string()),
                            dirty: tab.is_dirty(cx),
                            linked_task_ref: self.linked_task_ref_for_tab(tab.id),
                            outline_open: self.show_outline,
                            lines: src.lines().count().max(1),
                            headings,
                        }
                    }
                    _ => {
                        let meta = self.tab_meta(self.active_tab, cx);
                        let coord_ref = if meta.selection.start_offset != meta.selection.end_offset {
                            format!(
                                "buf:{}#L{}:C{}-L{}:C{}",
                                meta.id,
                                meta.selection.start_line,
                                meta.selection.start_col,
                                meta.selection.end_line,
                                meta.selection.end_col
                            )
                        } else {
                            format!("buf:{}#L{}:C{}", meta.id, meta.cursor.line, meta.cursor.col)
                        };
                        ActiveFeatureStateDto::TextEditor {
                            tab_ref: tab_ref.clone(),
                            coord_ref,
                            title: meta.title,
                            path: meta.path,
                            dirty: meta.dirty,
                            temporary: tab.is_scratch,
                            protected: meta.protected,
                            linked_task_ref: self.linked_task_ref_for_tab(tab.id),
                            lines: meta.lines,
                            bytes: meta.bytes,
                            cursor: meta.cursor,
                            selection: meta.selection,
                        }
                    }
                };
                (Some(tab_ref), feature.to_string(), state)
            } else {
                (None, "none".to_string(), ActiveFeatureStateDto::None)
            };

        let open_tabs: Vec<TabSummaryDto> = (0..self.tabs.len())
            .map(|i| {
                let tab = &self.tabs[i];
                let feature = self.tab_feature_kind(i, cx).to_string();
                let linked_task_ref = self.linked_task_ref_for_tab(tab.id);
                let detail = if let Some(dv) = &tab.dir_viewer {
                    let view = dv.read(cx);
                    let base = view.short_status_label(now);
                    let q = view.active_query_text();
                    if q.is_empty() {
                        base
                    } else {
                        format!("{base} query=\"{q}\"")
                    }
                } else if let Some(bv) = &tab.binary_viewer {
                    format!(
                        "{} ({})",
                        bv.read(cx).short_status_label(),
                        format_file_size(tab.disk_len)
                    )
                } else if tab.is_protected_env() {
                    let (mode, count, _, _) = tab.env_viewer.read(cx).context_info();
                    format!("env ({count} keys, {mode})")
                } else {
                    let m = self.tab_meta(i, cx);
                    format!("L{}:C{} ({} lines)", m.cursor.line, m.cursor.col, m.lines)
                };
                TabSummaryDto {
                    ref_id: format!("buf:{}", tab.id),
                    id: tab.id,
                    active: i == self.active_tab,
                    feature,
                    title: tab.title.to_string(),
                    path: tab.path.as_ref().map(|p| p.display().to_string()),
                    dirty: tab.is_dirty(cx),
                    temporary: tab.is_scratch,
                    protected: tab.is_protected_env(),
                    linked_task_ref,
                    detail,
                }
            })
            .collect();

        let current_input = self.ai_input.read(cx).value();
        let composer_is_cmd =
            self.composer_cmd_mode || strip_run_prefix(current_input.as_ref()).is_some();
        let composer = ComposerContextDto {
            rail_open: self.ai_chat_open,
            mode: if composer_is_cmd { "cmd" } else { "ai" }.to_string(),
            model: self.ai_selected_model.clone(),
            voice_listening: self.voice_running.is_some(),
            draft_non_empty: !current_input.trim().is_empty(),
        };

        let tasks: Vec<TaskInfoDto> = self.tasks.iter().map(|t| t.to_dto()).collect();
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
                    ref_id: format!("ws:{}", idx + 1),
                    name: dir_basename(dir),
                    root_dir: dir.display().to_string(),
                    active,
                    pinned: self.bookmarks.is_pinned(dir),
                    open_buffers: count,
                }
            })
            .collect();

        ContextSnapshotDto {
            workspace_ref,
            workspace_name,
            workspace_root,
            active_dir,
            active_tab_ref,
            active_feature,
            feature_state,
            composer,
            open_tabs,
            tasks,
            workspaces,
        }
    }

    fn active_feature_prompt_summary(&self, cx: &App) -> String {
        let ctx = self.context_snapshot_dto(cx);
        match &ctx.feature_state {
            ActiveFeatureStateDto::DirView(dv) => {
                let mut lines = vec![format!(
                    "Active feature: dir_view ({} · mode={} · cirru={} · matched={}/{})",
                    dv.ref_id, dv.mode, dv.cirru_mode, dv.matched_count, dv.total_files
                )];
                if !dv.query.is_empty() {
                    lines.push(format!("  Current query: {}", dv.query));
                }
                if let Some(err) = &dv.query_error {
                    lines.push(format!("  Query error: {err}"));
                }
                if let Some(sel) = &dv.selected_path {
                    let sref = dv.selected_ref.as_deref().unwrap_or("selected");
                    lines.push(format!("  Selected item ({sref}): {sel}"));
                }
                if !dv.entries.is_empty() {
                    lines.push("  Visible entries:".to_string());
                    for e in dv.entries.iter().take(15) {
                        lines.push(format!(
                            "    - {} [{}] {}",
                            e.ref_id, e.type_label, e.rel_path
                        ));
                    }
                }
                lines.join("\n")
            }
            ActiveFeatureStateDto::BinaryView {
                tab_ref,
                binary_kind,
                sub_tab,
                magic_summary,
                hex_offset_ref,
                duration,
                dimensions,
                ..
            } => {
                let mut extras = Vec::new();
                if let Some(d) = duration {
                    extras.push(format!("duration={d}"));
                }
                if let Some(dim) = dimensions {
                    extras.push(format!("size={dim}"));
                }
                let extra_str = if extras.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", extras.join(" · "))
                };
                format!(
                    "Active feature: binary_view ({tab_ref} · kind={binary_kind} · tab={sub_tab} · {magic_summary} · {hex_offset_ref}{extra_str})"
                )
            }
            ActiveFeatureStateDto::CirruView {
                tab_ref,
                is_snapshot,
                package,
                open_panels,
                selected_ref,
                selected_expr,
                ..
            } => {
                let mut lines = vec![format!(
                    "Active feature: {} ({tab_ref} · pkg={:?})",
                    if *is_snapshot { "calcit_viewer" } else { "cirru_preview" },
                    package
                )];
                if !open_panels.is_empty() {
                    lines.push(format!("  Open panels: {}", open_panels.join(", ")));
                }
                if let Some(sr) = selected_ref {
                    lines.push(format!(
                        "  Selected node ({sr}): {}",
                        selected_expr.as_deref().unwrap_or("")
                    ));
                }
                lines.join("\n")
            }
            ActiveFeatureStateDto::EnvPreview {
                tab_ref,
                mask_mode,
                entry_count,
                sensitive_count,
                keys,
                ..
            } => {
                let key_names: Vec<&str> = keys.iter().take(20).map(|k| k.key.as_str()).collect();
                format!(
                    "Active feature: env_preview ({tab_ref} · mask={mask_mode} · {entry_count} keys, {sensitive_count} sensitive; values hidden)\n  Keys: {}",
                    key_names.join(", ")
                )
            }
            ActiveFeatureStateDto::MarkdownPreview {
                tab_ref,
                outline_open,
                lines,
                ..
            } => {
                format!(
                    "Active feature: markdown_preview ({tab_ref} · outline={outline_open} · {lines} lines)"
                )
            }
            ActiveFeatureStateDto::TextEditor {
                coord_ref,
                temporary,
                linked_task_ref,
                ..
            } => {
                let temp_part = if *temporary {
                    " · temp plain-text buffer (unsaved)"
                } else {
                    ""
                };
                let task_part = linked_task_ref
                    .as_deref()
                    .map(|t| format!(" · linked {t}"))
                    .unwrap_or_default();
                format!("Active feature: text_editor ({coord_ref}{temp_part}{task_part})")
            }
            ActiveFeatureStateDto::None => "Active feature: none".to_string(),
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
            IpcRequest::ContextSnapshot => IpcResponse::ok_context(self.context_snapshot_dto(cx)),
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
                    if self.tabs[idx].is_dir() {
                        IpcResponse::err("Buffer is a directory view, not a text file")
                    } else if self.tabs[idx].is_binary() {
                        IpcResponse::err(
                            "[BINARY FILE — preview only; cannot read as UTF-8 text]",
                        )
                    } else if self.tabs[idx].is_protected_env() {
                        IpcResponse::err(ENV_PROTECTED_MARKER)
                    } else {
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
                }
                None => IpcResponse::err(format!("Buffer {:?} not found", id)),
            },
            IpcRequest::WriteBuffer { id, text } => match self.resolve_tab_index(id) {
                Some(idx) if self.tabs[idx].is_dir() => {
                    IpcResponse::err("Buffer is a directory view, not a text file")
                }
                Some(idx) if self.tabs[idx].is_binary() => {
                    IpcResponse::err("Buffer is a read-only binary file")
                }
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
                Some(idx) if self.tabs[idx].is_dir() => {
                    IpcResponse::err("Buffer is a directory view, not a text file")
                }
                Some(idx) if self.tabs[idx].is_binary() => {
                    IpcResponse::err("Buffer is a read-only binary file")
                }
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
                Some(idx) if self.tabs[idx].is_dir() => {
                    IpcResponse::err("Buffer is a directory view, not a text file")
                }
                Some(idx) if self.tabs[idx].is_binary() => {
                    IpcResponse::err("Buffer is a read-only binary file")
                }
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
                Some(idx) if self.tabs[idx].is_dir() => {
                    IpcResponse::err("Buffer is a directory view, not a text file")
                }
                Some(idx) if self.tabs[idx].is_binary() => {
                    IpcResponse::err("Buffer is a read-only binary file")
                }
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
                    self.start_run_task_with_opts(cmd.to_string(), None, false, window, cx);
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
            IpcRequest::DirViewControl {
                path,
                mode,
                query,
                dotfiles,
                clear,
                git_parent,
            } => {
                let target = path
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.effective_active_dir(cx));
                let canonical = std::fs::canonicalize(&target).unwrap_or(target);
                if !canonical.is_dir() {
                    IpcResponse::err(format!("Not a directory: {}", canonical.display()))
                } else {
                    self.open_dir_view(canonical, window, cx);
                    let tab_id = self.tabs[self.active_tab].id;
                    if let Some(dv) = self.tabs[self.active_tab].dir_viewer.clone() {
                        let mut err_msg: Option<String> = None;
                        dv.update(cx, |view, cx| {
                            if clear {
                                view.clear_all_filters(window, cx);
                            }
                            if let Some(show) = dotfiles {
                                view.set_dotfiles(show, cx);
                            }
                            if let Some(show_parent) = git_parent {
                                view.set_show_parent_git_changes(show_parent, cx);
                            }
                            if let Some(m) = mode.as_deref() {
                                match m.to_ascii_lowercase().as_str() {
                                    "recent" => view.set_mode(DirViewMode::Recent, cx),
                                    "columns" | "column" | "cols" => {
                                        view.set_mode(DirViewMode::Columns, cx)
                                    }
                                    "tree" => view.set_mode(DirViewMode::Tree, cx),
                                    "git" => {
                                        view.refresh_git(cx);
                                        if view.has_git_repo() {
                                            view.set_mode(DirViewMode::Git, cx);
                                        } else {
                                            err_msg = Some(
                                                "Current directory is not inside a Git repository"
                                                    .to_string(),
                                            );
                                        }
                                    }
                                    other => {
                                        err_msg = Some(format!(
                                            "Unknown directory view mode '{other}' (expected recent, columns, tree, or git)"
                                        ));
                                    }
                                }
                            }
                            if err_msg.is_none()
                                && let Some(q) = query
                                && let Err(e) = view.apply_cirru_query_str(q, window, cx)
                            {
                                err_msg = Some(e);
                            }
                        });
                        if let Some(e) = err_msg {
                            IpcResponse::err(e)
                        } else {
                            let dto = dv.read(cx).status_dto(tab_id, SystemTime::now());
                            IpcResponse::ok_dir_view(dto)
                        }
                    } else {
                        IpcResponse::err("Failed to open directory view")
                    }
                }
            }
            IpcRequest::DirViewStatus => {
                let target_idx = if self
                    .tabs
                    .get(self.active_tab)
                    .is_some_and(|t| t.is_dir())
                {
                    Some(self.active_tab)
                } else {
                    self.tabs.iter().rposition(|t| t.is_dir())
                };
                match target_idx {
                    Some(idx) => {
                        let tab_id = self.tabs[idx].id;
                        if let Some(dv) = &self.tabs[idx].dir_viewer {
                            IpcResponse::ok_dir_view(
                                dv.read(cx).status_dto(tab_id, SystemTime::now()),
                            )
                        } else {
                            IpcResponse::err("No directory view found")
                        }
                    }
                    None => IpcResponse::err(
                        "No open Directory View in active workspace (run `sapium dir view` to open one)",
                    ),
                }
            }
            IpcRequest::DirViewOpen { target } => {
                let target_idx = if self
                    .tabs
                    .get(self.active_tab)
                    .is_some_and(|t| t.is_dir())
                {
                    Some(self.active_tab)
                } else {
                    self.tabs.iter().rposition(|t| t.is_dir())
                };
                match target_idx.and_then(|idx| self.tabs[idx].dir_viewer.clone()) {
                    Some(dv) => {
                        let resolved = dv.read(cx).resolve_open_target(&target, SystemTime::now());
                        match resolved {
                            Ok((path, is_dir)) => {
                                if is_dir {
                                    self.open_dir_view(path, window, cx);
                                } else {
                                    self.open_path(path, None, window, cx);
                                }
                                IpcResponse::ok_context(self.context_snapshot_dto(cx))
                            }
                            Err(msg) => IpcResponse::err(msg),
                        }
                    }
                    None => IpcResponse::err(
                        "No open Directory View in active workspace (run `sapium dir view` first)",
                    ),
                }
            }
            IpcRequest::TaskList => {
                let list: Vec<TaskInfoDto> = self.tasks.iter().map(|t| t.to_dto()).collect();
                IpcResponse::ok_tasks(list)
            }
            IpcRequest::TaskRun {
                command,
                cwd,
                open_buffer,
            } => {
                if command.trim().is_empty() {
                    IpcResponse::err("Command cannot be empty")
                } else {
                    let custom_cwd = cwd.map(PathBuf::from);
                    if let Some(ref dir) = custom_cwd
                        && !dir.is_dir()
                    {
                        IpcResponse::err(format!("Working directory does not exist: {}", dir.display()))
                    } else {
                        self.ai_chat_open = true;
                        match self.start_run_task_with_opts(
                            command,
                            custom_cwd,
                            open_buffer,
                            window,
                            cx,
                        ) {
                            Some(tid) => match self.tasks.iter().find(|t| t.id == tid) {
                                Some(t) => IpcResponse::ok_task(t.to_dto()),
                                None => IpcResponse::err("Task disappeared after start"),
                            },
                            None => IpcResponse::err("Command cannot be empty"),
                        }
                    }
                }
            }
            IpcRequest::TaskLogs { id, tail } => match self.tasks.iter().find(|t| t.id == id) {
                Some(task) => {
                    let text = if let Some(n) = tail {
                        let lines: Vec<&str> = task.output.lines().collect();
                        let start = lines.len().saturating_sub(n);
                        let mut out = lines[start..].join("\n");
                        if !out.is_empty() && task.output.ends_with('\n') {
                            out.push('\n');
                        }
                        out
                    } else {
                        task.output.clone()
                    };
                    IpcResponse::ok_task_logs(text, task.to_dto())
                }
                None => IpcResponse::err(format!("Task #{id} not found")),
            },
            IpcRequest::TaskStop { id } => {
                if self.tasks.iter().any(|t| t.id == id) {
                    self.stop_task(id, window, cx);
                    match self.tasks.iter().find(|t| t.id == id) {
                        Some(t) => IpcResponse::ok_task(t.to_dto()),
                        None => IpcResponse::err(format!("Task #{id} not found")),
                    }
                } else {
                    IpcResponse::err(format!("Task #{id} not found"))
                }
            }
            IpcRequest::TaskRestart { id, open_buffer } => {
                match self.restart_task(id, open_buffer, window, cx) {
                    Ok(dto) => IpcResponse::ok_task(dto),
                    Err(msg) => IpcResponse::err(msg),
                }
            }
            IpcRequest::TaskOpenBuffer { id } => {
                if self.tasks.iter().any(|t| t.id == id) {
                    self.open_task_as_buffer(id, window, cx);
                    match self.tasks.iter().find(|t| t.id == id) {
                        Some(t) => IpcResponse::ok_task(t.to_dto()),
                        None => IpcResponse::err(format!("Task #{id} not found")),
                    }
                } else {
                    IpcResponse::err(format!("Task #{id} not found"))
                }
            }
            IpcRequest::TaskRemove { id } => {
                if self.tasks.iter().any(|t| t.id == id) {
                    self.remove_task(id, cx);
                    IpcResponse::ok_message(format!("Removed task #{id}"))
                } else {
                    IpcResponse::err(format!("Task #{id} not found"))
                }
            }
        };
        responder.send(response);
    }

    fn create_editor(
        &self,
        initial_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (
        Entity<EditorState>,
        Entity<CalcitViewerView>,
        Entity<EnvPreviewView>,
        Subscription,
    ) {
        let soft_wrap = self.soft_wrap;
        let text = initial_text.to_string();
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .default_value(text.clone())
                .line_number(true)
                .soft_wrap(soft_wrap)
        });
        let calcit_viewer = cx.new(|_| CalcitViewerView::new(&text));
        let env_viewer = cx.new(|_| EnvPreviewView::new(&text));
        let viewer_clone = calcit_viewer.clone();
        let env_clone = env_viewer.clone();
        let subscription =
            cx.subscribe_in(&editor, window, move |this, ed, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let val = ed.read(cx).value();
                    viewer_clone.update(cx, |v, cx| {
                        v.sync_source(val.as_ref());
                        cx.notify();
                    });
                    env_clone.update(cx, |v, cx| {
                        v.sync_source(val.as_ref());
                        cx.notify();
                    });
                    this.status_message = None;
                    cx.notify();
                }
            });
        (editor, calcit_viewer, env_viewer, subscription)
    }

    fn open_or_focus_scratch_buffer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        if let Some(idx) = self.tabs.iter().position(|t| t.is_scratch) {
            self.active_tab = idx;
            self.layout = LayoutMode::Buffer;
            self.focus_active_editor(window, cx);
            self.set_status(
                "Focused temporary buffer (save with ⌘S to create another)",
                cx,
            );
            return self.tabs[idx].id;
        }
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let (editor, calcit_viewer, env_viewer, subscription) =
            self.create_editor("", window, cx);
        self.tabs.push(TabDoc {
            id,
            path: None,
            title: "untitled".into(),
            is_scratch: true,
            editor,
            calcit_viewer,
            env_viewer,
            dir_viewer: None,
            binary_viewer: None,
            saved_content: String::new(),
            disk_mtime: None,
            disk_len: 0,
            wait_handles: Vec::new(),
            _subscription: subscription,
            _dir_subscription: None,
        });
        self.active_tab = self.tabs.len() - 1;
        self.layout = LayoutMode::Buffer;
        self.focus_active_editor(window, cx);
        id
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
        let (editor, calcit_viewer, env_viewer, subscription) =
            self.create_editor(content, window, cx);
        self.tabs.push(TabDoc {
            id,
            path: None,
            title: title.to_string().into(),
            is_scratch: false,
            editor,
            calcit_viewer,
            env_viewer,
            dir_viewer: None,
            binary_viewer: None,
            saved_content: content.to_string(),
            disk_mtime: None,
            disk_len: 0,
            wait_handles: Vec::new(),
            _subscription: subscription,
            _dir_subscription: None,
        });
        self.active_tab = self.tabs.len() - 1;
        self.focus_active_editor(window, cx);
        id
    }

    fn open_dir_view(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
        if let Some(idx) = self
            .tabs
            .iter()
            .position(|t| t.is_dir() && t.path.as_ref() == Some(&canonical))
        {
            self.active_tab = idx;
            self.scroll_active_doc_into_view();
            if let Some(dv) = self.tabs[idx].dir_viewer.clone() {
                dv.update(cx, |view, cx| view.refresh(cx));
            }
            cx.notify();
            return;
        }

        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let (editor, calcit_viewer, env_viewer, subscription) = self.create_editor("", window, cx);
        let dir_viewer = cx.new(|cx| DirectoryView::new(canonical.clone(), window, cx));
        let dir_sub = cx.subscribe_in(
            &dir_viewer,
            window,
            |this, _, event: &DirViewEvent, window, cx| match event {
                DirViewEvent::OpenFile(path) => {
                    this.open_path(path.clone(), None, window, cx);
                }
                DirViewEvent::OpenDirAsTab(dir) => {
                    this.open_dir_view(dir.clone(), window, cx);
                }
                DirViewEvent::AddAsWorkspace(dir) => {
                    this.add_folder_as_workspace(dir.clone(), window, cx);
                }
                DirViewEvent::Renamed { from, to } => {
                    for tab in &mut this.tabs {
                        if tab.path.as_ref() == Some(from) {
                            tab.path = Some(to.clone());
                            let new_title = if tab.is_dir() {
                                format!("{}/", dir_basename(to))
                            } else {
                                to.file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("untitled")
                                    .to_string()
                            };
                            tab.title = new_title.into();
                        }
                    }
                    this.dir_tree = scan_dir_tree(&this.working_dir, 24, 10);
                    cx.notify();
                }
                DirViewEvent::Trashed(trashed_path) => {
                    logger::info(
                        "dir_view",
                        format!("Moved to Trash: {}", trashed_path.display()),
                    );
                    this.dir_tree = scan_dir_tree(&this.working_dir, 24, 10);
                    cx.notify();
                }
                DirViewEvent::TreeMutated => {
                    this.dir_tree = scan_dir_tree(&this.working_dir, 24, 10);
                    cx.notify();
                }
                DirViewEvent::Status(msg) => {
                    this.set_status(msg.clone(), cx);
                }
            },
        );
        let title = format!("{}/", dir_basename(&canonical));
        self.tabs.push(TabDoc {
            id,
            path: Some(canonical),
            title: title.into(),
            is_scratch: false,
            editor,
            calcit_viewer,
            env_viewer,
            dir_viewer: Some(dir_viewer),
            binary_viewer: None,
            saved_content: String::new(),
            disk_mtime: None,
            disk_len: 0,
            wait_handles: Vec::new(),
            _subscription: subscription,
            _dir_subscription: Some(dir_sub),
        });
        self.active_tab = self.tabs.len() - 1;
        self.layout = LayoutMode::Buffer;
        self.scroll_active_doc_into_view();
        cx.notify();
    }

    fn open_binary_view(
        &mut self,
        canonical: PathBuf,
        kind: BinaryKind,
        wait_handle: Option<WaitHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("binary")
            .to_string();
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let (editor, calcit_viewer, env_viewer, subscription) = self.create_editor("", window, cx);
        let binary_viewer = cx.new(|cx| BinaryPreviewView::new(canonical.clone(), kind, window, cx));
        let (disk_mtime, disk_len) = file_disk_stamp(&canonical);
        let mut wait_handles = Vec::new();
        if let Some(handle) = wait_handle {
            wait_handles.push(handle);
        }
        self.tabs.push(TabDoc {
            id,
            path: Some(canonical),
            title: title.into(),
            is_scratch: false,
            editor,
            calcit_viewer,
            env_viewer,
            dir_viewer: None,
            binary_viewer: Some(binary_viewer),
            saved_content: String::new(),
            disk_mtime,
            disk_len,
            wait_handles,
            _subscription: subscription,
            _dir_subscription: None,
        });
        self.active_tab = self.tabs.len() - 1;
        self.layout = LayoutMode::Buffer;
        self.scroll_active_doc_into_view();
        cx.notify();
    }

    fn open_path(
        &mut self,
        path: PathBuf,
        wait_handle: Option<WaitHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
        if canonical.is_dir() && !self.wait_mode {
            self.open_dir_view(canonical, window, cx);
            return;
        }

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

        if let Some(bin_kind) = probe_binary_file(&canonical) {
            self.open_binary_view(canonical, bin_kind, wait_handle, window, cx);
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
        let (editor, calcit_viewer, env_viewer, subscription) =
            self.create_editor(&content, window, cx);
        let is_snapshot = is_cirru_path(Some(&canonical)) && calcit_viewer.read(cx).is_snapshot();
        let is_env = is_env_file(Some(&canonical), &title);
        let mut wait_handles = Vec::new();
        if let Some(handle) = wait_handle {
            wait_handles.push(handle);
        }

        let (disk_mtime, disk_len) = file_disk_stamp(&canonical);

        self.tabs.push(TabDoc {
            id,
            path: Some(canonical),
            title: title.into(),
            is_scratch: false,
            editor,
            calcit_viewer,
            env_viewer,
            dir_viewer: None,
            binary_viewer: None,
            saved_content: content,
            disk_mtime,
            disk_len,
            wait_handles,
            _subscription: subscription,
            _dir_subscription: None,
        });
        self.active_tab = self.tabs.len() - 1;
        if (is_snapshot || is_env) && !self.wait_mode {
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
            if tab.is_dir() {
                continue;
            }
            let Some(path) = tab.path.clone() else {
                continue;
            };
            let (mtime, len) = file_disk_stamp(&path);
            if mtime == tab.disk_mtime && len == tab.disk_len {
                continue;
            }
            tab.disk_mtime = mtime;
            tab.disk_len = len;

            if let Some(bv) = &tab.binary_viewer {
                bv.update(cx, |v, cx| v.reload(cx));
                changed = true;
                continue;
            }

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
                tab.env_viewer.update(cx, |v, cx| {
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

    fn scroll_active_doc_into_view(&self) {
        if self.active_tab < self.tabs.len() {
            self.open_docs_scroll_handle.scroll_to_item(self.active_tab);
        }
    }

    fn focus_active_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.scroll_active_doc_into_view();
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
        self.open_or_focus_scratch_buffer(window, cx);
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

    fn refresh_open_dir_git_views(&mut self, cx: &mut Context<Self>) {
        let dir_views: Vec<_> = self
            .tabs
            .iter()
            .filter_map(|t| t.dir_viewer.clone())
            .collect();
        for dv in dir_views {
            dv.update(cx, |v, cx| v.refresh_git(cx));
        }
    }

    fn on_save_file(&mut self, _: &SaveFile, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        let Some(tab) = self.tabs.get_mut(self.active_tab) else {
            return;
        };
        if tab.is_dir() || tab.is_binary() {
            return;
        }
        let content = tab.editor.read(cx).value().to_string();

        if let Some(path) = tab.path.clone() {
            match std::fs::write(&path, &content) {
                Ok(()) => {
                    tab.saved_content = content;
                    let (mtime, len) = file_disk_stamp(&path);
                    tab.disk_mtime = mtime;
                    tab.disk_len = len;
                    self.refresh_open_dir_git_views(cx);
                    self.set_status(format!("Saved {}", path.display()), cx);
                }
                Err(err) => {
                    self.set_status(format!("Save failed: {err}"), cx);
                }
            }
        } else {
            let dir = self.working_dir.clone();
            let default_name = if tab.is_scratch {
                "untitled.txt".to_string()
            } else {
                tab.title.to_string()
            };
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
                                            tab.is_scratch = false;
                                            tab.title = path
                                                .file_name()
                                                .and_then(|n| n.to_str())
                                                .unwrap_or("untitled")
                                                .to_string()
                                                .into();
                                            tab.path = Some(path.clone());
                                            this.refresh_open_dir_git_views(cx);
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
        // Keep the workspace's single temporary scratch buffer resident (not closable in normal mode).
        if !self.wait_mode && self.tabs[idx].is_scratch {
            return;
        }
        // Dropping TabDoc drops any `--wait` WaitHandles, unblocking waiting CLI processes.
        self.tabs.remove(idx);

        if self.tabs.is_empty() {
            if self.wait_mode {
                window.remove_window();
                return;
            }
            self.open_or_focus_scratch_buffer(window, cx);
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
        if self.pending_task_confirm.take().is_some() {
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

    fn space_root_dir(&self, idx: usize) -> &Path {
        if idx == self.active_space {
            &self.working_dir
        } else {
            &self.spaces[idx].root_dir
        }
    }

    fn enforce_single_unpinned_space(&mut self, keep_idx: Option<usize>) {
        let pinned_flags: Vec<bool> = (0..self.spaces.len())
            .map(|i| self.bookmarks.is_pinned(self.space_root_dir(i)))
            .collect();
        let to_evict = select_unpinned_indices_to_evict(&pinned_flags, self.active_space, keep_idx);
        for idx in to_evict {
            if idx < self.spaces.len() && idx != self.active_space {
                for t in &mut self.spaces[idx].tasks {
                    t.cancel();
                }
                self.spaces.remove(idx);
                if idx < self.active_space {
                    self.active_space -= 1;
                }
            }
        }
        // Always keep the single temporary (unpinned) workspace at the rightmost slot.
        if let Some(cur) = self.spaces.get_mut(self.active_space) {
            cur.root_dir = self.working_dir.clone();
        }
        let updated_flags: Vec<bool> = (0..self.spaces.len())
            .map(|i| self.bookmarks.is_pinned(self.space_root_dir(i)))
            .collect();
        if let Some((u_idx, new_active)) =
            compute_rightmost_unpinned_move(&updated_flags, self.active_space)
        {
            let slot = self.spaces.remove(u_idx);
            self.spaces.push(slot);
            self.active_space = new_active;
        }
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
        // Deduplicate if another inactive space had the same root_dir.
        let mut dup_indices: Vec<usize> = self
            .spaces
            .iter()
            .enumerate()
            .filter_map(|(i, s)| (i != self.active_space && s.root_dir == canonical).then_some(i))
            .collect();
        dup_indices.sort_unstable_by(|a, b| b.cmp(a));
        for idx in dup_indices {
            for t in &mut self.spaces[idx].tasks {
                t.cancel();
            }
            self.spaces.remove(idx);
            if idx < self.active_space {
                self.active_space -= 1;
            }
        }
        self.enforce_single_unpinned_space(Some(self.active_space));
        self.bookmarks.record_visit(&canonical);
        self.dir_tree = scan_dir_tree(&canonical, 24, 10);
        self.expanded_dirs.clear();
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
            cur.expanded_dirs = std::mem::take(&mut self.expanded_dirs);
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
        self.expanded_dirs = std::mem::take(&mut target.expanded_dirs);
        self.tasks = std::mem::take(&mut target.tasks);
        self.ai_conversation_id = target.ai_conversation_id.take();
        self.scroll_active_doc_into_view();

        if self.dir_tree.nodes.is_empty() {
            self.dir_tree = scan_dir_tree(&next_root, 24, 10);
        }
        if !self.tabs.iter().any(|t| t.is_scratch) {
            let id = self.next_tab_id;
            self.next_tab_id += 1;
            let (editor, calcit_viewer, env_viewer, subscription) =
                self.create_editor("", window, cx);
            self.tabs.insert(
                0,
                TabDoc {
                    id,
                    path: None,
                    title: "untitled".into(),
                    is_scratch: true,
                    editor,
                    calcit_viewer,
                    env_viewer,
                    dir_viewer: None,
                    binary_viewer: None,
                    saved_content: String::new(),
                    disk_mtime: None,
                    disk_len: 0,
                    wait_handles: Vec::new(),
                    _subscription: subscription,
                    _dir_subscription: None,
                },
            );
            if self.tabs.len() > 1 {
                self.active_tab += 1;
            }
        }
        if self.tabs.len() == 1 && self.tabs[0].is_scratch {
            self.open_dir_view(next_root.clone(), window, cx);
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

    fn add_folder_as_workspace(
        &mut self,
        dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
        if !canonical.is_dir() {
            return;
        }
        if !self.bookmarks.is_pinned(&canonical) {
            self.bookmarks.toggle_pin(&canonical);
        }
        if let Some(existing) = self.spaces.iter().position(|s| s.root_dir == canonical) {
            self.switch_to_space(existing, window, cx);
        } else {
            self.spaces.push(WorkspaceSpace::new_empty(canonical));
            let new_idx = self.spaces.len() - 1;
            self.switch_to_space(new_idx, window, cx);
        }
        self.enforce_single_unpinned_space(None);
        cx.notify();
    }

    fn open_or_replace_temp_space(
        &mut self,
        dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
        if !canonical.is_dir() {
            return;
        }
        if let Some(existing) = (0..self.spaces.len()).find(|&i| self.space_root_dir(i) == canonical)
        {
            self.switch_to_space(existing, window, cx);
            cx.notify();
            return;
        }
        if self.bookmarks.is_pinned(&canonical) {
            self.add_folder_as_workspace(canonical, window, cx);
            return;
        }

        let existing_temp = (0..self.spaces.len())
            .find(|&i| !self.bookmarks.is_pinned(self.space_root_dir(i)));
        if let Some(temp_idx) = existing_temp {
            if self.active_space != temp_idx {
                self.switch_to_space(temp_idx, window, cx);
            }
            for t in &mut self.tasks {
                t.cancel();
            }
            self.tasks.clear();
            self.ai_conversation_id = None;
            self.tabs.retain(|t| t.is_scratch);
            self.active_tab = 0;

            self.working_dir = canonical.clone();
            if let Some(space) = self.spaces.get_mut(self.active_space) {
                space.root_dir = canonical.clone();
            }
            self.bookmarks.record_visit(&canonical);
            self.dir_tree = scan_dir_tree(&canonical, 24, 10);
            self.expanded_dirs.clear();
            self.quick_files = scan_directory_files(&canonical, 2000);
            self.quick_dir_pool = collect_directory_candidates(&canonical, &self.bookmarks, 400);
            self.quick_dir_matches = self.quick_dir_pool.clone();
            self.open_dir_view(canonical.clone(), window, cx);
            self.enforce_single_unpinned_space(Some(self.active_space));
            self.set_status(
                format!("Swapped temporary workspace to {}", short_dir_label(&canonical)),
                cx,
            );
        } else {
            self.spaces.push(WorkspaceSpace::new_empty(canonical.clone()));
            let new_idx = self.spaces.len() - 1;
            self.switch_to_space(new_idx, window, cx);
            self.enforce_single_unpinned_space(Some(self.active_space));
            self.set_status(
                format!("Temporary workspace: {}", short_dir_label(&canonical)),
                cx,
            );
        }
        cx.notify();
    }

    fn prompt_temp_space_folder(
        &mut self,
        swapping: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        self.quick_open_open = false;
        let prompt = if swapping {
            "Swap Temporary Workspace — Choose Folder"
        } else {
            "New Temporary Workspace — Choose Folder"
        };
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        let weak = cx.entity().downgrade();
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = cx.update(|window, cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            this.open_or_replace_temp_space(dir, window, cx);
                        });
                    }
                });
            }
        })
        .detach();
    }

    fn pin_space_at(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx >= self.spaces.len() {
            return;
        }
        let dir = self.space_root_dir(idx).to_path_buf();
        if !self.bookmarks.is_pinned(&dir) {
            self.bookmarks.toggle_pin(&dir);
        }
        self.set_status(format!("Pinned {}", short_dir_label(&dir)), cx);
        cx.notify();
    }

    fn unpin_space_at(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx >= self.spaces.len() {
            return;
        }
        let dir = self.space_root_dir(idx).to_path_buf();
        self.bookmarks.remove_pin(&dir);
        if idx != self.active_space && self.spaces.len() > 1 {
            // Unpinning an inactive workspace removes it from the top bar immediately.
            for t in &mut self.spaces[idx].tasks {
                t.cancel();
            }
            self.spaces.remove(idx);
            if idx < self.active_space {
                self.active_space -= 1;
            }
        } else {
            // Active workspace becomes the single temporary workspace; evict any older temp one.
            self.enforce_single_unpinned_space(Some(self.active_space));
        }
        self.set_status(format!("Unpinned {}", short_dir_label(&dir)), cx);
        cx.notify();
    }

    fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.sidebar_open = !self.sidebar_open;
        cx.notify();
    }

    fn on_open_workspace_dir_view(
        &mut self,
        _: &OpenWorkspaceDirView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        let dir = self.working_dir.clone();
        self.open_dir_view(dir, window, cx);
    }

    fn on_pin_current_folder(
        &mut self,
        _: &PinCurrentFolder,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        let active_idx = self.active_space;
        if self.bookmarks.is_pinned(&self.working_dir) {
            self.unpin_space_at(active_idx, cx);
        } else {
            self.sidebar_open = true;
            self.pin_space_at(active_idx, cx);
        }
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
            let active_dir = self.effective_active_dir(cx);
            self.quick_open_query.clear();
            self.quick_files = scan_directory_files(&active_dir, 2000);
            self.quick_dir_pool =
                collect_directory_candidates(&active_dir, &self.bookmarks, 400);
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

    fn start_run_task_with_opts(
        &mut self,
        raw_cmd: String,
        custom_cwd: Option<PathBuf>,
        open_buf: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let tid = self.start_run_task_inner(raw_cmd, custom_cwd, window, cx)?;
        if open_buf {
            self.open_task_as_buffer(tid, window, cx);
        }
        Some(tid)
    }

    fn start_run_task_inner(
        &mut self,
        raw_cmd: String,
        custom_cwd: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let cmd = raw_cmd.trim().to_string();
        if cmd.is_empty() {
            return None;
        }

        let id = self.next_task_id;
        self.next_task_id += 1;
        let base_dir = self.effective_active_dir(cx);

        // Handle `cd <dir>` natively so active dir & Cmd+P stay synced.
        if custom_cwd.is_none() && (cmd == "cd" || cmd.starts_with("cd ")) {
            let arg = cmd.strip_prefix("cd").unwrap_or("").trim();
            let target = if arg.is_empty() {
                resolve_dir_target(&base_dir, "~")
            } else {
                resolve_dir_target(&base_dir, arg)
            };
            let on_dir_view = self
                .tabs
                .get(self.active_tab)
                .is_some_and(|t| t.is_dir());
            let (out, code, result_cwd) = match std::fs::canonicalize(&target) {
                Ok(canonical) if canonical.is_dir() => {
                    if on_dir_view {
                        self.open_dir_view(canonical.clone(), window, cx);
                    } else {
                        self.switch_working_dir(canonical.clone(), cx);
                    }
                    (format!("cwd -> {}\n", canonical.display()), 0, canonical)
                }
                _ => (
                    format!("cd: no such directory: {}\n", target.display()),
                    1,
                    base_dir,
                ),
            };
            self.tasks.push(InteractionTask {
                id,
                kind: TaskKind::Run,
                title: cmd,
                cwd: result_cwd,
                model: None,
                output: out,
                live_status: None,
                status: TaskStatus::Done(code),
                ai_runner: None,
                shell_runner: None,
                output_tab_id: None,
            });
            self.tasks_scroll_handle.scroll_to_bottom();
            cx.notify();
            return Some(id);
        }

        let cwd = custom_cwd
            .map(|d| std::fs::canonicalize(&d).unwrap_or(d))
            .unwrap_or(base_dir);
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
        self.tasks_scroll_handle.scroll_to_bottom();
        cx.notify();
        Some(id)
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
                    ref_id: format!("ws:{}", idx + 1),
                    name: dir_basename(dir),
                    root_dir: dir.display().to_string(),
                    active,
                    pinned: self.bookmarks.is_pinned(dir),
                    open_buffers: count,
                }
            })
            .collect();

        WorkspaceInfoDto {
            name: dir_basename(&self.working_dir),
            root_dir: self.working_dir.display().to_string(),
            active_dir: self.effective_active_dir(cx).display().to_string(),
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
        let active_protected = active_meta.as_ref().is_some_and(|m| m.protected);
        let selected_text = if active_protected {
            None
        } else {
            active_meta
                .as_ref()
                .filter(|m| m.selection.start_offset != m.selection.end_offset)
                .map(|m| m.selection.text.clone())
        };
        let open_buffers: Vec<String> = (0..self.tabs.len())
            .map(|i| {
                let m = self.tab_meta(i, cx);
                let marker = if m.active { "*" } else { " " };
                let dirty = if m.dirty { " [dirty]" } else { "" };
                let extra = if self.tabs[i].is_binary() {
                    " [binary]"
                } else if self.tabs[i].is_scratch {
                    " [temp plain-text]"
                } else if m.protected {
                    " [PROTECTED: .env — hidden]"
                } else {
                    ""
                };
                let loc = m.path.as_deref().unwrap_or(&m.title);
                format!("{marker} buf:{} {} ({loc}){dirty}{extra}", m.id, m.title)
            })
            .collect();
        let active_tasks: Vec<String> = self
            .tasks
            .iter()
            .map(|t| {
                let kind = match t.kind {
                    TaskKind::Ai => "ai",
                    TaskKind::Run => "cmd",
                };
                let status = match t.status {
                    TaskStatus::Running => "running".to_string(),
                    TaskStatus::Done(c) => format!("done({c})"),
                    TaskStatus::Failed => "failed".to_string(),
                };
                let pid_part = t
                    .pid()
                    .map(|p| format!(" · pid {p}"))
                    .unwrap_or_default();
                let buf_part = t
                    .output_tab_id
                    .map(|b| format!(" · buf:{b}"))
                    .unwrap_or_default();
                format!(
                    "- task:{} [{kind} · {status}{pid_part}{buf_part}] {}",
                    t.id, t.title
                )
            })
            .collect();
        let cwd = self.effective_active_dir(cx);
        let exe_path = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "sapium".to_string());

        let agent_ctx = AgentContext {
            workspace_ref: format!("ws:{}", self.active_space + 1),
            workspace_name: dir_basename(&self.working_dir),
            workspace_root: self.working_dir.display().to_string(),
            active_dir: cwd.display().to_string(),
            active_feature_summary: self.active_feature_prompt_summary(cx),
            buffer_coord: coord,
            active_title,
            active_file_path,
            active_protected,
            selected_text,
            open_buffers,
            active_tasks,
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
        self.tasks_scroll_handle.scroll_to_bottom();
        self.ai_model_picker_open = false;
        self.set_status(format!("Started AI task #{id}"), cx);
    }

    fn sync_task_buffer(&mut self, task_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some((tid, full_text)) = self
            .tasks
            .iter()
            .find(|t| t.id == task_id)
            .and_then(|t| t.output_tab_id.map(|tid| (tid, t.to_markdown_document())))
        else {
            return;
        };
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tid) {
            tab.editor.update(cx, |state, cx| {
                set_editor_value_cursor_end(state, full_text.clone(), window, cx);
            });
            tab.saved_content = full_text;
        }
    }

    fn stop_task(&mut self, task_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(task) = self.tasks.iter_mut().find(|t| t.id == task_id) {
            task.cancel();
            self.sync_task_buffer(task_id, window, cx);
            self.set_status(format!("Stopped task #{task_id}"), cx);
        }
    }

    fn restart_task(
        &mut self,
        task_id: u64,
        open_buf: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<TaskInfoDto, String> {
        let Some(pos) = self.tasks.iter().position(|t| t.id == task_id) else {
            return Err(format!("Task #{task_id} not found"));
        };
        if self.tasks[pos].kind != TaskKind::Run {
            return Err("Only command tasks can be restarted".into());
        }
        self.tasks[pos].cancel();
        let cmd = self.tasks[pos].title.clone();
        let cwd = self.tasks[pos].cwd.clone();
        let running = spawn_shell_command(cmd, cwd);
        let task = &mut self.tasks[pos];
        task.output.clear();
        task.live_status = Some("Restarting…".into());
        task.status = TaskStatus::Running;
        task.shell_runner = Some(running);
        let dto = task.to_dto();

        self.sync_task_buffer(task_id, window, cx);
        if open_buf {
            self.open_task_as_buffer(task_id, window, cx);
        }
        self.set_status(format!("Restarted task #{task_id}"), cx);
        Ok(dto)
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
        if self
            .pending_task_confirm
            .is_some_and(|p| p.task_id() == task_id)
        {
            self.pending_task_confirm = None;
        }
        if let Some(pos) = self.tasks.iter().position(|t| t.id == task_id) {
            self.tasks[pos].cancel();
            self.tasks.remove(pos);
            cx.notify();
        }
    }

    fn clear_finished_tasks(&mut self, cx: &mut Context<Self>) {
        let before = self.tasks.len();
        self.tasks.retain(|t| t.is_running());
        if self.tasks.len() != before {
            cx.notify();
        }
    }

    fn clear_tasks(&mut self, cx: &mut Context<Self>) {
        for task in &mut self.tasks {
            task.cancel();
        }
        self.tasks.clear();
        self.pending_task_confirm = None;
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

        let mut any_task_finished = false;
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
                    any_task_finished = true;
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
                    any_task_finished = true;
                }
            }

            if task_changed {
                changed = true;
                if let Some(tid) = task.output_tab_id {
                    sync_tabs.push((tid, task.to_markdown_document()));
                }
            }
        }

        if any_task_finished {
            self.refresh_open_dir_git_views(cx);
        }

        for (tid, full_text) in sync_tabs {
            if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tid) {
                tab.editor.update(cx, |state, cx| {
                    set_editor_value_cursor_end(state, full_text.clone(), window, cx);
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

        if let Some(pending) = self.pending_task_confirm {
            let still_running = self
                .tasks
                .iter()
                .any(|t| t.id == pending.task_id() && t.is_running());
            if !still_running {
                self.pending_task_confirm = None;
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
        if self.tabs.get(self.active_tab).is_some_and(|t| t.is_binary()) {
            self.set_status("Binary file — preview only", cx);
            return;
        }
        if self.tabs.get(self.active_tab).is_some_and(|t| t.is_scratch) {
            self.layout = LayoutMode::Buffer;
            self.set_status("Temporary buffer is plain text — save with ⌘S to preview", cx);
            return;
        }
        if !self.active_supports_preview(cx) {
            self.layout = LayoutMode::Buffer;
            self.set_status("Preview is only enabled for Markdown, Cirru & .env files", cx);
            return;
        }
        self.layout = self.layout.toggled();
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    fn on_layout_buffer(&mut self, _: &LayoutBuffer, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        if self.tabs.get(self.active_tab).is_some_and(|t| t.is_binary()) {
            self.set_status("Binary file — preview only", cx);
            return;
        }
        self.layout = LayoutMode::Buffer;
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    fn on_layout_preview(&mut self, _: &LayoutPreview, _: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        if self.tabs.get(self.active_tab).is_some_and(|t| t.is_scratch) {
            self.layout = LayoutMode::Buffer;
            self.set_status("Temporary buffer is plain text — save with ⌘S to preview", cx);
            return;
        }
        if !self.active_supports_preview(cx) {
            self.set_status("Preview is only enabled for Markdown, Cirru & .env files", cx);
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

    fn on_preview_env(&mut self, _: &PreviewModeEnv, _: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.preview_mode = PreviewMode::Env;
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
                let committed = self.voice_base_text.clone();
                self.ai_input.update(cx, |input, cx| {
                    set_textarea_value_cursor_end(input, committed, window, cx);
                });
            }
            self.set_status("Voice dictation stopped", cx);
            return;
        }
        let existing = self.ai_input.read(cx).value().to_string();
        self.voice_base_text = existing;
        self.voice_last_partial.clear();
        self.voice_running = Some(spawn_voice_dictation("zh-CN"));
        self.ai_input.update(cx, |input, cx| {
            let end = input.text().len();
            if input.selected_range() != (end..end) {
                input.set_selected_range(end..end, cx);
            }
            let focus = input.focus_handle(cx);
            window.focus(&focus, cx);
        });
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
                        set_textarea_value_cursor_end(input, combined, window, cx);
                    });
                }
                VoiceEvent::Final(text) => {
                    self.voice_last_partial.clear();
                    if !text.trim().is_empty() {
                        self.voice_base_text = append_voice_segment(&self.voice_base_text, &text);
                        let committed = self.voice_base_text.clone();
                        self.ai_input.update(cx, |input, cx| {
                            set_textarea_value_cursor_end(input, committed, window, cx);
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
                let committed = self.voice_base_text.clone();
                self.ai_input.update(cx, |input, cx| {
                    set_textarea_value_cursor_end(input, committed, window, cx);
                });
            }
            self.voice_running = None;
        }
        cx.notify();
    }

    fn toggle_composer_cmd_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.ai_input.read(cx).value().to_string();
        if !self.composer_cmd_mode
            && let Some(stripped) = strip_run_prefix(&current)
        {
            // User typed `$ ...` in AI mode and clicked the CMD badge to return to AI mode.
            let stripped_owned = stripped.to_string();
            self.ai_input.update(cx, |input, cx| {
                set_textarea_value_cursor_end(input, stripped_owned, window, cx);
                input.set_placeholder("Type or dictate for AI, or `$ <cmd>`…", window, cx);
                let fh = input.focus_handle(cx);
                window.focus(&fh, cx);
            });
            cx.notify();
            return;
        }
        self.composer_cmd_mode = !self.composer_cmd_mode;
        if self.composer_cmd_mode {
            self.ai_model_picker_open = false;
            self.ai_effort_picker_open = false;
        }
        let ph = if self.composer_cmd_mode {
            "Run shell command in current workspace…"
        } else {
            "Type or dictate for AI, or `$ <cmd>`…"
        };
        self.ai_input.update(cx, |input, cx| {
            input.set_placeholder(ph, window, cx);
            let fh = input.focus_handle(cx);
            window.focus(&fh, cx);
        });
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

        // Explicit `$ <command>` prefix or toggled Command mode runs a shell task; otherwise AI task.
        if let Some(cmd) = strip_run_prefix(&prompt) {
            self.start_run_task_with_opts(cmd.to_string(), None, false, window, cx);
        } else if self.composer_cmd_mode {
            self.start_run_task_with_opts(prompt, None, false, window, cx);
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

        // Bookmark Workspaces: pinned workspaces on the left + at most one temporary workspace
        // on the far right (with Swap + Pin), or a `+` button when no temporary workspace exists.
        let secondary_bg = theme.secondary;
        let hover_muted = theme.muted.opacity(0.35);
        let has_temp_space = (0..self.spaces.len())
            .any(|i| !self.bookmarks.is_pinned(self.space_root_dir(i)));

        for (idx, space) in self.spaces.iter().enumerate() {
            let is_current = idx == self.active_space;
            let dir = if is_current {
                &self.working_dir
            } else {
                &space.root_dir
            };
            let is_pinned = self.bookmarks.is_pinned(dir);
            let name = dir_basename(dir);
            let full_tip = if is_pinned {
                short_dir_label(dir)
            } else {
                format!(
                    "{} (Temporary — click Swap to change folder or ☆ to pin)",
                    short_dir_label(dir)
                )
            };

            if !is_pinned && idx > 0 {
                bookmarks_row = bookmarks_row.child(
                    div()
                        .w(px(1.0))
                        .h(px(16.0))
                        .mx_1()
                        .bg(border.opacity(0.8)),
                );
            }

            bookmarks_row = bookmarks_row.child(
                div()
                    .id(ElementId::Name(format!("top-bm-{idx}").into()))
                    .min_w(px(76.0))
                    .h(px(28.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .px_2p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .bg(if is_current {
                        active_bg
                    } else if !is_pinned {
                        secondary_bg.opacity(0.45)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .text_size(if is_pinned { px(12.5) } else { px(12.0) })
                    .text_color(if is_current { fg } else { muted_fg })
                    .hover(move |s| s.bg(hover_muted).text_color(fg))
                    .tooltip(move |window, cx| Tooltip::new(full_tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if idx == this.active_space {
                            let root = this.working_dir.clone();
                            this.open_dir_view(root, window, cx);
                        } else {
                            this.switch_to_space(idx, window, cx);
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .when(!is_pinned, |el| el.font_family("Menlo"))
                                    .child(name),
                            )
                            .when(!is_pinned, |el| {
                                el.child(
                                    div()
                                        .px_1()
                                        .rounded_sm()
                                        .bg(accent.opacity(0.14))
                                        .font_family("Menlo")
                                        .text_size(px(9.5))
                                        .text_color(accent.opacity(0.9))
                                        .flex_shrink_0()
                                        .child("temp"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_0p5()
                            .when(!is_pinned, |el| {
                                el.child(
                                    div()
                                        .id(ElementId::Name(format!("top-bm-swap-{idx}").into()))
                                        .p_0p5()
                                        .rounded_sm()
                                        .text_color(if is_current {
                                            muted_fg
                                        } else {
                                            muted_fg.opacity(0.6)
                                        })
                                        .hover(move |s| s.text_color(fg))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("Swap Temporary Workspace Folder…")
                                                .build(window, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.prompt_temp_space_folder(true, window, cx);
                                        }))
                                        .child(Icon::new(IconName::Replace).size(px(11.0))),
                                )
                            })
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
                                    .hover(move |s| s.text_color(fg))
                                    .tooltip(move |window, cx| {
                                        let label = if is_pinned {
                                            "Unpin Workspace"
                                        } else {
                                            "Pin Workspace"
                                        };
                                        Tooltip::new(label).build(window, cx)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if is_pinned {
                                            this.unpin_space_at(idx, cx);
                                        } else {
                                            this.pin_space_at(idx, cx);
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
                    ),
            );
        }

        // `+` button: only shown when no temporary workspace exists yet.
        if !has_temp_space {
            bookmarks_row = bookmarks_row.child(
                div()
                    .id("top-add-bm-btn")
                    .p_1p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_color(muted_fg.opacity(0.75))
                    .hover(move |s| s.bg(hover_muted).text_color(fg))
                    .tooltip(|window, cx| {
                        Tooltip::new("New Temporary Workspace…").build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.prompt_temp_space_folder(false, window, cx);
                    }))
                    .child(Icon::new(IconName::Plus).size(px(12.0))),
            );
        }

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
                let active_dir = self.effective_active_dir(cx);
                let name = self
                    .status_message
                    .as_ref()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| {
                        if tab.is_dir() {
                            short_dir_label(&active_dir)
                        } else if tab.is_scratch {
                            format!("{} · {} [temp]", short_dir_label(&active_dir), tab.title)
                        } else {
                            let file_disp = tab
                                .path
                                .as_ref()
                                .and_then(|p| p.strip_prefix(&self.working_dir).ok())
                                .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| tab.title.to_string());
                            format!("{} · {}", short_dir_label(&active_dir), file_disp)
                        }
                    });
                if let Some(dv) = &tab.dir_viewer {
                    (
                        name,
                        format!("buf:{} · {}", tab.id, dv.read(cx).short_status_label(SystemTime::now())),
                        String::new(),
                    )
                } else if let Some(bv) = &tab.binary_viewer {
                    (
                        name,
                        format!(
                            "buf:{} · {} · {}",
                            tab.id,
                            bv.read(cx).short_status_label(),
                            format_file_size(tab.disk_len)
                        ),
                        String::new(),
                    )
                } else {
                    let feature = self.tab_feature_kind(self.active_tab, cx);
                    let ed = tab.editor.read(cx);
                    let pos = ed.cursor_position();
                    let stats = compute_stats(ed.value().as_ref());
                    let badge = match feature {
                        "env_preview" => {
                            format!("buf:{} · env:{}", tab.id, tab.env_viewer.read(cx).mask_mode_str())
                        }
                        "calcit_viewer" => format!("buf:{} · calcit", tab.id),
                        "cirru_preview" => format!("buf:{} · cirru", tab.id),
                        "markdown_preview" => format!("buf:{} · md:preview", tab.id),
                        _ if tab.is_scratch => {
                            format!("buf:{} · temp · {}:{}", tab.id, pos.line + 1, pos.character + 1)
                        }
                        _ => format!("buf:{} · {}:{}", tab.id, pos.line + 1, pos.character + 1),
                    };
                    (name, badge, format!("{}w", stats.words))
                }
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
        if resolved == ResolvedPreview::Env {
            return div()
                .size_full()
                .child(tab.env_viewer.clone())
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
        let finished_count = self.tasks.len().saturating_sub(running_count);
        let active_dir = self.effective_active_dir(cx);
        let active_dir_short = short_dir_label(&active_dir);
        let active_dir_base = dir_basename(&active_dir);
        let active_dir_tip = active_dir_short.clone();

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
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child("Tasks")
                    .child(
                        div()
                            .id("tasks-active-dir-badge")
                            .min_w_0()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(secondary.opacity(0.65))
                            .font_family("Menlo")
                            .font_weight(FontWeight::NORMAL)
                            .text_size(px(10.5))
                            .text_color(muted_fg)
                            .truncate()
                            .tooltip(move |window, cx| {
                                Tooltip::new(format!("Active directory: {active_dir_tip}"))
                                    .build(window, cx)
                            })
                            .child(active_dir_base),
                    )
                    .when(running_count > 0, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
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
                    .when(finished_count > 0, |el| {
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
                                .tooltip(|window, cx| {
                                    Tooltip::new("Clear finished tasks (running tasks are kept)")
                                        .build(window, cx)
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_finished_tasks(cx);
                                }))
                                .child("Clear Done"),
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
            // Chronological order: older tasks at top, newest tasks at bottom near the composer.
            for task in &self.tasks {
                cards_col = cards_col.child(self.render_task_card(task, cx));
            }
        }

        let current_input = self.ai_input.read(cx).value();
        let is_run_mode =
            self.composer_cmd_mode || strip_run_prefix(current_input.as_ref()).is_some();
        let cmd_accent: Hsla = rgb(0x10b981).into();
        let cmd_bright: Hsla = rgb(0x34d399).into();
        let cmd_surface: Hsla = rgb(0x064e3b).into();

        let base_model_label = self.ai_selected_base_model.clone();
        let available_efforts = self
            .current_model_group()
            .map(|g| g.available_efforts())
            .unwrap_or_default();
        let has_efforts = available_efforts.len() > 1;
        let effort_label = self.ai_model_effort.short_label();

        let is_listening = self.voice_running.is_some();
        let mode_toggle_btn = div()
            .id("composer-mode-toggle-btn")
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .px_1p5()
            .py_0p5()
            .rounded_sm()
            .border_1()
            .border_color(if is_run_mode {
                cmd_accent.opacity(0.65)
            } else {
                border.opacity(0.8)
            })
            .bg(if is_run_mode {
                cmd_accent.opacity(0.2)
            } else {
                secondary
            })
            .cursor_pointer()
            .font_family("Menlo")
            .text_size(px(11.0))
            .text_color(if is_run_mode { cmd_bright } else { fg })
            .hover(move |s| {
                if is_run_mode {
                    s.bg(cmd_accent.opacity(0.3))
                } else {
                    s.bg(muted)
                }
            })
            .tooltip(move |window, cx| {
                let tip = if is_run_mode {
                    "Command Mode active — click to switch back to AI"
                } else {
                    "AI Mode active — click to switch to Shell Command mode"
                };
                Tooltip::new(tip).build(window, cx)
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.toggle_composer_cmd_mode(window, cx);
            }))
            .child(
                Icon::new(if is_run_mode {
                    IconName::SquareTerminal
                } else {
                    IconName::Bot
                })
                .size(px(11.0)),
            )
            .child(if is_run_mode { "CMD" } else { "AI" });

        let bottom_controls = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_1p5()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(mode_toggle_btn)
                    .child(if is_run_mode {
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family("Menlo")
                            .text_size(px(11.0))
                            .text_color(cmd_bright.opacity(0.8))
                            .truncate()
                            .child(active_dir_short)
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
                    }),
            )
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
                            .border_color(if is_run_mode {
                                cmd_accent.opacity(0.65)
                            } else {
                                border
                            })
                            .cursor_pointer()
                            .bg(if is_run_mode {
                                cmd_accent.opacity(0.22)
                            } else {
                                secondary
                            })
                            .text_xs()
                            .text_color(if is_run_mode { cmd_bright } else { fg })
                            .hover(move |s| {
                                if is_run_mode {
                                    s.bg(cmd_accent.opacity(0.34))
                                } else {
                                    s.bg(muted).border_color(muted_fg.opacity(0.6))
                                }
                            })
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
            .border_color(if is_run_mode {
                cmd_accent.opacity(0.55)
            } else {
                border
            })
            .bg(if is_run_mode {
                cmd_surface.opacity(0.26)
            } else {
                tab_bar
            })
            .when_some(model_picker, |el, picker| el.child(picker))
            .child(
                div()
                    .w_full()
                    .rounded_sm()
                    .border_1()
                    .border_color(if is_run_mode {
                        cmd_accent.opacity(0.45)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .child(
                        Textarea::new(&self.ai_input).when(is_run_mode, |ta| {
                            ta.font_family("Menlo").text_size(px(12.0))
                        }),
                    ),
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
                    .track_scroll(&self.tasks_scroll_handle)
                    .flex_1()
                    .min_h_0()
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
        let danger = theme.danger;
        let secondary = theme.secondary;

        let task_id = task.id;
        let is_running = task.is_running();
        let is_cmd_task = task.kind == TaskKind::Run;
        let has_output = !task.output.is_empty();
        let pending_confirm = if is_running {
            self.pending_task_confirm
                .filter(|p| p.task_id() == task_id)
        } else {
            None
        };
        let kind_badge = match task.kind {
            TaskKind::Ai => format!("AI #{task_id}"),
            TaskKind::Run => format!("CMD #{task_id}"),
        };
        let (status_label, status_color) = match task.status {
            TaskStatus::Running => ("Running…".to_string(), accent),
            TaskStatus::Done(0) => ("✓".to_string(), rgb(0x22c55e).into()),
            TaskStatus::Done(code) => (format!("✗ {code}"), danger),
            TaskStatus::Failed => ("✗".to_string(), danger),
        };
        let title_text = match task.kind {
            TaskKind::Ai => task.title.clone(),
            TaskKind::Run => format!("$ {}", task.title),
        };
        let tail = task.tail_preview(3);

        div()
            .flex_shrink_0()
            .max_h(if pending_confirm.is_some() {
                px(156.0)
            } else {
                px(124.0)
            })
            .rounded_md()
            .border_1()
            .border_color(if pending_confirm.is_some() {
                danger.opacity(0.6)
            } else if is_running {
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
                                    .bg(secondary)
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
                                        .bg(danger.opacity(0.16))
                                        .text_xs()
                                        .text_color(danger)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.pending_task_confirm =
                                                Some(PendingTaskConfirm::Stop(task_id));
                                            cx.notify();
                                        }))
                                        .child("Stop"),
                                )
                            })
                            .when(is_cmd_task, |el| {
                                el.child(
                                    div()
                                        .id(ElementId::Name(format!("task-restart-{task_id}").into()))
                                        .p_0p5()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .text_color(muted_fg)
                                        .hover(move |s| s.text_color(fg))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("Restart Command Task").build(window, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let _ = this.restart_task(task_id, false, window, cx);
                                        }))
                                        .child(Icon::new(IconName::RotateCw).size(px(11.0))),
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
                                        .hover(move |s| s.text_color(fg))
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
                                    .hover(move |s| s.text_color(fg))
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
                                    .hover(move |s| s.text_color(fg))
                                    .tooltip(move |window, cx| {
                                        let tip = if is_running {
                                            "Close Running Task (requires confirmation)"
                                        } else {
                                            "Close Task Card"
                                        };
                                        Tooltip::new(tip).build(window, cx)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if is_running {
                                            this.pending_task_confirm =
                                                Some(PendingTaskConfirm::Close(task_id));
                                            cx.notify();
                                        } else {
                                            this.remove_task(task_id, cx);
                                        }
                                    }))
                                    .child(Icon::new(IconName::Close).size(px(11.0))),
                            ),
                    ),
            )
            .when_some(pending_confirm, |el, confirm| {
                let is_close = matches!(confirm, PendingTaskConfirm::Close(_));
                let prompt_text = if is_close {
                    "Still running — stop & close?"
                } else {
                    "Still running — stop task?"
                };
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_1p5()
                        .px_2p5()
                        .py_1()
                        .bg(danger.opacity(0.12))
                        .border_b_1()
                        .border_color(danger.opacity(0.35))
                        .child(
                            div()
                                .text_xs()
                                .text_color(danger)
                                .truncate()
                                .child(prompt_text),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .id(ElementId::Name(
                                            format!("task-confirm-yes-{task_id}").into(),
                                        ))
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .bg(danger.opacity(0.22))
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(danger)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.pending_task_confirm = None;
                                            if is_close {
                                                this.remove_task(task_id, cx);
                                            } else {
                                                this.stop_task(task_id, window, cx);
                                            }
                                        }))
                                        .child("Confirm"),
                                )
                                .child(
                                    div()
                                        .id(ElementId::Name(
                                            format!("task-confirm-no-{task_id}").into(),
                                        ))
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .bg(secondary)
                                        .text_xs()
                                        .text_color(muted_fg)
                                        .hover(move |s| s.text_color(fg))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.pending_task_confirm = None;
                                            cx.notify();
                                        }))
                                        .child("Cancel"),
                                ),
                        ),
                )
            })
            .child(
                div()
                    .id(ElementId::Name(format!("task-tail-{task_id}").into()))
                    .max_h(px(68.0))
                    .overflow_hidden()
                    .px_2p5()
                    .py_1p5()
                    .cursor_pointer()
                    .font_family("Menlo")
                    .text_xs()
                    .text_color(muted_fg)
                    .hover(move |s| s.text_color(fg))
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

        let open_label = if self.tabs.len() > SIDEBAR_OPEN_RESERVED_ROWS {
            format!("OPEN · {}", self.tabs.len())
        } else {
            "OPEN".to_string()
        };

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .flex_shrink_0()
            .px_2p5()
            .py_1p5()
            .child(
                div()
                    .text_xs()
                    .text_color(muted_fg.opacity(0.55))
                    .child(open_label),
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
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.open_docs_scroll_handle)
            .flex()
            .flex_col()
            .gap_0p5()
            .px_1p5()
            .pb_1p5();

        let secondary_bg = theme.secondary;
        let hover_row_bg = theme.muted.opacity(0.4);
        let active_row_bg = theme.background;
        let weak_open = cx.entity().downgrade();
        for (idx, tab) in self.tabs.iter().enumerate() {
            let is_active = idx == self.active_tab;
            let dirty = tab.is_dirty(cx);
            let is_dir_tab = tab.is_dir();
            let is_scratch = tab.is_scratch;
            let dir_tab_path = if is_dir_tab { tab.path.clone() } else { None };
            let title = tab.title.clone();
            let full_tip = if is_scratch {
                "Temporary plain-text buffer (⌘S to save to disk)".to_string()
            } else {
                tab.path
                    .as_ref()
                    .map(|p| short_dir_label(p))
                    .unwrap_or_else(|| title.to_string())
            };

            let row = div()
                .id(ElementId::Name(format!("doc-item-{}", tab.id).into()))
                .h(px(SIDEBAR_OPEN_ROW_HEIGHT_PX))
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1()
                .px_2()
                .rounded_sm()
                .cursor_pointer()
                .bg(if is_active {
                    active_row_bg
                } else {
                    gpui_kit::transparent_black()
                })
                .hover(move |s| s.bg(hover_row_bg))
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
                        .when(is_dir_tab, |el| {
                            el.child(
                                Icon::new(IconName::Folder)
                                    .size(px(11.0))
                                    .text_color(if is_active { fg } else { muted_fg }),
                            )
                        })
                        .when(dirty, |el| {
                            el.child(div().text_xs().text_color(accent).child("●"))
                        })
                        .child(
                            div()
                                .text_xs()
                                .text_color(if is_active { fg } else { muted_fg })
                                .truncate()
                                .child(title),
                        )
                        .when(is_scratch, |el| {
                            el.child(
                                div()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(secondary_bg)
                                    .font_family("Menlo")
                                    .text_size(px(9.5))
                                    .text_color(muted_fg)
                                    .flex_shrink_0()
                                    .child("temp"),
                            )
                        }),
                )
                .when(!is_scratch, |el| {
                    el.child(
                        div()
                            .id(ElementId::Name(format!("doc-close-{}", tab.id).into()))
                            .p_0p5()
                            .rounded_sm()
                            .text_color(muted_fg.opacity(0.5))
                            .hover(move |s| s.text_color(fg))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab_at(idx, window, cx);
                            }))
                            .child(Icon::new(IconName::Close).size(px(12.0))),
                    )
                });

            if let Some(dpath) = dir_tab_path {
                let w_ws = weak_open.clone();
                list = list.child(row.context_menu(move |menu, _, _| {
                    let p_ws = dpath.clone();
                    let p_finder = dpath.clone();
                    let w = w_ws.clone();
                    menu.item(
                        PopupMenuItem::new("Add as New Workspace")
                            .icon(IconName::Plus)
                            .on_click(move |_, window, cx| {
                                if let Some(ws) = w.upgrade() {
                                    ws.update(cx, |this, cx| {
                                        this.add_folder_as_workspace(p_ws.clone(), window, cx);
                                    });
                                }
                            }),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new("Reveal in Finder")
                            .icon(IconName::ExternalLink)
                            .on_click(move |_, _, _| {
                                reveal_in_finder(&p_finder);
                            }),
                    )
                }));
            } else if is_scratch {
                let w_save = weak_open.clone();
                list = list.child(row.context_menu(move |menu, _, _| {
                    let ws1 = w_save.clone();
                    menu.item(
                        PopupMenuItem::new("Save As… (⌘S)")
                            .icon(IconName::FileText)
                            .on_click(move |_, window, cx| {
                                if let Some(ws) = ws1.upgrade() {
                                    ws.update(cx, |this, cx| {
                                        this.select_tab_index(idx, window, cx);
                                        this.on_save_file(&SaveFile, window, cx);
                                    });
                                }
                            }),
                    )
                }));
            } else {
                list = list.child(row);
            }
        }

        let open_docs_box = div()
            .id("open-docs-box")
            .relative()
            .w_full()
            .h(px(SIDEBAR_OPEN_RESERVED_HEIGHT_PX))
            .flex_shrink_0()
            .child(list)
            .vertical_scrollbar(&self.open_docs_scroll_handle);

        let active_path = self.tabs.get(self.active_tab).and_then(|t| t.path.clone());
        let root_view_active = self
            .tabs
            .get(self.active_tab)
            .is_some_and(|t| t.is_dir() && t.path.as_ref() == Some(&self.working_dir));

        let dir_header = div()
            .id("sidebar-root-dir-row")
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_1()
            .px_2p5()
            .py_1p5()
            .border_t_1()
            .border_color(border.opacity(0.65))
            .cursor_pointer()
            .bg(if root_view_active {
                theme.background
            } else {
                gpui_kit::transparent_black()
            })
            .hover(|s| s.bg(theme.muted.opacity(0.35)))
            .tooltip(|window, cx| {
                Tooltip::new("Click to open Workspace Directory View (⌘⇧E)").build(window, cx)
            })
            .on_click(cx.listener(|this, _, window, cx| {
                let dir = this.working_dir.clone();
                this.open_dir_view(dir, window, cx);
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::FolderOpen)
                            .size(px(11.0))
                            .text_color(if root_view_active { fg } else { muted_fg.opacity(0.65) }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(if root_view_active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if root_view_active { fg } else { muted_fg.opacity(0.8) })
                            .truncate()
                            .child(dir_basename(&self.working_dir)),
                    ),
            )
            .child(
                div()
                    .id("sidebar-change-root-btn")
                    .p_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_color(muted_fg.opacity(0.45))
                    .hover(|s| s.text_color(fg))
                    .tooltip(|window, cx| {
                        Tooltip::new("Change Workspace Root Folder…").build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.on_open_folder(&OpenFolder, window, cx);
                    }))
                    .child(Icon::new(IconName::Settings2).size(px(11.0))),
            );

        let weak_ws = cx.entity().downgrade();
        let ws_root_for_menu = self.working_dir.clone();
        let sidebar_ctx_menu = move |path: PathBuf, is_dir: bool| {
            let weak = weak_ws.clone();
            let root = ws_root_for_menu.clone();
            move |mut menu: PopupMenu, _window: &mut Window, _cx: &mut Context<PopupMenu>| {
                let p_open = path.clone();
                let w_open = weak.clone();
                if is_dir {
                    let p_ws = path.clone();
                    let w_ws = weak.clone();
                    menu = menu
                        .item(
                            PopupMenuItem::new("Add as New Workspace")
                                .icon(IconName::Plus)
                                .on_click(move |_, window, cx| {
                                    if let Some(ws) = w_ws.upgrade() {
                                        ws.update(cx, |this, cx| {
                                            this.add_folder_as_workspace(p_ws.clone(), window, cx);
                                        });
                                    }
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Open Folder View")
                                .icon(IconName::LayoutDashboard)
                                .on_click(move |_, window, cx| {
                                    if let Some(ws) = w_open.upgrade() {
                                        ws.update(cx, |this, cx| {
                                            this.open_dir_view(p_open.clone(), window, cx);
                                        });
                                    }
                                }),
                        );
                } else {
                    menu = menu.item(
                        PopupMenuItem::new("Open in Buffer")
                            .icon(IconName::FileText)
                            .on_click(move |_, window, cx| {
                                if let Some(ws) = w_open.upgrade() {
                                    ws.update(cx, |this, cx| {
                                        this.open_path(p_open.clone(), None, window, cx);
                                    });
                                }
                            }),
                    );
                }
                let p_finder = path.clone();
                let p_copy = path.clone();
                let p_rel = path
                    .strip_prefix(&root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                menu.separator()
                    .item(
                        PopupMenuItem::new("Reveal in Finder")
                            .icon(IconName::ExternalLink)
                            .on_click(move |_, _, _| {
                                reveal_in_finder(&p_finder);
                            }),
                    )
                    .item(
                        PopupMenuItem::new("Copy Path")
                            .icon(IconName::Copy)
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    p_copy.display().to_string(),
                                ));
                            }),
                    )
                    .item(PopupMenuItem::new("Copy Relative Path").on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(p_rel.clone()));
                    }))
            }
        };

        let mut tree_list = div()
            .id("dir-tree-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_0p5()
            .px_1p5()
            .pb_2();

        // Collect all level-1 folder paths so expanding one can cleanly fold its siblings.
        for (i, node) in self.dir_tree.nodes.iter().enumerate() {
            if node.is_dir {
                let expanded = self.expanded_dirs.contains(&node.path);
                let is_open_active = active_path.as_ref() == Some(&node.path);
                let toggle_path = node.path.clone();
                let open_dir_path = node.path.clone();

                tree_list = tree_list.child(
                    div()
                        .id(ElementId::Name(format!("tree-dir-{i}").into()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_0p5()
                        .px_1()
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
                            this.open_dir_view(open_dir_path.clone(), window, cx);
                        }))
                        .child(
                            div()
                                .id(ElementId::Name(format!("tree-chevron-{i}").into()))
                                .w(px(14.0))
                                .flex()
                                .justify_center()
                                .text_size(px(10.0))
                                .text_color(muted_fg.opacity(0.65))
                                .hover(|s| s.text_color(fg))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if this.expanded_dirs.contains(&toggle_path) {
                                        this.expanded_dirs.remove(&toggle_path);
                                    } else {
                                        this.expanded_dirs.clear();
                                        this.expanded_dirs.insert(toggle_path.clone());
                                    }
                                    cx.notify();
                                }))
                                .child(if expanded { "▾" } else { "▸" }),
                        )
                        .child(div().truncate().child(node.name.clone()))
                        .context_menu(sidebar_ctx_menu(node.path.clone(), true)),
                );

                if expanded {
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
                                    muted_fg.opacity(0.75)
                                } else {
                                    muted_fg.opacity(0.78)
                                })
                                .hover(|s| s.bg(theme.muted.opacity(0.35)).text_color(fg))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if is_dir {
                                        this.open_dir_view(cpath.clone(), window, cx);
                                    } else {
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
                                .child(div().truncate().child(child.name.clone()))
                                .context_menu(sidebar_ctx_menu(child.path.clone(), is_dir)),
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
                        .child(div().truncate().child(node.name.clone()))
                        .context_menu(sidebar_ctx_menu(node.path.clone(), false)),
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
            .child(open_docs_box)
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
        let active_dir = self.effective_active_dir(cx);
        let dir_label = short_dir_label(&active_dir);
        let current_is_pinned = self.bookmarks.is_pinned(&active_dir);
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
                            let base = this.effective_active_dir(cx);
                            this.quick_dir_matches = filter_dirs_by_slash_query(
                                &this.quick_dir_pool,
                                &base,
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
                                if this.tabs.get(this.active_tab).is_some_and(|t| t.is_dir()) {
                                    this.open_dir_view(cand.path.clone(), window, cx);
                                    this.quick_files = scan_directory_files(&cand.path, 2000);
                                    this.quick_dir_pool = collect_directory_candidates(
                                        &cand.path,
                                        &this.bookmarks,
                                        400,
                                    );
                                    this.quick_dir_matches = this.quick_dir_pool.clone();
                                } else {
                                    this.switch_working_dir(cand.path, cx);
                                }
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
            ("Open Workspace Directory View", "⌘⇧E"),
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
                            .label("Open Workspace Directory View (⌘⇧E)")
                            .keywords(["folder", "recent", "columns", "finder", "tree", "dir"])
                            .action(Box::new(OpenWorkspaceDirView)),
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
                            .label("Preview: Env Table (.env Masked Secrets)")
                            .keywords(["env", "secret", "dotenv", "table"])
                            .action(Box::new(PreviewModeEnv)),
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
            if let Some(dv) = &tab.dir_viewer {
                div().size_full().child(dv.clone()).into_any_element()
            } else if let Some(bv) = &tab.binary_viewer {
                div().size_full().child(bv.clone()).into_any_element()
            } else {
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
            .on_action(cx.listener(Self::on_open_workspace_dir_view))
            .on_action(cx.listener(Self::on_toggle_preview))
            .on_action(cx.listener(Self::on_layout_buffer))
            .on_action(cx.listener(Self::on_layout_preview))
            .on_action(cx.listener(Self::on_preview_auto))
            .on_action(cx.listener(Self::on_preview_cirru))
            .on_action(cx.listener(Self::on_preview_markdown))
            .on_action(cx.listener(Self::on_preview_env))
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

/// Active directory rule:
/// - If the currently selected buffer is a Directory View, use that Directory View's active folder.
/// - If the currently selected buffer is a file (even in a nested subfolder), use the Workspace root.
fn resolve_effective_active_dir(
    workspace_root: &Path,
    active_dir_view_dir: Option<&Path>,
) -> PathBuf {
    match active_dir_view_dir {
        Some(dir) => dir.to_path_buf(),
        None => workspace_root.to_path_buf(),
    }
}

/// If a single unpinned workspace exists and is not already at the rightmost slot (`len - 1`),
/// returns `Some((from_idx, new_active_idx))` after moving `from_idx` to the end.
fn compute_rightmost_unpinned_move(
    pinned_flags: &[bool],
    active_idx: usize,
) -> Option<(usize, usize)> {
    let u_idx = pinned_flags.iter().position(|&pinned| !pinned)?;
    if u_idx + 1 >= pinned_flags.len() {
        return None;
    }
    let new_active = if active_idx == u_idx {
        pinned_flags.len() - 1
    } else if u_idx < active_idx {
        active_idx - 1
    } else {
        active_idx
    };
    Some((u_idx, new_active))
}

/// Decide which unpinned workspace indices to evict so at most ONE temporary (unpinned)
/// workspace remains in the top bar. Returns indices in descending order, never including `active_idx`.
fn select_unpinned_indices_to_evict(
    pinned_flags: &[bool],
    active_idx: usize,
    keep_idx: Option<usize>,
) -> Vec<usize> {
    let unpinned: Vec<usize> = pinned_flags
        .iter()
        .enumerate()
        .filter_map(|(i, &pinned)| (!pinned).then_some(i))
        .collect();
    if unpinned.len() <= 1 {
        return Vec::new();
    }
    let survivor = keep_idx
        .filter(|k| unpinned.contains(k))
        .or_else(|| unpinned.contains(&active_idx).then_some(active_idx))
        .unwrap_or_else(|| *unpinned.last().unwrap());

    let mut evict: Vec<usize> = unpinned
        .into_iter()
        .filter(|&i| i != survivor && i != active_idx)
        .collect();
    evict.sort_unstable_by(|a, b| b.cmp(a));
    evict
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
    use super::{
        append_voice_segment, compute_rightmost_unpinned_move, is_new_utterance_reset,
        resolve_effective_active_dir, select_unpinned_indices_to_evict, strip_run_prefix,
    };
    use crate::ai_chat::{ModelEffort, default_models, group_models};
    use std::path::Path;

    #[::core::prelude::v1::test]
    fn resolves_active_dir_for_directory_view_vs_file_buffer() {
        let ws_root = Path::new("/repo/calcit-lang");
        let subdir = Path::new("/repo/calcit-lang/calcit/src");
        // Directory View active -> uses Directory View's folder
        assert_eq!(resolve_effective_active_dir(ws_root, Some(subdir)), subdir);
        // File buffer active -> always uses Workspace root
        assert_eq!(resolve_effective_active_dir(ws_root, None), ws_root);
    }

    #[::core::prelude::v1::test]
    fn keeps_temp_workspace_at_rightmost_position() {
        // Already rightmost -> no move
        assert_eq!(compute_rightmost_unpinned_move(&[true, true, false], 2), None);
        // Active temp at index 0 moves to index 2, active becomes 2
        assert_eq!(
            compute_rightmost_unpinned_move(&[false, true, true], 0),
            Some((0, 2))
        );
        // Inactive temp at index 1 moves to index 2 while active at 2 shifts down to 1
        assert_eq!(
            compute_rightmost_unpinned_move(&[true, false, true], 2),
            Some((1, 1))
        );
        // Inactive temp at index 1 moves to index 2 while active at 0 stays 0
        assert_eq!(
            compute_rightmost_unpinned_move(&[true, false, true], 0),
            Some((1, 0))
        );
    }

    #[::core::prelude::v1::test]
    fn scratch_buffer_is_never_markdown() {
        assert!(!super::is_markdown_tab(None, "untitled"));
        assert!(super::is_markdown_tab(None, "notes.md"));
    }

    #[::core::prelude::v1::test]
    fn enforces_at_most_one_temporary_unpinned_workspace() {
        // All pinned -> nothing evicted
        assert!(select_unpinned_indices_to_evict(&[true, true, true], 0, Some(0)).is_empty());
        // Exactly 1 temporary workspace -> kept
        assert!(select_unpinned_indices_to_evict(&[true, false, true], 1, Some(1)).is_empty());
        // Unpinning active workspace (idx 2) evicts older inactive temp workspace (idx 0)
        assert_eq!(
            select_unpinned_indices_to_evict(&[false, true, false], 2, Some(2)),
            vec![0]
        );
        // Multiple stale unpinned workspaces collapse down to 1 (descending order for safe remove)
        assert_eq!(
            select_unpinned_indices_to_evict(&[false, false, true, false], 3, Some(3)),
            vec![1, 0]
        );
    }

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
    fn sidebar_open_reserves_six_exact_file_rows() {
        assert_eq!(super::SIDEBAR_OPEN_RESERVED_ROWS, 6);
        assert_eq!(super::SIDEBAR_OPEN_RESERVED_HEIGHT_PX, 172.0);
    }

    #[::core::prelude::v1::test]
    fn groups_models_by_base_and_resolves_medium_default() {
        let groups = group_models(&default_models());
        let helium = groups.first().expect("default Helium group");
        assert_eq!(helium.base_label, "Gemini Helium");
        assert_eq!(
            helium.resolve_id(ModelEffort::Medium),
            "gemini-helium-medium"
        );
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
