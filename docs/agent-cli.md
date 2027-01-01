# Sapium Text — AI Agent CLI / SKILL Reference

This document is embedded directly in the `sapium-text` binary. Any local AI Agent can query it on demand without installing a global skill:

```bash
sapium skill
```

## Overview

Sapium Text exposes its live, in-memory editor buffers over a local Unix Domain Socket (`/tmp/sapium-text-$USER.sock` or `$TMPDIR/sapium-text-$USER.sock`).
Every write/replace/insert operation executes atomically inside the live editor (`EditorState::replace_ranges`), renders immediately via GPU, and is **100% undoable** by the user with `⌘Z`.

### Binary Path

Use whichever is available in `PATH`:
- `sapium` (recommended symlink to `/Applications/Sapium Text.app/Contents/MacOS/sapium-text`)
- `/Applications/Sapium Text.app/Contents/MacOS/sapium-text`
- `./dist/Sapium Text.app/Contents/MacOS/sapium-text` (local repo build)

---

## Buffer Coordinate Format

The UI displays buffer coordinates on each tab (`#1`, `#2`) and in the bottom status bar badge (click or press `⌘⇧C` to copy):

- **Cursor only**: `buf:<id> L<line>:C<col> (byte <offset>)`
  - Example: `buf:1 L12:C4 (byte 256)`
- **With selection**: `buf:<id> L<start_line>:C<start_col>-L<end_line>:C<end_col> (bytes <start>..<end>)`
  - Example: `buf:1 L12:C4-L18:C1 (bytes 256..410)`

Coordinate conventions:
- `id`: Stable `u64` tab buffer ID (`1`, `2`, ...). Omit `[id]` in CLI commands to target the **active** buffer.
- `line` and `col`: **1-based** (line 1 is the first line; col 1 is the first character of the line).
- `lines` ranges (`START:END`): **1-based, inclusive** on both ends, including the trailing newline of `END` if present.
- `bytes` ranges (`START:END`): **0-based UTF-8 byte offsets**, half-open `[START, END)`.

---

## Command Reference

All `buf` and `workspace` subcommands accept `--json` for structured machine-readable output and exit with code `0` on success or `1` on error.
By default, all `buf` commands target the **currently active Workspace** (the active top-bar workspace) and its open buffers.

### 0. Live Context Snapshot & Reference IDs (`sapium context` / `sapium ctx`)

```bash
sapium context [--json]
sapium ctx [--json]
```

