# Sapium Text

Fast, minimalist, GPU-accelerated macOS text editor built with **GPUI (`gpui-kit`)** and **Rust**.

Designed to keep Sublime Text's best traits—instant startup, low memory footprint, Metal GPU text rendering, Command Palette, and `--wait` CLI integration—while adding native **Markdown** & **Calcit Snapshot (`.cirru`)** previews, **bookmarked directory jumping**, and **AI Agent / `agy` CLI integration**.

## Features

- **Native macOS Performance**: Metal GPU rendering via GPUI, unified 38px transparent titlebar, ~33 MB `.app` bundle, targeting **macOS 14.0+**.
- **Buffer / Preview Dual Mode** (`⌘⇧V`):
  - **Markdown** (`.md`, `.markdown`, `.mdx`): Centered reading mode, clickable task checkboxes synced back to source (undoable with `⌘Z`), heading outline (`TOC`), CJK + Latin word count, and formatting shortcuts.
  - **Calcit Snapshot Viewer** (`.cirru`): Auto-detects Calcit snapshot files (`:package` + `:files`) and renders `ENTRIES` multi-level expandable call trees, `NAMESPACES`, horizontal multi-panel code stack, authentic `calcit-viewer` Cirru layout & colors, dashed-underlined clickable symbol links, and jitter-free expression/leaf click selection. Plain `.cirru` files reuse the same Cirru layout component.
  - **Env Table** (`.env`, `.env.*`, `*.env`): Opens in masked table preview by default with **Mask All** / **Mask Secrets** / **Reveal All** modes, per-row eye toggle, and one-click copy. `.env` buffers are marked `protected: true` and blocked from CLI/AI reads (`[PROTECTED: .env ...]`).
  - **Binary Files (Preview-Only)**: Auto-detects binary files (via extension + 8 KB header sniff) so they never open in the text editor. **Video & Audio** delegate playback to macOS (`Play in System`, `Quick Look`, `mdls` metadata + thumbnail), **`.wasm`** renders a pure-Rust section/import/export inspector, **Images** render on Metal GPU, and all binary files include a paginated **Hex View** (4 KB/page).
  - **Directory Buffers (`⌘⇧E` / `sapium .` / direct-click any folder in sidebar)**: Open any folder directly in the center pane with **Recent** (recursive newest-first + Text / structured **Cirru** `filter (...) (...)` query bar + numbered `entry:1..N` rows + priority middle-ellipsis filenames), Finder-style **Columns** (2-line middle-ellipsis filenames + hover tooltip + bottom path bar), **Tree**, and **Git** views (uncommitted files grouped by Staged / Staged+Unstaged / Unstaged / Untracked / Conflicts with `+added / -deleted` diffstats and proportion bars; hidden on non-Git folders and ignoring child repos; scoped to the current directory by default with a bottom toggle for parent-repo changes), plus right-click actions (`Add as New Workspace`, `Reveal in Finder`, `Rename`, `Duplicate`, `Move to Trash`). Scriptable via `sapium dir query -q "filter (type video) (within 1d) (sort mtime desc)"`, `sapium dir view --mode git`, and `sapium dir open entry:1`.
  - **Other text file types**: Pure `Buffer` editing mode (no accidental preview).
