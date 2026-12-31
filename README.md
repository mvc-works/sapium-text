# Sapium Text

Fast, minimalist, GPU-accelerated macOS text editor built with **GPUI (`gpui-kit`)** and **Rust**.

Designed to keep Sublime Text's best traits—instant startup, low memory footprint, Metal GPU text rendering, Command Palette, and `--wait` CLI integration—while adding native **Markdown** & **Calcit Snapshot (`.cirru`)** previews, **bookmarked directory jumping**, and **AI Agent / `agy` CLI integration**.

## Features

- **Native macOS Performance**: Metal GPU rendering via GPUI, unified 38px transparent titlebar, ~33 MB `.app` bundle, targeting **macOS 14.0+**.
- **Buffer / Preview Dual Mode** (`⌘⇧V`):
  - **Markdown** (`.md`, `.markdown`, `.mdx`): Centered reading mode, clickable task checkboxes synced back to source (undoable with `⌘Z`), heading outline (`TOC`), CJK + Latin word count, and formatting shortcuts.
  - **Calcit Snapshot Viewer** (`.cirru`): Auto-detects Calcit snapshot files (`:package` + `:files`) and renders `ENTRIES` multi-level expandable call trees, `NAMESPACES`, horizontal multi-panel code stack, authentic `calcit-viewer` Cirru layout & colors, dashed-underlined clickable symbol links, and jitter-free expression/leaf click selection. Plain `.cirru` files reuse the same Cirru layout component.
  - **Other file types**: Pure `Buffer` editing mode (no accidental preview).
- **Quick Open & Pinned Directories**:
  - `⌘P`: First-level non-recursive file jump (hides dotfiles unless `.` is typed); typing `/` switches to **Folders-only** segment matching with live path completion (`~/...`, `../...`, `/...`).
  - Always-on left **Pinned Directories** sidebar (`⌘\` to toggle) with `↑ Up`, `Browse…`, and persistent bookmarks (`~/.config/sapium-text/bookmarks.json`, also remembers last working directory, theme, and soft-wrap).
- **Single-Window + Standalone `--wait` Mode**:
  - Normal launches reuse the single main window over Unix Domain Socket IPC.
  - `sapium --wait <file>` opens a dedicated, minimal **buffer-only** temporary window (`EDITOR="sapium --wait"`) and exits immediately when closed.
- **Built-in AI Chat (`⌘L`) & Inline `/RUN`**:
  - Drives local Antigravity (`agy`) via `--output-format stream-json` with model selector (`agy models`) and live buffer editing (`⌘Z` undoable).
  - Prefix any prompt with `/RUN <cmd>` to execute shell commands in the current directory—collapsed into a top status card showing tail logs, with one-click **Buffer** (open full output as a tab) and **Insert**.
- **Programmable Live Buffer CLI & Auto-Reload**:
  - `sapium buf ...`, `sapium chat ...`, `sapium skill` (embedded AI Agent reference, zero global skill pollution), and `sapium log-path` (rotating logs at `~/Library/Logs/SapiumText/sapium-text.log`).
  - Automatically reloads open files changed on disk when the buffer has no unsaved edits.

## Keyboard Shortcuts (macOS)

| Action | Shortcut |
| :--- | :--- |
| Quick Open (Files / `/` for Folders) | `⌘P` |
| Command Palette | `⌘⇧P` |
| Toggle Preview (Markdown / Calcit) | `⌘⇧V` |
| Toggle Pinned Directories Sidebar | `⌘\` |
| Toggle AI Chat (`agy` & `/RUN <cmd>`) | `⌘L` |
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

# Inspect and edit live buffers from terminal or local AI Agents
sapium buf list --json
sapium buf read 1 --lines 1:20
sapium buf replace 1 --selection --stdin < edited.md

# Trigger or inspect the built-in agy chat panel
sapium chat send "Align the Markdown table in buf:1" --model gemini-4-neon-low
sapium chat status

# Print rotating log path
sapium log-path
```

For the full machine-readable CLI & JSON schema reference, see **[docs/agent-cli.md](docs/agent-cli.md)** (or run `sapium skill`).

## License

MIT
