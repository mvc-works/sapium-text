mod actions;
mod ai_chat;
mod binary_view;
mod bookmarks;
mod calcit_snapshot;
mod cirru_view;
mod dir_query;
mod dir_view;
mod env_view;
mod ipc;
mod logger;
mod markdown_view;
mod quick_open;
mod shell_runner;
mod voice;
mod workspace;

use std::io::Read;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;

use ipc::{InsertPosition, IpcRequest, IpcResponse, ReplaceTarget};
use workspace::Workspace;

#[derive(Parser, Debug)]
#[command(
    name = "sapium-text",
    about = "Fast GPUI text editor with Markdown/Cirru preview, --wait mode, and AI-agent buffer CLI"
)]
struct Cli {
    /// Wait for the opened file(s) to be closed before exiting
    #[arg(short = 'w', long = "wait")]
    wait: bool,

    #[command(subcommand)]
    command: Option<Commands>,

    /// Files to open
    files: Vec<PathBuf>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Print the AI Agent SKILL / CLI usage guide to stdout (zero global skill pollution)
    Skill,
    /// Print the path to the rotating log file
    LogPath,
    /// Inspect the live editor context, active feature state, and reference IDs (ws:N, buf:N, entry:N, task:N)
    #[command(visible_alias = "ctx")]
    Context {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect the active Workspace (root directory, active buffer, selection, and open buffers)
    Workspace {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect and manipulate live editor buffers (designed for local AI Agents & scripts)
    Buf {
        #[command(subcommand)]
        action: BufAction,
    },
    /// Drive and inspect the built-in Antigravity (agy) chat panel from CLI
    Chat {
        #[command(subcommand)]
        action: ChatAction,
    },
    /// Query directories using the Cirru query language and drive the live Directory View
    Dir {
        #[command(subcommand)]
        action: DirAction,
    },
    /// Manage delegated shell & AI tasks in the active workspace (run, logs, stop, restart)
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
}

#[derive(Subcommand, Debug)]
enum TaskAction {
    /// List all tasks in the active workspace (IDs, status, PIDs, log buffers)
    List {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Start a new shell command task inside Sapium Text's Tasks rail
    Run {
        /// Shell command to execute via /bin/zsh -c
        command: String,
        /// Optional working directory (defaults to active Workspace root)
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Also open the live-streaming .md log buffer in the center pane
        #[arg(long)]
        open_buffer: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Read the live or completed stdout/stderr logs of a task
    Logs {
        /// Task ID (e.g. 1, #1, or task:1)
        id: String,
        /// Return only the last N lines
        #[arg(long)]
        tail: Option<usize>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Stop a running task (terminates its entire process group)
    Stop {
        /// Task ID (e.g. 1, #1, or task:1)
        id: String,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Restart an existing command task in place (keeps task ID & open log buffer)
    Restart {
        /// Task ID (e.g. 1, #1, or task:1)
        id: String,
        /// Also focus/open the live-streaming .md log buffer in the center pane
        #[arg(long)]
        open_buffer: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Open or focus a task's live-synced .md log buffer in the center pane
    Open {
        /// Task ID (e.g. 1, #1, or task:1)
        id: String,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Stop (if running) and remove a task card from the Tasks rail
    Remove {
        /// Task ID (e.g. 1, #1, or task:1)
        id: String,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum DirAction {
    /// Query files/folders in a directory using Cirru query syntax (standalone or active workspace)
    Query {
        /// Directory path (defaults to active Workspace root, or current working directory)
        path: Option<PathBuf>,
        /// Cirru query expression, e.g. 'filter (ext rs md) (between 2026-12-01 today) (sort mtime desc)'
        #[arg(short = 'q', long)]
        query: Option<String>,
        /// Read multi-line Cirru query from stdin
        #[arg(long)]
        stdin: bool,
        /// Maximum number of matched entries to output
        #[arg(long)]
        limit: Option<usize>,
        /// Include hidden dotfiles
        #[arg(long)]
        dotfiles: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Open or update the live GUI Directory View (mode, Cirru filter query, dotfiles)
    View {
        /// Directory path (defaults to active Workspace root)
        path: Option<PathBuf>,
        /// Switch view mode: recent, columns, tree, or git
        #[arg(long)]
        mode: Option<String>,
        /// Apply a structured Cirru query live, e.g. 'filter (type video) (within 1d) (sort mtime desc)'
        #[arg(short = 'q', long)]
        query: Option<String>,
        /// Toggle dotfiles visibility (true/false)
        #[arg(long)]
        dotfiles: Option<bool>,
        /// Toggle showing parent Git repository changes in Git view (true/false)
        #[arg(long)]
        git_parent: Option<bool>,
        /// Clear all active filters and queries
        #[arg(long)]
        clear: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect the active open Directory View's mode, query, and visible results
    Status {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Open an entry from the active Directory View by reference ID (e.g. entry:1, 1, selected) or relative path
    Open {
        /// Entry reference (`entry:1`, `#1`, `1`, `selected`) or relative/absolute path
        target: String,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ChatAction {
    /// Open the AI chat panel and send a prompt
    Send {
        /// Prompt text to send to Antigravity
        prompt: String,
        /// Optional model ID override (e.g. gemini-4-neon-low)
        #[arg(long)]
        model: Option<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Show current AI chat status and messages
    Status {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Stop the currently running agy turn
    Stop {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Clear chat history and reset the session
    Clear {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum BufAction {
    /// List all open buffers with their IDs, paths, cursors, and selection coordinates
    List {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Show detailed metadata & coordinates for a buffer (defaults to active buffer)
    Info {
        /// Buffer ID (e.g. 1, #1, or buf:1; omit for active buffer)
        id: Option<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Read buffer text (full, 1-based line range, or current selection)
    Read {
        /// Buffer ID (e.g. 1, #1, or buf:1; omit for active buffer)
        id: Option<String>,
        /// 1-based inclusive line range, e.g. 10:25
        #[arg(long)]
        lines: Option<String>,
        /// Read only the currently selected text
        #[arg(long)]
        selection: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Overwrite entire buffer content (atomic, undoable with Cmd+Z)
    Write {
        /// Buffer ID (e.g. 1, #1, or buf:1; omit for active buffer)
        id: Option<String>,
        /// New content string (omit or pass --stdin to read from stdin)
        #[arg(long)]
        text: Option<String>,
        /// Read content from stdin
        #[arg(long)]
        stdin: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Replace a line range, byte range, or current selection (atomic, undoable with Cmd+Z)
    Replace {
        /// Buffer ID (e.g. 1, #1, or buf:1; omit for active buffer)
        id: Option<String>,
        /// 1-based inclusive line range, e.g. 10:25
        #[arg(long)]
        lines: Option<String>,
        /// UTF-8 byte range, e.g. 0:42
        #[arg(long)]
        bytes: Option<String>,
        /// Replace the current selection
        #[arg(long)]
        selection: bool,
        /// Replacement text (omit or pass --stdin to read from stdin)
        #[arg(long)]
        text: Option<String>,
        /// Read replacement text from stdin
        #[arg(long)]
        stdin: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Insert text at cursor, at a 1-based line, or append to end of buffer
    Insert {
        /// Buffer ID (e.g. 1, #1, or buf:1; omit for active buffer)
        id: Option<String>,
        /// Insert at current cursor (default)
        #[arg(long)]
        at_cursor: bool,
        /// Insert at start of 1-based line number
        #[arg(long)]
        line: Option<usize>,
        /// Append to end of buffer
        #[arg(long)]
        append: bool,
        /// Text to insert (omit or pass --stdin to read from stdin)
        #[arg(long)]
        text: Option<String>,
        /// Read text from stdin
        #[arg(long)]
        stdin: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Save buffer to disk
    Save {
        /// Buffer ID (e.g. 1, #1, or buf:1; omit for active buffer)
        id: Option<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Focus a buffer tab by ID
    Focus {
        /// Buffer ID to focus (e.g. 1, #1, or buf:1)
        id: String,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Close a buffer tab (also unblocks any --wait caller on that tab)
    Close {
        /// Buffer ID (e.g. 1, #1, or buf:1; omit for active buffer)
        id: Option<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

fn parse_range(spec: &str) -> anyhow::Result<(usize, usize)> {
    let parts: Vec<&str> = spec.split(':').collect();
    if parts.len() != 2 {
        anyhow::bail!("Expected range in START:END format, got '{spec}'");
    }
    let start: usize = parts[0].parse()?;
    let end: usize = parts[1].parse()?;
    Ok((start, end))
}

fn read_input_text(text: Option<String>, force_stdin: bool) -> anyhow::Result<String> {
    if !force_stdin && let Some(t) = text {
        return Ok(t);
    }
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    Ok(buf)
}

fn parse_buf_id(raw: &str) -> anyhow::Result<u64> {
    let s = raw.trim();
    let stripped = s
        .strip_prefix("buf:")
        .or_else(|| s.strip_prefix("BUF:"))
        .or_else(|| s.strip_prefix('#'))
        .unwrap_or(s);
    let head = stripped.split('#').next().unwrap_or(stripped);
    head.parse::<u64>()
        .map_err(|_| anyhow::anyhow!("Invalid buffer ID '{raw}' (expected e.g. 1, #1, or buf:1)"))
}

fn parse_opt_buf_id(raw: Option<String>) -> anyhow::Result<Option<u64>> {
    match raw {
        Some(s) => Ok(Some(parse_buf_id(&s)?)),
        None => Ok(None),
    }
}

fn run_buf_command(action: BufAction) -> anyhow::Result<()> {
    let (req, as_json, print_text_only) = match action {
        BufAction::List { json } => (IpcRequest::ListBuffers, json, false),
        BufAction::Info { id, json } => (
            IpcRequest::BufferInfo {
                id: parse_opt_buf_id(id)?,
            },
            json,
            false,
        ),
        BufAction::Read {
            id,
            lines,
            selection,
            json,
        } => {
            let (start_line, end_line) = match lines {
                Some(spec) => {
                    let (s, e) = parse_range(&spec)?;
                    (Some(s), Some(e))
                }
                None => (None, None),
            };
            (
                IpcRequest::ReadBuffer {
                    id: parse_opt_buf_id(id)?,
                    start_line,
                    end_line,
                    selection_only: selection,
                },
                json,
                !json,
            )
        }
        BufAction::Write {
            id,
            text,
            stdin,
            json,
        } => (
            IpcRequest::WriteBuffer {
                id: parse_opt_buf_id(id)?,
                text: read_input_text(text, stdin)?,
            },
            json,
            false,
        ),
        BufAction::Replace {
            id,
            lines,
            bytes,
            selection,
            text,
            stdin,
            json,
        } => {
            let target = if let Some(spec) = lines {
                let (start, end) = parse_range(&spec)?;
                ReplaceTarget::Lines { start, end }
            } else if let Some(spec) = bytes {
                let (start, end) = parse_range(&spec)?;
                ReplaceTarget::Bytes { start, end }
            } else if selection {
                ReplaceTarget::Selection
            } else {
                anyhow::bail!("Specify one of --lines START:END, --bytes START:END, or --selection");
            };
            (
                IpcRequest::ReplaceBuffer {
                    id: parse_opt_buf_id(id)?,
                    target,
                    text: read_input_text(text, stdin)?,
                },
                json,
                false,
            )
        }
        BufAction::Insert {
            id,
            at_cursor: _,
            line,
            append,
            text,
            stdin,
            json,
        } => {
            let position = if append {
                InsertPosition::Append
            } else if let Some(line) = line {
                InsertPosition::Line { line }
            } else {
                InsertPosition::Cursor
            };
            (
                IpcRequest::InsertBuffer {
                    id: parse_opt_buf_id(id)?,
                    position,
                    text: read_input_text(text, stdin)?,
                },
                json,
                false,
            )
        }
        BufAction::Save { id, json } => (
            IpcRequest::SaveBuffer {
                id: parse_opt_buf_id(id)?,
            },
            json,
            false,
        ),
        BufAction::Focus { id, json } => (
            IpcRequest::FocusBuffer {
                id: parse_buf_id(&id)?,
            },
            json,
            false,
        ),
        BufAction::Close { id, json } => (
            IpcRequest::CloseBuffer {
                id: parse_opt_buf_id(id)?,
            },
            json,
            false,
        ),
    };

    let resp = ipc::send_rpc(&req)?;

    if as_json {
        println!("{}", serde_json::to_string_pretty(&resp)?);
        if matches!(resp, IpcResponse::Error { .. }) {
            std::process::exit(1);
        }
        return Ok(());
    }

    match resp {
        IpcResponse::Error { message } => {
            anyhow::bail!("{message}");
        }
        IpcResponse::Ok {
            message,
            text,
            buffer,
            buffers,
            chat,
            ..
        } => {
            if print_text_only && let Some(t) = text {
                print!("{t}");
                return Ok(());
            }
            if let Some(msg) = message {
                println!("{msg}");
            }
            if let Some(c) = chat {
                println!(
                    "chat: open={} running={} model={} conv={:?} status={:?} messages={}",
                    c.open,
                    c.running,
                    c.model,
                    c.conversation_id,
                    c.live_status,
                    c.messages.len()
                );
                if let Some(last) = c.messages.last() {
                    println!("[{}] {}", last.role, last.content);
                }
            } else if let Some(list) = buffers {
                for b in list {
                    let active = if b.active { "*" } else { " " };
                    let dirty = if b.dirty { "●" } else { " " };
                    let temp = if b.temporary { " [temp]" } else { "" };
                    let path = b.path.as_deref().unwrap_or(&b.title);
                    println!(
                        "{active} buf:{} {dirty} L{}:C{} ({} lines)  {}{temp}",
                        b.id, b.cursor.line, b.cursor.col, b.lines, path
                    );
                }
            } else if let Some(b) = buffer {
                let path = b.path.as_deref().unwrap_or(&b.title);
                let temp = if b.temporary { " [temp]" } else { "" };
                println!(
                    "buf:{}  {}{temp}  L{}:C{} (byte {})  sel:{}..{}  lines:{}  dirty:{}",
                    b.id,
                    path,
                    b.cursor.line,
                    b.cursor.col,
                    b.cursor.offset,
                    b.selection.start_offset,
                    b.selection.end_offset,
                    b.lines,
                    b.dirty
                );
            }
            Ok(())
        }
    }
}

fn run_workspace_command(as_json: bool) -> anyhow::Result<()> {
    let resp = ipc::send_rpc(&IpcRequest::WorkspaceInfo)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&resp)?);
        if matches!(resp, IpcResponse::Error { .. }) {
            std::process::exit(1);
        }
        return Ok(());
    }

    match resp {
        IpcResponse::Error { message } => anyhow::bail!("{message}"),
        IpcResponse::Ok {
            workspace: Some(ws),
            ..
        } => {
            println!("workspace: {} ({})", ws.name, ws.root_dir);
            if !ws.active_dir.is_empty() && ws.active_dir != ws.root_dir {
                println!("active_dir: {}", ws.active_dir);
            }
            if let Some(ab) = &ws.active_buffer {
                let path = ab.path.as_deref().unwrap_or(&ab.title);
                if ab.selection.start_offset != ab.selection.end_offset {
                    println!(
                        "active: buf:{}  L{}:C{}-L{}:C{}  {}",
                        ab.id,
                        ab.selection.start_line,
                        ab.selection.start_col,
                        ab.selection.end_line,
                        ab.selection.end_col,
                        path
                    );
                    if !ab.selection.text.is_empty() {
                        let single_line: String = ab
                            .selection
                            .text
                            .replace('\n', "\\n")
                            .chars()
                            .take(120)
                            .collect();
                        println!("selection: {single_line}");
                    }
                } else {
                    println!(
                        "active: buf:{}  L{}:C{}  {}",
                        ab.id, ab.cursor.line, ab.cursor.col, path
                    );
                }
            }
            if !ws.open_buffers.is_empty() {
                println!("open buffers ({}):", ws.open_buffers.len());
                for b in &ws.open_buffers {
                    let marker = if b.active { "*" } else { " " };
                    let dirty = if b.dirty { " [dirty]" } else { "" };
                    let temp = if b.temporary { " [temp]" } else { "" };
                    let prot = if b.protected { " [protected: .env]" } else { "" };
                    let path = b.path.as_deref().unwrap_or(&b.title);
                    println!("{marker} buf:{:<3} {}{}{}{}", b.id, path, temp, dirty, prot);
                }
            }
            if ws.workspaces.len() > 1 {
                println!("workspaces ({}):", ws.workspaces.len());
                for w in &ws.workspaces {
                    let marker = if w.active { "*" } else { " " };
                    let tag = if w.pinned { "" } else { " [temp]" };
                    println!(
                        "{marker} {:<5} {}{} ({}, {} open)",
                        w.ref_id, w.name, tag, w.root_dir, w.open_buffers
                    );
                }
            }
            Ok(())
        }
        IpcResponse::Ok { message, .. } => {
            if let Some(m) = message {
                println!("{m}");
            }
            Ok(())
        }
    }
}

fn run_chat_command(action: ChatAction) -> anyhow::Result<()> {
    let (req, as_json) = match action {
        ChatAction::Send {
            prompt,
            model,
            json,
        } => (IpcRequest::ChatSend { prompt, model }, json),
        ChatAction::Status { json } => (IpcRequest::ChatStatus, json),
        ChatAction::Stop { json } => (IpcRequest::ChatStop, json),
        ChatAction::Clear { json } => (IpcRequest::ChatClear, json),
    };

    let resp = ipc::send_rpc(&req)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&resp)?);
        if matches!(resp, IpcResponse::Error { .. }) {
            std::process::exit(1);
        }
        return Ok(());
    }

    match resp {
        IpcResponse::Error { message } => anyhow::bail!("{message}"),
        IpcResponse::Ok { chat: Some(c), .. } => {
            println!(
                "chat: open={} running={} model={} conv={:?} status={:?} messages={}",
                c.open,
                c.running,
                c.model,
                c.conversation_id,
                c.live_status,
                c.messages.len()
            );
            if let Some(last) = c.messages.last()
                && !last.content.is_empty()
            {
                println!("[{}] {}", last.role, last.content);
            }
            Ok(())
        }
        IpcResponse::Ok { message, .. } => {
            if let Some(m) = message {
                println!("{m}");
            }
            Ok(())
        }
    }
}

fn run_dir_command(action: DirAction) -> anyhow::Result<()> {
    match action {
        DirAction::Query {
            path,
            query,
            stdin,
            limit,
            dotfiles,
            json,
        } => {
            let root = if let Some(p) = path {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let abs = if p.is_absolute() { p } else { cwd.join(p) };
                std::fs::canonicalize(&abs).unwrap_or(abs)
            } else if let Ok(IpcResponse::Ok {
                workspace: Some(ws),
                ..
            }) = ipc::send_rpc(&IpcRequest::WorkspaceInfo)
            {
                let dir = if ws.active_dir.is_empty() {
                    ws.root_dir
                } else {
                    ws.active_dir
                };
                PathBuf::from(dir)
            } else {
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
            };

            if !root.is_dir() {
                anyhow::bail!("Not a directory: {}", root.display());
            }

            let query_str = if stdin {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            } else {
                query.unwrap_or_else(|| "all".to_string())
            };

            let mut parsed =
                dir_query::parse_cirru_query(&query_str).map_err(|e| anyhow::anyhow!("{e}"))?;
            if let Some(lim) = limit {
                parsed.limit = Some(lim);
            }

            let out = dir_query::execute_dir_query(
                &root,
                &parsed,
                &query_str,
                dotfiles,
                8000,
                std::time::SystemTime::now(),
            );

            if json {
                println!("{}", serde_json::to_string_pretty(&out)?);
                return Ok(());
            }

            println!(
                "dir query: {} ({} matched / {} scanned)",
                out.root_dir, out.matched, out.total_scanned
            );
            println!("query: {}", out.canonical_query);
            for e in &out.entries {
                let ts = e.modified_local.as_deref().unwrap_or("—");
                let size_str = if e.is_dir {
                    "<dir>".to_string()
                } else {
                    dir_view::format_file_size(e.size_bytes)
                };
                println!(
                    "{:<9}  {:<19}  {:>9}  {:<10}  {}",
                    e.ref_id, ts, size_str, e.type_label, e.rel_path
                );
            }
            Ok(())
        }
        DirAction::View {
            path,
            mode,
            query,
            dotfiles,
            git_parent,
            clear,
            json,
        } => {
            let path_str = path.map(|p| {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let abs = if p.is_absolute() { p } else { cwd.join(p) };
                abs.display().to_string()
            });
            let resp = ipc::send_rpc(&IpcRequest::DirViewControl {
                path: path_str,
                mode,
                query,
                dotfiles,
                clear,
                git_parent,
            })?;
            print_dir_view_response(resp, json)
        }
        DirAction::Status { json } => {
            let resp = ipc::send_rpc(&IpcRequest::DirViewStatus)?;
            print_dir_view_response(resp, json)
        }
        DirAction::Open { target, json } => {
            let resp = ipc::send_rpc(&IpcRequest::DirViewOpen { target })?;
            print_context_response(resp, json)
        }
    }
}

fn print_dir_view_response(resp: IpcResponse, as_json: bool) -> anyhow::Result<()> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(&resp)?);
        if matches!(resp, IpcResponse::Error { .. }) {
            std::process::exit(1);
        }
        return Ok(());
    }
    match resp {
        IpcResponse::Error { message } => anyhow::bail!("{message}"),
        IpcResponse::Ok {
            dir_view: Some(dv), ..
        } => {
            println!(
                "dir view: {}  mode={}  cirru={}  matched={}/{}  {}",
                dv.ref_id, dv.mode, dv.cirru_mode, dv.matched_count, dv.total_files, dv.root_dir
            );
            if dv.has_git {
                let branch = dv.git_branch.as_deref().unwrap_or("HEAD");
                let scope = if dv.git_has_parent_repo {
                    if dv.git_show_parent {
                        "repo (with parent)"
                    } else {
                        "current dir only"
                    }
                } else {
                    "repo root"
                };
                println!(
                    "git: branch={branch}  uncommitted={}  scope={scope}",
                    dv.git_uncommitted_count
                );
            }
            if !dv.query.is_empty() {
                println!("query: {}", dv.query);
            }
            if let Some(err) = &dv.query_error {
                println!("query_error: {err}");
            }
            if let Some(sel) = &dv.selected_path {
                let sref = dv.selected_ref.as_deref().unwrap_or("selected");
                println!("selected ({sref}): {sel}");
            }
            for e in &dv.entries {
                let ts = e.modified_local.as_deref().unwrap_or("—");
                let size_str = if e.is_dir {
                    "<dir>".to_string()
                } else {
                    dir_view::format_file_size(e.size_bytes)
                };
                println!(
                    "{:<9}  {:<19}  {:>9}  {:<10}  {}",
                    e.ref_id, ts, size_str, e.type_label, e.rel_path
                );
            }
            Ok(())
        }
        IpcResponse::Ok { message, .. } => {
            if let Some(m) = message {
                println!("{m}");
            }
            Ok(())
        }
    }
}

fn run_context_command(as_json: bool) -> anyhow::Result<()> {
    let resp = ipc::send_rpc(&IpcRequest::ContextSnapshot)?;
    print_context_response(resp, as_json)
}

fn print_context_response(resp: IpcResponse, as_json: bool) -> anyhow::Result<()> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(&resp)?);
        if matches!(resp, IpcResponse::Error { .. }) {
            std::process::exit(1);
        }
        return Ok(());
    }
    match resp {
        IpcResponse::Error { message } => anyhow::bail!("{message}"),
        IpcResponse::Ok {
            context: Some(ctx), ..
        } => {
            let ws_temp = ctx
                .workspaces
                .iter()
                .find(|w| w.active)
                .is_some_and(|w| !w.pinned);
            let ws_tag = if ws_temp { " [temp]" } else { "" };
            println!(
                "workspace: {} {}{} ({})",
                ctx.workspace_ref, ctx.workspace_name, ws_tag, ctx.workspace_root
            );
            if !ctx.active_dir.is_empty() {
                println!("active_dir: {}", ctx.active_dir);
            }
            println!(
                "active: {}  feature={}",
                ctx.active_tab_ref.as_deref().unwrap_or("(none)"),
                ctx.active_feature
            );
            match &ctx.feature_state {
                ipc::ActiveFeatureStateDto::DirView(dv) => {
                    println!(
                        "  dir_view: mode={}  cirru={}  time={}  dotfiles={}  matched={}/{}",
                        dv.mode,
                        dv.cirru_mode,
                        dv.time_filter,
                        dv.dotfiles,
                        dv.matched_count,
                        dv.total_files
                    );
                    if !dv.query.is_empty() {
                        println!("  query: {}", dv.query);
                    }
                    if let Some(err) = &dv.query_error {
                        println!("  query_error: {err}");
                    }
                    if let Some(col) = &dv.active_column_dir {
                        println!("  column_dir: {col}");
                    }
                    if let Some(sel) = &dv.selected_path {
                        let sref = dv.selected_ref.as_deref().unwrap_or("selected");
                        println!("  selected ({sref}): {sel}");
                    }
                    if !dv.entries.is_empty() {
                        println!("  entries (showing {} of {}):", dv.entries.len(), dv.matched_count);
                        for e in dv.entries.iter().take(20) {
                            let size_str = if e.is_dir {
                                "<dir>".to_string()
                            } else {
                                dir_view::format_file_size(e.size_bytes)
                            };
                            println!(
                                "    {:<9} {:<8} {:>9}  {}",
                                e.ref_id, e.type_label, size_str, e.rel_path
                            );
                        }
                    }
                }
                ipc::ActiveFeatureStateDto::TextEditor {
                    coord_ref,
                    title,
                    path,
                    dirty,
                    temporary,
                    protected,
                    linked_task_ref,
                    lines,
                    selection,
                    ..
                } => {
                    let loc = path.as_deref().unwrap_or(title.as_str());
                    let flags = format!(
                        "{}{}{}{}",
                        if *temporary { " [temp]" } else { "" },
                        if *dirty { " [dirty]" } else { "" },
                        if *protected { " [protected]" } else { "" },
                        linked_task_ref
                            .as_deref()
                            .map(|t| format!(" [{t}]"))
                            .unwrap_or_default()
                    );
                    println!("  editor: {coord_ref}  ({lines} lines)  {loc}{flags}");
                    if selection.start_offset != selection.end_offset && !selection.text.is_empty() {
                        let snippet: String = selection
                            .text
                            .replace('\n', "\\n")
                            .chars()
                            .take(120)
                            .collect();
                        println!("  selection: {snippet}");
                    }
                }
                ipc::ActiveFeatureStateDto::MarkdownPreview {
                    tab_ref,
                    title,
                    path,
                    outline_open,
                    lines,
                    headings,
                    ..
                } => {
                    let loc = path.as_deref().unwrap_or(title.as_str());
                    println!(
                        "  markdown_preview: {tab_ref}  outline={outline_open}  lines={lines}  headings={}  {loc}",
                        headings.len()
                    );
                }
                ipc::ActiveFeatureStateDto::CirruView {
                    tab_ref,
                    is_snapshot,
                    package,
                    open_panels,
                    selected_ref,
                    selected_expr,
                    ..
                } => {
                    println!(
                        "  cirru_view: {tab_ref}  snapshot={is_snapshot}  package={:?}",
                        package
                    );
                    if !open_panels.is_empty() {
                        println!("  panels: {}", open_panels.join(", "));
                    }
                    if let Some(sr) = selected_ref {
                        println!(
                            "  selected ({sr}): {}",
                            selected_expr.as_deref().unwrap_or("")
                        );
                    }
                }
                ipc::ActiveFeatureStateDto::EnvPreview {
                    tab_ref,
                    mask_mode,
                    entry_count,
                    sensitive_count,
                    keys,
                    ..
                } => {
                    println!(
                        "  env_preview: {tab_ref}  mask={mask_mode}  keys={entry_count} (sensitive={sensitive_count}; values hidden)"
                    );
                    for k in keys.iter().take(15) {
                        let tag = if k.sensitive { "secret" } else { "plain" };
                        println!("    {:<28} [{tag}]", k.ref_id);
                    }
                }
                ipc::ActiveFeatureStateDto::BinaryView {
                    tab_ref,
                    binary_kind,
                    sub_tab,
                    file_size,
                    magic_summary,
                    hex_offset_ref,
                    duration,
                    dimensions,
                    wasm_sections,
                    wasm_imports,
                    wasm_exports,
                    ..
                } => {
                    println!(
                        "  binary_view: {tab_ref}  kind={binary_kind}  tab={sub_tab}  size={}  {magic_summary}  {hex_offset_ref}",
                        dir_view::format_file_size(*file_size)
                    );
                    if duration.is_some() || dimensions.is_some() {
                        println!("  media: duration={:?}  dimensions={:?}", duration, dimensions);
                    }
                    if let Some(sec) = wasm_sections {
                        println!(
                            "  wasm: sections={sec}  imports={}  exports={}",
                            wasm_imports.unwrap_or(0),
                            wasm_exports.unwrap_or(0)
                        );
                    }
                }
                ipc::ActiveFeatureStateDto::None => {}
            }
            println!(
                "composer: rail={}  mode={}  model={}  voice={}",
                if ctx.composer.rail_open { "open" } else { "closed" },
                ctx.composer.mode,
                ctx.composer.model,
                if ctx.composer.voice_listening {
                    "listening"
                } else {
                    "idle"
                }
            );
            if !ctx.open_tabs.is_empty() {
                println!("tabs ({}):", ctx.open_tabs.len());
                for t in &ctx.open_tabs {
                    let marker = if t.active { "*" } else { " " };
                    let temp = if t.temporary { " [temp]" } else { "" };
                    println!(
                        "{marker} {:<7} [{:<16}] {}{} — {}",
                        t.ref_id, t.feature, t.title, temp, t.detail
                    );
                }
            }
            if !ctx.tasks.is_empty() {
                println!("tasks ({}):", ctx.tasks.len());
                for t in &ctx.tasks {
                    println!("  {}", format_task_line(t));
                }
            }
            Ok(())
        }
        IpcResponse::Ok { message, .. } => {
            if let Some(m) = message {
                println!("{m}");
            }
            Ok(())
        }
    }
}

fn parse_task_id(raw: &str) -> anyhow::Result<u64> {
    let s = raw.trim();
    let stripped = s
        .strip_prefix("task:")
        .or_else(|| s.strip_prefix("TASK:"))
        .or_else(|| s.strip_prefix('#'))
        .unwrap_or(s);
    stripped
        .parse::<u64>()
        .map_err(|_| anyhow::anyhow!("Invalid task ID '{raw}' (expected e.g. 1, #1, or task:1)"))
}

fn format_task_line(t: &ipc::TaskInfoDto) -> String {
    let status = match (t.status.as_str(), t.exit_code) {
        ("running", _) => "running".to_string(),
        ("done", Some(code)) => format!("done({code})"),
        (s, _) => s.to_string(),
    };
    let pid = t.pid.map(|p| format!(" pid={p}")).unwrap_or_default();
    let buf = t
        .output_buffer_id
        .map(|b| format!(" buf:{b}"))
        .unwrap_or_default();
    format!(
        "task:{:<3} [{} · {}{}{}]  {}",
        t.id, t.kind, status, pid, buf, t.title
    )
}

fn run_task_command(action: TaskAction) -> anyhow::Result<()> {
    let (req, as_json, print_text_only) = match action {
        TaskAction::List { json } => (IpcRequest::TaskList, json, false),
        TaskAction::Run {
            command,
            cwd,
            open_buffer,
            json,
        } => {
            let cwd_str = cwd.map(|p| {
                let cur = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let abs = if p.is_absolute() { p } else { cur.join(p) };
                abs.display().to_string()
            });
            (
                IpcRequest::TaskRun {
                    command,
                    cwd: cwd_str,
                    open_buffer,
                },
                json,
                false,
            )
        }
        TaskAction::Logs { id, tail, json } => (
            IpcRequest::TaskLogs {
                id: parse_task_id(&id)?,
                tail,
            },
            json,
            !json,
        ),
        TaskAction::Stop { id, json } => (
            IpcRequest::TaskStop {
                id: parse_task_id(&id)?,
            },
            json,
            false,
        ),
        TaskAction::Restart {
            id,
            open_buffer,
            json,
        } => (
            IpcRequest::TaskRestart {
                id: parse_task_id(&id)?,
                open_buffer,
            },
            json,
            false,
        ),
        TaskAction::Open { id, json } => (
            IpcRequest::TaskOpenBuffer {
                id: parse_task_id(&id)?,
            },
            json,
            false,
        ),
        TaskAction::Remove { id, json } => (
            IpcRequest::TaskRemove {
                id: parse_task_id(&id)?,
            },
            json,
            false,
        ),
    };

    let resp = ipc::send_rpc(&req)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&resp)?);
        if matches!(resp, IpcResponse::Error { .. }) {
            std::process::exit(1);
        }
        return Ok(());
    }

    match resp {
        IpcResponse::Error { message } => anyhow::bail!("{message}"),
        IpcResponse::Ok {
            text: Some(txt), ..
        } if print_text_only => {
            print!("{txt}");
            Ok(())
        }
        IpcResponse::Ok {
            tasks: Some(list), ..
        } => {
            if list.is_empty() {
                println!("(no tasks in active workspace)");
            } else {
                for t in &list {
                    println!("{}", format_task_line(t));
                }
            }
            Ok(())
        }
        IpcResponse::Ok { task: Some(t), .. } => {
            println!("{}", format_task_line(&t));
            Ok(())
        }
        IpcResponse::Ok { message, .. } => {
            if let Some(m) = message {
                println!("{m}");
            }
            Ok(())
        }
    }
}

fn resolve_paths(files: Vec<PathBuf>) -> Vec<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    files
        .into_iter()
        .map(|p| if p.is_absolute() { p } else { cwd.join(p) })
        .collect()
}

fn main() {
    let cli = Cli::parse();

    match cli.command {
        Some(Commands::Skill) => {
            print!("{}", include_str!("../docs/agent-cli.md"));
            return;
        }
        Some(Commands::LogPath) => {
            println!("{}", logger::log_file_path().display());
            return;
        }
        Some(Commands::Context { json }) => {
            if let Err(err) = run_context_command(json) {
                logger::error("cli", format!("context command failed: {err}"));
                eprintln!("error: {err}");
                std::process::exit(1);
            }
            return;
        }
        Some(Commands::Workspace { json }) => {
            if let Err(err) = run_workspace_command(json) {
                logger::error("cli", format!("workspace command failed: {err}"));
                eprintln!("error: {err}");
                std::process::exit(1);
            }
            return;
        }
        Some(Commands::Buf { action }) => {
            if let Err(err) = run_buf_command(action) {
                logger::error("cli", format!("buf command failed: {err}"));
                eprintln!("error: {err}");
                std::process::exit(1);
            }
            return;
        }
        Some(Commands::Chat { action }) => {
            if let Err(err) = run_chat_command(action) {
                logger::error("cli", format!("chat command failed: {err}"));
                eprintln!("error: {err}");
                std::process::exit(1);
            }
            return;
        }
        Some(Commands::Dir { action }) => {
            if let Err(err) = run_dir_command(action) {
                logger::error("cli", format!("dir command failed: {err}"));
                eprintln!("error: {err}");
                std::process::exit(1);
            }
            return;
        }
        Some(Commands::Task { action }) => {
            if let Err(err) = run_task_command(action) {
                logger::error("cli", format!("task command failed: {err}"));
                eprintln!("error: {err}");
                std::process::exit(1);
            }
            return;
        }
        None => {}
    }

    logger::init();
    logger::info(
        "main",
        format!(
            "Starting sapium-text (wait={}, files={:?}, log={})",
            cli.wait,
            cli.files,
            logger::log_file_path().display()
        ),
    );

    let files = resolve_paths(cli.files);

    // `--wait` opens a dedicated, standalone buffer-only temporary window and exits when closed,
    // without touching the main single-window instance or its IPC socket.
    if cli.wait {
        gpui_kit::application()
            .with_assets(gpui_kit::assets::Assets)
            .run(move |cx| {
                gpui_kit::init(cx);
                actions::bind_keys(cx);
                actions::setup_menus(cx);
                Theme::change(ThemeMode::Dark, None, cx);

                cx.on_window_closed(|cx, _| {
                    if cx.windows().is_empty() {
                        cx.quit();
                    }
                })
                .detach();

                let bounds = Bounds::centered(None, size(px(860.0), px(620.0)), cx);
                let options = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: None,
                        appears_transparent: true,
                        traffic_light_position: Some(point(px(12.0), px(12.0))),
                    }),
                    ..Default::default()
                };

                let initial_files = files.clone();
                gpui_kit::open_window(options, cx, move |window, cx| {
                    cx.new(|cx| Workspace::new_wait_window(initial_files, window, cx))
                })
                .detach_and_log_err(cx);

                cx.activate(true);
            });
        return;
    }

    // Normal mode: single-window instance. Forward files to an existing instance if running.
    match ipc::try_send_open_to_running_instance(&files, false) {
        Ok(true) => return,
        Ok(false) => {}
        Err(err) => {
            eprintln!("sapium-text IPC warning: {err}");
        }
    }

    // Start IPC server for subsequent CLI / `--wait` / `buf` RPC invocations.
    let (ipc_rx, _socket_guard) = match ipc::start_ipc_server() {
        Ok((rx, guard)) => {
            logger::info(
                "ipc",
                format!("IPC socket listening at {}", ipc::socket_path().display()),
            );
            (Some(rx), Some(guard))
        }
        Err(err) => {
            logger::error("ipc", format!("Failed to bind IPC socket: {err}"));
            eprintln!("sapium-text failed to bind IPC socket: {err}");
            (None, None)
        }
    };

    let initial_files = files;

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            actions::bind_keys(cx);
            actions::setup_menus(cx);
            let saved_dark = bookmarks::DirectoryBookmarks::load()
                .dark_mode
                .unwrap_or(true);
            Theme::change(
                if saved_dark {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                },
                None,
                cx,
            );

            let bounds = Bounds::centered(None, size(px(1240.0), px(800.0)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: None,
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(12.0), px(12.0))),
                }),
                ..Default::default()
            };

            let mut ipc_rx = ipc_rx;
            let initial_files = initial_files.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| Workspace::new(initial_files, ipc_rx.take(), window, cx))
            })
            .detach_and_log_err(cx);

            cx.activate(true);
        });
}

#[cfg(test)]
mod tests {
    use super::{parse_buf_id, parse_task_id};

    #[::core::prelude::v1::test]
    fn parses_flexible_task_id_formats() {
        assert_eq!(parse_task_id("3").unwrap(), 3);
        assert_eq!(parse_task_id("#12").unwrap(), 12);
        assert_eq!(parse_task_id("task:7").unwrap(), 7);
        assert_eq!(parse_task_id("TASK:42").unwrap(), 42);
        assert!(parse_task_id("abc").is_err());
    }

    #[::core::prelude::v1::test]
    fn parses_flexible_buf_id_formats() {
        assert_eq!(parse_buf_id("2").unwrap(), 2);
        assert_eq!(parse_buf_id("#5").unwrap(), 5);
        assert_eq!(parse_buf_id("buf:9").unwrap(), 9);
        assert_eq!(parse_buf_id("BUF:11").unwrap(), 11);
        assert_eq!(parse_buf_id("buf:4#L12:C1").unwrap(), 4);
        assert!(parse_buf_id("nope").is_err());
    }
}