Returns the complete live state of Sapium Text in one call: active workspace (`ws:N`), context-sensitive `active_dir` (the active Directory View's folder when a directory buffer is selected, otherwise `workspace_root`), active tab (`buf:N`), active feature (`text_editor`, `markdown_preview`, `calcit_viewer`, `cirru_preview`, `env_preview`, `dir_view`, `binary_view`), feature-specific details (active Directory View `filter (...)` query, query errors, selected item, visible `entry:1..N`, Calcit open panels & selected AST node, binary/Wasm/media info, `.env` key names without values), composer `ai`/`cmd` mode, all open tabs, and all tasks (`task:N`).

**Reference ID Conventions**:
- `ws:<N>` — Top-bar Workspace (`ws:1`, `ws:2`, ...)
- `buf:<id>` — Open tab/buffer/view (`buf:1`, `buf:2`; accepted by all `sapium buf` commands alongside `#id` or `id`)
- `buf:<id>#L<l>:C<c>` — Cursor/selection coordinate inside a text buffer
- `entry:<N>` — 1-based visible item in the active Directory View (`sapium dir open entry:1`)
- `def:<ns/name>` / `buf:<id>#def:<ns/name>@<path>` — Open definition & selected Cirru AST node in Calcit Viewer
- `env:<line>:<KEY>` — Safe `.env` key metadata (values are never exposed)
- `hex:0x<offset>` — Current Hex View offset in Binary Preview
- `task:<id>` — Shell or AI task in the right-hand Tasks rail

```bash
sapium workspace [--json]
```

Returns the active workspace name & root directory, the active buffer (including cursor position and `selection` range + `selection.text`), all open buffers in the active workspace, and the list of all top-bar workspaces.

### 0.5. Query Directories & Drive the Live Directory View (Structured Cirru Query Language)

Always write directory queries in **canonical single-line parenthesized `filter (...) (...)` syntax** (multi-line indented `filter` is also accepted and automatically canonicalized to single-line):

```bash
# Query files/folders using structured Cirru syntax (standalone or defaults to active workspace root)
sapium dir query [PATH] -q "filter (ext rs md) (between 2026-12-15 2026-12-31) (size > 1kb) (sort mtime desc) (limit 20)" [--json]

# Open/focus the live GUI Directory View and apply mode & structured Cirru query on screen
sapium dir view [PATH] [--mode recent|columns|tree|git] [--git-parent true|false] -q "filter (type video) (within 1d) (sort mtime desc)" [--dotfiles true|false] [--clear] [--json]

# Inspect the active open Directory View's current query, errors, and numbered entries (entry:1..N)
sapium dir status [--json]

# Open an entry from the active Directory View by reference ID (`entry:1`, `1`, `selected`) or relative path
sapium dir open entry:1 [--json]
```

**Structured Cirru Directory Query Clauses** (every clause inside `filter` is wrapped in parentheses `(...)`):
- Top-level wrapper: `filter (<clause1>) (<clause2>) ...`
- Combinators: `(all)`, `(and (<p1>) (<p2>))`, `(or (<p1>) (<p2>))`, `(not (<p>))`
- Entry & type: `(kind file|dir)`, `(ext rs md)`, `(type video|audio|image|wasm|binary|archive|code|text|pdf|rust|markdown|cirru|env|...)`
- Name & path: `(name <substr_or_glob>...)`, `(path <substr_or_glob>...)`, `(prefix <s>)`, `(suffix <s>)`, `(depth <= 2)`
- Size: `(size > 10kb)` or `(size 1kb 5mb)` (units: `b`, `kb`, `mb`, `gb`)
- Date & time:
  - `(within 24h)` / `(within 7d)` / `(older 30d)` (units: `s`, `m`, `h`, `d`, `w`, `mo`, `y`)
  - `(on today)` / `(on yesterday)` / `(on 2026-12-31)` (full local calendar day)
  - `(after 2026-12-15)` / `(before 2026-12-31)`
  - `(between 2026-12-01 today)` (date-only end bounds are inclusive to `23:59:59` local time)
- Directives: `(sort mtime desc)` (also accepts `(sort by time desc)`), `(limit 20)`, `(dotfiles true)`.

### 0.6. Delegated Command Tasks (`sapium task ...`)

AI tasks (or scripts) can delegate shell commands, dev servers, and builds to Sapium Text so their status cards and live-streaming `.md` log buffers remain visible to the user, and can be inspected, stopped, or restarted by task ID (`1`, `#1`, or `task:1`):

```bash
# Start a command task in Sapium Text (returns immediately; optionally open its live log buffer)
sapium task run "npm run dev" [--cwd /path/to/dir] [--open-buffer] [--json]

# List all tasks in the active workspace (IDs, status, PID, open buffer ID)
sapium task list [--json]

# Read stdout/stderr logs of a task (raw text by default, or --json)
sapium task logs 1 [--tail 50] [--json]

# Restart a command task in place (kills old process group, keeps task ID & open log buffer)
sapium task restart 1 [--open-buffer] [--json]

# Stop a running task (terminates its entire Unix process group)
sapium task stop 1 [--json]

# Open/focus a task's live-synced .md log buffer in the center pane
sapium task open 1 [--json]

# Remove a task card (stops it first if running)
sapium task remove 1 [--json]
```

### 1. List Open Buffers (Active Workspace)

```bash
sapium buf list [--json]
```

Returns all open tabs in the active workspace with `id`, `active`, `title`, `path`, `dirty`, `lines`, `chars`, `bytes`, `cursor`, and `selection`.

### 2. Inspect a Buffer

```bash
sapium buf info [id] [--json]
```

Returns full `BufferMeta` for `id` (or the active buffer when `id` is omitted), including `selection.text`.

### 3. Read Buffer Content

```bash
sapium buf read [id] [--lines START:END] [--selection] [--json]
```

- Without `--json`: prints raw text directly to stdout (no extra trailing newline added).
- `--lines START:END`: reads 1-based inclusive lines `START` through `END`.
- `--selection`: reads only the currently selected text.
- **`.env` Secret Protection**: Buffers matching `.env`, `.env.*`, or `*.env` are marked `protected: true`. Attempting to read them via `buf read` returns `[PROTECTED: .env — secret values are hidden and cannot be read via CLI or AI]`, and `selection.text` in `buf info` / `buf list` / `workspace` is redacted to the same marker.
- **Binary Files**: Binary buffers open in read-only preview mode (Video/Audio system playback, Wasm inspector, Image preview, or Hex View); `buf read` returns `[BINARY FILE — preview only; cannot read as UTF-8 text]` and write/replace/insert/save requests are rejected.

### 4. Replace a Range or Selection (Preferred for Edits)

```bash
sapium buf replace [id] (--lines START:END | --bytes START:END | --selection) (--text <STR> | --stdin) [--json]
```

Examples:
```bash
# Replace lines 10 through 15 from stdin
sapium buf replace 1 --lines 10:15 --stdin <<'EOF'
## Updated Section

Rewritten content here.
EOF

# Replace the user's current selection
printf '%s' "$RESULT" | sapium buf replace 1 --selection --stdin

# Replace exact UTF-8 byte span
sapium buf replace 1 --bytes 256:410 --text "replacement"
```

### 5. Insert Text

```bash
sapium buf insert [id] [--at-cursor | --line N | --append] (--text <STR> | --stdin) [--json]
```

- `--at-cursor` (default): inserts at the current cursor offset.
- `--line N`: inserts at the start of 1-based line `N` (appends to EOF if `N` exceeds line count).
- `--append`: appends to the end of the buffer.

### 6. Overwrite Entire Buffer

```bash
sapium buf write [id] (--text <STR> | --stdin) [--json]
```

Replaces the entire buffer content as a single undoable edit.

### 7. Save / Focus / Close

```bash
sapium buf save [id] [--json]    # Write buffer to its associated file on disk
sapium buf focus <id> [--json]   # Switch active tab & bring window to front
sapium buf close [id] [--json]   # Close tab (also unblocks any `--wait` caller)
```

### 8. Open Files & `--wait` Mode

```bash
sapium [--wait] <file1> [file2 ...]
```

- Opens files in the running instance (or launches a new instance if none is running).
- With `--wait` (`-w`), blocks until the opened tab(s) are closed.

---

## JSON Response Schema

Every `--json` call returns an `IpcResponse`:

```json
{
  "status": "ok",
  "text": "optional string returned by `buf read`",
  "message": "optional message returned by `buf close`",
  "buffer": {
    "id": 1,
    "active": true,
    "title": "welcome.md",
    "path": "/abs/path/to/welcome.md",
    "dirty": true,
    "lines": 26,
    "chars": 812,
    "bytes": 840,
    "cursor": {
      "line": 12,
      "col": 4,
      "offset": 256
    },
    "selection": {
      "start_offset": 256,
      "end_offset": 280,
      "start_line": 12,
      "start_col": 4,
      "end_line": 12,
      "end_col": 28,
      "text": "selected text snippet"
    }
  }
}
```

For `sapium buf list --json`, `buffers` is an array of `BufferMeta` objects.
On error:

```json
{
  "status": "error",
  "message": "Buffer Some(99) not found"
}
```

---

## Best Practices for AI Agents

1. **Always inspect before editing**: Call `sapium buf list --json` or `sapium buf info [id] --json` first to verify the buffer ID, line count, and current selection.
2. **Prefer surgical edits**: Use `buf replace --selection`, `buf replace --lines START:END`, or `buf insert` rather than overwriting the whole buffer with `buf write`.
3. **Pass multi-line or special text via `--stdin`**: Avoid shell escaping issues by piping or using `<<'EOF'` with `--stdin`.
4. **Preserve trailing newlines**: When using `--lines START:END`, the replaced range includes the trailing `\n` of line `END` (unless `END` is the last line without a trailing newline). Include a trailing `\n` in your replacement text to avoid merging lines.
5. **Do not auto-save unless asked**: Leaving the buffer dirty lets the user review the diff visually in Sapium Text and press `⌘Z` to undo or `⌘S` to save.

---

## Drop-in Prompt Snippet for Local AI Agents

You can paste the following into your local AI Agent's instructions (e.g. `AGENTS.md` / system prompt):

```markdown
When the user references a Sapium Text buffer coordinate like `buf:1 L12:C4` or asks to edit their open editor buffer, use the `sapium` CLI:
- Inspect buffers: `sapium buf list --json` / `sapium buf info [id] --json`
- Read text: `sapium buf read [id] [--lines START:END | --selection]`
- Edit text (atomic & Cmd+Z undoable): `sapium buf replace [id] (--lines START:END | --bytes START:END | --selection) --stdin` or `sapium buf insert [id] [--at-cursor | --line N | --append] --stdin`
Always pass multi-line text via `--stdin`, read before editing, and do not run `sapium buf save` unless explicitly requested.
```
