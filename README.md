# Sapium Text

Fast, minimalist, GPU-accelerated macOS text editor built with **GPUI (`gpui-kit`)** and **Rust**.

Designed to keep Sublime Text's best traits—instant startup, low memory footprint, Metal GPU text rendering, Command Palette, and `--wait` CLI integration—while adding native **Markdown** & **Calcit Snapshot (`.cirru`)** previews, **bookmarked directory jumping**, and **AI Agent / `agy` CLI integration**.

## Features

- **Native macOS Performance**: Metal GPU rendering via GPUI, unified 38px transparent titlebar, ~33 MB `.app` bundle, targeting **macOS 14.0+**.
- **Buffer / Preview Dual Mode** (`⌘⇧V`):
  - **Markdown** (`.md`, `.markdown`, `.mdx`): Centered reading mode, clickable task checkboxes synced back to source (undoable with `⌘Z`), heading outline (`TOC`), CJK + Latin word count, and formatting shortcuts.
  - **Calcit Snapshot Viewer** (`.cirru`): Auto-detects Calcit snapshot files (`:package` + `:files`) and renders `ENTRIES` multi-level expandable call trees, `NAMESPACES`, horizontal multi-panel code stack, authentic `calcit-viewer` Cirru layout & colors, dashed-underlined clickable symbol links, and jitter-free expression/leaf click selection. Plain `.cirru` files reuse the same Cirru layout component.
  - **Other file types**: Pure `Buffer` editing mode (no accidental preview).
- **Workspaces & 2-Level Directory Sidebar**:
  - **Top Bar = Workspaces**: Each top-bar workspace is anchored to its own root directory and isolates its own open buffers, directory tree, preview state, and Tasks rail (`+` adds a new workspace; `★` pins/unpins it in `~/.config/sapium-text/bookmarks.json`).
  - **Left Sidebar (`⌘\`)**: VS Code-style **Open Buffers** list above a **2-level Directory Tree** anchored to the workspace root (expanding a folder folds siblings to keep focus; overflow entries show `… +N more`).
  - **Quick Open (`⌘P`)**: First-level non-recursive file jump (hides dotfiles unless `.` is typed); typing `/` switches to **Folders-only** segment matching with live path completion (`~/...`, `../...`, `/...`).
- **Single-Window + Standalone `--wait` Mode**:
  - Normal launches reuse the single main window over Unix Domain Socket IPC.
  - `sapium --wait <file>` opens a dedicated, minimal **buffer-only** temporary window (`EDITOR="sapium --wait"`) and exits immediately when closed.
- **Built-in Interaction & Tasks Rail (`⌘L`)**:
  - Full-height right rail with a 2-row monospace composer (auto-grows 1–6 lines, `Enter` to send, `Shift+Enter` for newline), grouped base model selector + separate `Low`/`Med`/`High` effort toggle (default `Med`), and **native macOS Voice Dictation** (`sapium-dictate`, on-device `SFSpeechRecognizer`, continuous append-only across pauses).
  - Plain text dispatches an AI task via local Antigravity (`agy` `--output-format stream-json`) with automatic active workspace, selection, and open-buffers context (`⌘Z` undoable live edits).
  - Prefix any input with `$ <cmd>` to execute shell commands in the active workspace's root directory.
  - Both AI and shell runs appear as unified task cards showing tail logs; click any card to open its full output as a live-synced `.md` buffer (supporting both Buffer & Preview views) or **Insert** into the active buffer.
- **Programmable Live Buffer & Workspace CLI + Auto-Reload**:
  - `sapium workspace [--json]`, `sapium buf ...`, `sapium chat ...`, `sapium skill` (embedded AI Agent reference, zero global skill pollution), and `sapium log-path` (rotating logs at `~/Library/Logs/SapiumText/sapium-text.log`).
  - Automatically reloads open files changed on disk when the buffer has no unsaved edits.

## Keyboard Shortcuts (macOS)

| Action | Shortcut |
| :--- | :--- |
| Quick Open (Files / `/` for Folders) | `⌘P` |
| Command Palette | `⌘⇧P` |
| Toggle Preview (Markdown / Calcit) | `⌘⇧V` |
| Toggle Sidebar (Open Buffers & Directory Tree) | `⌘\` |
| Toggle Interaction & Tasks (`AI` / `$ <cmd>`) | `⌘L` |
| Toggle Markdown Outline (TOC) | `⌘⇧O` |
| Copy Buffer Coordinates (for AI Agent) | `⌘⇧C` |
| Keyboard Shortcuts Reference | `⌘/` |
| Dismiss Modal / Overlay | `Esc` |
| New / Open / Save / Close Tab | `⌘N` / `⌘O` / `⌘S` / `⌘W` |
| Switch Tabs | `⌘⌥→` / `⌘⌥←` · `⌘1`–`⌘9` |
| Markdown Bold / Italic / Code | `⌘B` / `⌘I` / `⌘E` |
| Markdown Link / Heading (H2) | `⌘⇧K` / `⌘⇧H` |
| Find / Multi-cursor (`SelectNextOccurrence`) / Undo | `⌘F` / `⌘D` / `⌘Z` |

## Build & Package (macOS 14.0+)

Requires Rust `1.100.0` (pinned in [rust-toolchain.toml](rust-toolchain.toml)) and Xcode Command Line Tools (`metal`, `sips`, `iconutil`).

```bash
# Development run
cargo run

# Run unit tests
cargo test

# Build release binary (MACOSX_DEPLOYMENT_TARGET=14.0) and assemble dist/Sapium Text.app
./scripts/package-macos.sh
```

### Install to `/Applications` & Link CLI

```bash
rm -rf "/Applications/Sapium Text.app" && cp -R "dist/Sapium Text.app" "/Applications/"
ln -sf "/Applications/Sapium Text.app/Contents/MacOS/sapium-text" /usr/local/bin/sapium
```

## CLI Quick Reference

```bash
# Open file(s) in the main single-window instance
sapium notes.md

# Open a standalone buffer-only temporary window and block until closed
sapium --wait commit-msg.md

# Print the embedded AI Agent SKILL / CLI reference on demand
sapium skill

# Inspect the active workspace (root dir, active buffer, selection, and open buffers)
sapium workspace --json

# Inspect and edit live buffers in the active workspace
sapium buf list --json
sapium buf read 1 --lines 1:20
sapium buf replace 1 --selection --stdin < edited.md

# Trigger or inspect the built-in Tasks rail
sapium chat send "Align the Markdown table in buf:1" --model gemini-4-neon-medium
sapium chat status

# Print rotating log path
sapium log-path
```

For the full machine-readable CLI & JSON schema reference, see **[docs/agent-cli.md](docs/agent-cli.md)** (or run `sapium skill`).

## License

MIT
