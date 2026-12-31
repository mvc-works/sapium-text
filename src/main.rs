mod actions;
mod ai_chat;
mod bookmarks;
mod calcit_snapshot;
mod cirru_view;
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
        /// Buffer ID (omit for active buffer)
        id: Option<u64>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Read buffer text (full, 1-based line range, or current selection)
    Read {
        /// Buffer ID (omit for active buffer)
        id: Option<u64>,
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
        /// Buffer ID (omit for active buffer)
        id: Option<u64>,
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
        /// Buffer ID (omit for active buffer)
        id: Option<u64>,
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
        /// Buffer ID (omit for active buffer)
        id: Option<u64>,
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
        /// Buffer ID (omit for active buffer)
        id: Option<u64>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Focus a buffer tab by ID
    Focus {
        /// Buffer ID to focus
        id: u64,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Close a buffer tab (also unblocks any --wait caller on that tab)
    Close {
        /// Buffer ID (omit for active buffer)
        id: Option<u64>,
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

fn run_buf_command(action: BufAction) -> anyhow::Result<()> {
    let (req, as_json, print_text_only) = match action {
        BufAction::List { json } => (IpcRequest::ListBuffers, json, false),
        BufAction::Info { id, json } => (IpcRequest::BufferInfo { id }, json, false),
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
                    id,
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
                id,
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
                    id,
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
                    id,
                    position,
                    text: read_input_text(text, stdin)?,
                },
                json,
                false,
            )
        }
        BufAction::Save { id, json } => (IpcRequest::SaveBuffer { id }, json, false),
        BufAction::Focus { id, json } => (IpcRequest::FocusBuffer { id }, json, false),
        BufAction::Close { id, json } => (IpcRequest::CloseBuffer { id }, json, false),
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
                    let path = b.path.as_deref().unwrap_or(&b.title);
                    println!(
                        "{active} buf:{} {dirty} L{}:C{} ({} lines)  {}",
                        b.id, b.cursor.line, b.cursor.col, b.lines, path
                    );
                }
            } else if let Some(b) = buffer {
                let path = b.path.as_deref().unwrap_or(&b.title);
                println!(
                    "buf:{}  {}  L{}:C{} (byte {})  sel:{}..{}  lines:{}  dirty:{}",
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
                    let path = b.path.as_deref().unwrap_or(&b.title);
                    println!("{marker} buf:{:<3} {}{}", b.id, path, dirty);
                }
            }
            if ws.workspaces.len() > 1 {
                println!("workspaces ({}):", ws.workspaces.len());
                for w in &ws.workspaces {
                    let marker = if w.active { "*" } else { " " };
                    println!(
                        "{marker} {} ({}, {} open)",
                        w.name, w.root_dir, w.open_buffers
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