- **Workspaces & Directory Sidebar**:
  - **Top Bar = Workspaces**: Each top-bar workspace is anchored to its own root directory and isolates its own open buffers, directory tree, preview state, and Tasks rail. At most one temporary (`temp`) unpinned workspace resides at the rightmost slot with a **Swap** button to replace its directory (`+` appears when no `temp` workspace exists; `★` pins/unpins in `~/.config/sapium-text/bookmarks.json`). Each workspace keeps at most one resident plain-text `untitled` `temp` buffer (never treated as Markdown).
  - **Left Sidebar (`⌘\`)**: VS Code-style **Open Buffers** list with a fixed 6-row reserved height and scrollbar (preventing vertical shifting when opening/closing files) above a **first-level collapsed Directory Tree** by default (clicking a folder opens Directory View; `▸` expands subfolders; overflow entries show `… +N more`). Active directory resolution is context-sensitive: when a Directory View tab is active, `active_dir` tracks its current folder; otherwise it uses the workspace root.
  - **Quick Open (`⌘P`)**: First-level non-recursive file jump (hides dotfiles unless `.` is typed); typing `/` switches to **Folders-only** segment matching with live path completion (`~/...`, `../...`, `/...`).
- **Single-Window + Standalone `--wait` Mode**:
  - Normal launches reuse the single main window over Unix Domain Socket IPC.
  - `sapium --wait <file>` opens a dedicated, minimal **buffer-only** temporary window (`EDITOR="sapium --wait"`) and exits immediately when closed.
- **Built-in Interaction & Tasks Rail (`⌘L`)**:
  - Full-height right rail with a 2-row composer (normal UI font in AI mode, compact `12px` monospace in Command mode; auto-grows 1–6 lines, `Enter` to send, `Shift+Enter` for newline), an explicit **`AI` ↔ `CMD`** mode toggle button (with a distinct emerald terminal color shift in Command mode), grouped base model selector + separate `Low`/`Med`/`High` effort toggle (default **Gemini Helium**, `Med`), and **native macOS Voice Dictation** (`sapium-dictate`, on-device `SFSpeechRecognizer`, continuous append-only across pauses with live cursor-end tracking).
  - Plain text in AI mode dispatches an AI task via local Antigravity (`agy` `--output-format stream-json`) with automatic active workspace, selection, open-buffers, and active-tasks context (`⌘Z` undoable live edits).
  - Command mode (or `$ <cmd>` prefix) executes shell commands in their own Unix process group in the context-sensitive active directory; both AI and shell runs appear as chronologically ordered task cards (oldest at top, newest at bottom above the composer) with bounded card height, live-synced `.md` buffers, one-click **Restart**, **Stop**, and **Insert**, `"Clear Done"` preserving running tasks, and inline confirmation before stopping/closing running tasks.
  - **Delegated Task CLI (`sapium task ...`)**: AI tasks and terminal scripts can start, list, tail logs, stop, and restart visible Sapium Text command tasks (`sapium task run`, `list`, `logs`, `restart`, `stop`, `open`, `remove`).
- **Programmable Live Context, Buffer & Workspace CLI + Auto-Reload**:
  - `sapium context [--json]` (`sapium ctx`) exposes the live active feature state (editor, preview, directory query & `entry:1..N`, Calcit panels/node, binary/Wasm, `.env` keys, composer mode, and tasks) using unified reference IDs (`ws:N`, `buf:N`, `entry:N`, `task:N`).
  - `sapium workspace [--json]`, `sapium buf ...`, `sapium dir ...`, `sapium task ...`, `sapium chat ...`, `sapium skill` (embedded AI Agent reference, zero global skill pollution), and `sapium log-path` (rotating logs at `~/Library/Logs/SapiumText/sapium-text.log`).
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

# Inspect live editor context, active feature state, and reference IDs (ws:N, buf:N, entry:N, task:N)
sapium context --json   # or: sapium ctx

# Inspect the active workspace (root dir, active buffer, selection, and open buffers)
sapium workspace --json

# Query & drive Directory View with structured parenthesized Cirru syntax
sapium dir view --mode recent -q "filter (type video) (within 1d) (sort mtime desc)"
sapium dir open entry:1

# Inspect and edit live buffers in the active workspace (accepts 1, #1, or buf:1)
sapium buf list --json
sapium buf read buf:1 --lines 1:20
sapium buf replace buf:1 --selection --stdin < edited.md

# Trigger or inspect the built-in Tasks rail
sapium chat send "Align the Markdown table in buf:1" --model gemini-helium-medium
sapium chat status

# Print rotating log path
sapium log-path
```

For the full machine-readable CLI & JSON schema reference, see **[docs/agent-cli.md](docs/agent-cli.md)** (or run `sapium skill`).

## License

MIT
