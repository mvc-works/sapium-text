use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use serde_json::Value;

use crate::logger;

#[derive(Debug, Clone)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ModelEffort {
    Low,
    Medium,
    High,
    XHigh,
}

impl ModelEffort {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Med",
            Self::High => "High",
            Self::XHigh => "XHigh",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelGroup {
    pub base_label: String,
    pub variants: Vec<(Option<ModelEffort>, String)>,
}

impl ModelGroup {
    pub fn available_efforts(&self) -> Vec<ModelEffort> {
        let mut out: Vec<ModelEffort> = self
            .variants
            .iter()
            .filter_map(|(e, _)| *e)
            .collect();
        out.sort();
        out.dedup();
        out
    }

    pub fn resolve_id(&self, preferred: ModelEffort) -> String {
        if let Some((_, id)) = self.variants.iter().find(|(e, _)| *e == Some(preferred)) {
            return id.clone();
        }
        if let Some((_, id)) = self
            .variants
            .iter()
            .find(|(e, _)| *e == Some(ModelEffort::Medium))
        {
            return id.clone();
        }
        self.variants
            .first()
            .map(|(_, id)| id.clone())
            .unwrap_or_default()
    }
}

fn parse_effort_suffix(id: &str, label: &str) -> (String, Option<ModelEffort>) {
    let effort = if id.ends_with("-xhigh") {
        Some(ModelEffort::XHigh)
    } else if id.ends_with("-high") {
        Some(ModelEffort::High)
    } else if id.ends_with("-medium") {
        Some(ModelEffort::Medium)
    } else if id.ends_with("-low") {
        Some(ModelEffort::Low)
    } else {
        None
    };

    let base_label = match effort {
        Some(ModelEffort::XHigh) => label.strip_suffix(" (XHigh)").unwrap_or(label),
        Some(ModelEffort::High) => label.strip_suffix(" (High)").unwrap_or(label),
        Some(ModelEffort::Medium) => label.strip_suffix(" (Medium)").unwrap_or(label),
        Some(ModelEffort::Low) => label.strip_suffix(" (Low)").unwrap_or(label),
        None => label,
    };

    (base_label.trim().to_string(), effort)
}

pub fn group_models(models: &[ModelOption]) -> Vec<ModelGroup> {
    let mut groups: Vec<ModelGroup> = Vec::new();
    for m in models {
        let (base_label, effort) = parse_effort_suffix(&m.id, &m.label);
        if let Some(existing) = groups.iter_mut().find(|g| g.base_label == base_label) {
            if !existing.variants.iter().any(|(_, id)| id == &m.id) {
                existing.variants.push((effort, m.id.clone()));
            }
        } else {
            groups.push(ModelGroup {
                base_label,
                variants: vec![(effort, m.id.clone())],
            });
        }
    }
    groups
}

pub fn default_models() -> Vec<ModelOption> {
    vec![
        ModelOption {
            id: "gemini-helium-medium".into(),
            label: "Gemini Helium (Medium)".into(),
        },
        ModelOption {
            id: "gemini-helium-low".into(),
            label: "Gemini Helium (Low)".into(),
        },
        ModelOption {
            id: "gemini-helium-high".into(),
            label: "Gemini Helium (High)".into(),
        },
        ModelOption {
            id: "gemini-helium-xhigh".into(),
            label: "Gemini Helium (XHigh)".into(),
        },
        ModelOption {
            id: "gemini-4-neon-medium".into(),
            label: "Gemini Neon (Medium)".into(),
        },
        ModelOption {
            id: "gemini-4-neon-low".into(),
            label: "Gemini Neon (Low)".into(),
        },
        ModelOption {
            id: "gemini-4-neon-high".into(),
            label: "Gemini Neon (High)".into(),
        },
        ModelOption {
            id: "gemini-4-carbon-medium".into(),
            label: "Gemini Carbon (Medium)".into(),
        },
        ModelOption {
            id: "gemini-4-carbon-low".into(),
            label: "Gemini Carbon (Low)".into(),
        },
        ModelOption {
            id: "gemini-4-carbon-high".into(),
            label: "Gemini Carbon (High)".into(),
        },
        ModelOption {
            id: "claude-sonnet-5-5-medium".into(),
            label: "Claude Sonnet 5.5 (Medium)".into(),
        },
        ModelOption {
            id: "claude-opus-5-5-medium".into(),
            label: "Claude Opus 5.5 (Medium)".into(),
        },
    ]
}

pub enum ChatEvent {
    ConversationId(String),
    Status(String),
    Chunk(String),
    Error(String),
    Done(i32),
}

pub struct RunningChat {
    pub rx: mpsc::Receiver<ChatEvent>,
    child: Arc<Mutex<Option<Child>>>,
}

impl RunningChat {
    pub fn cancel(&self) {
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.as_mut()
        {
            let _ = child.kill();
        }
    }
}

impl Drop for RunningChat {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Locate the `agy` CLI binary, handling macOS `.app` launches where `PATH` is minimal.
pub fn resolve_agy_binary() -> PathBuf {
    if let Ok(custom) = std::env::var("SAPIUM_AGY_BIN")
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }

    let mut candidates = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(PathBuf::from(&home).join(".local/bin/agy"));
        candidates.push(PathBuf::from(&home).join("bin/agy"));
    }
    candidates.push(PathBuf::from("/opt/homebrew/bin/agy"));
    candidates.push(PathBuf::from("/usr/local/bin/agy"));

    for path in candidates {
        if path.exists() {
            return path;
        }
    }
    PathBuf::from("agy")
}

/// Build an augmented PATH so tools invoked by `agy` (and `agy` itself) work even when
/// Sapium Text is launched as a macOS `.app` bundle.
fn augmented_path() -> String {
    let existing = std::env::var("PATH").unwrap_or_default();
    let mut parts: Vec<String> = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        parts.push(format!("{home}/.local/bin"));
        parts.push(format!("{home}/.cargo/bin"));
    }
    parts.push("/opt/homebrew/bin".into());
    parts.push("/usr/local/bin".into());
    if !existing.is_empty() {
        parts.push(existing);
    }
    parts.join(":")
}

/// Fetch live model list from `agy models` on a background thread.
pub fn fetch_agy_models_async() -> mpsc::Receiver<Vec<ModelOption>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let agy_bin = resolve_agy_binary();
        let Ok(output) = Command::new(&agy_bin)
            .arg("models")
            .env("PATH", augmented_path())
            .stdin(Stdio::null())
            .output()
        else {
            return;
        };
        if !output.status.success() {
            return;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let models = parse_models_output(&stdout);
        if !models.is_empty() {
            let _ = tx.send(models);
        }
    });
    rx
}

fn parse_models_output(stdout: &str) -> Vec<ModelOption> {
    let mut models = Vec::new();
    for raw_line in stdout.lines() {
        // Strip carriage-return spinner frames if present on the first line.
        let line = raw_line.rsplit('\r').next().unwrap_or(raw_line).trim();
        if line.is_empty()
            || line.starts_with("Fetching")
            || line.starts_with("warning:")
            || line.starts_with("ERROR:")
        {
            continue;
        }
        // Format: "<model-id>   <Display Name>"
        let mut parts = line.splitn(2, char::is_whitespace);
        let Some(id) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        // Skip non-model lines (model IDs contain hyphens and only ASCII alnum/dash/dot).
        if !id.contains('-')
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_')
        {
            continue;
        }
        let label = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        models.push(ModelOption {
            id: id.to_string(),
            label: label.to_string(),
        });
    }
    models
}

pub struct AgentContext {
    pub workspace_ref: String,
    pub workspace_name: String,
    pub workspace_root: String,
    pub active_dir: String,
    pub active_feature_summary: String,
    pub buffer_coord: String,
    pub active_title: String,
    pub active_file_path: Option<String>,
    pub active_protected: bool,
    pub selected_text: Option<String>,
    pub open_buffers: Vec<String>,
    pub active_tasks: Vec<String>,
    pub sapium_exe: String,
}

pub fn build_agent_prompt(user_prompt: &str, ctx: &AgentContext) -> String {
    let path_line = ctx
        .active_file_path
        .as_deref()
        .map(|p| format!("Active file path: {p}\n"))
        .unwrap_or_default();

    let protected_line = if ctx.active_protected {
        format!("{}\n", crate::env_view::ENV_PROTECTED_MARKER)
    } else {
        String::new()
    };

    let selection_block = if ctx.active_protected {
        String::new()
    } else {
        match ctx.selected_text.as_deref() {
            Some(sel) if !sel.is_empty() => {
                const MAX_INLINE: usize = 2000;
                if sel.len() <= MAX_INLINE {
                    format!("Active selection text:\n```\n{sel}\n```\n")
                } else {
                    let preview: String = sel.chars().take(1200).collect();
                    format!(
                        "Active selection text (truncated; run `\"{}\" buf read --selection` for full text):\n```\n{preview}\n...\n```\n",
                        ctx.sapium_exe
                    )
                }
            }
            _ => String::new(),
        }
    };

    let open_list = if ctx.open_buffers.is_empty() {
        String::new()
    } else {
        format!(
            "Open buffers in active workspace:\n{}\n",
            ctx.open_buffers.join("\n")
        )
    };

    let tasks_list = if ctx.active_tasks.is_empty() {
        String::new()
    } else {
        format!(
            "Active tasks in this workspace:\n{}\n",
            ctx.active_tasks.join("\n")
        )
    };

    format!(
        "You are assisting the user inside Sapium Text (a live GPU text editor).\n\
         Active workspace: {} {} ({})\n\
         Active directory: {}\n\
         {}\n\
         Active tab: {} — {}\n\
         {path_line}\
         {protected_line}\
         {selection_block}\
         {open_list}\
         {tasks_list}\
         Live CLI binary: \"{}\"\n\
         Scope rule: By default, operate strictly within this active workspace and its active view/buffer (or open buffers listed above when the user names a file). Do not touch other workspaces unless explicitly requested.\n\
         Context awareness: Run `\"{}\" context [--json]` (alias `ctx`) anytime to inspect the live active feature state and reference IDs (`ws:N`, `buf:N`, `entry:N`, `def:...`, `env:LINE:KEY`, `task:N`).\n\
         Directory queries: ALWAYS use single-line structured parenthesized Cirru starting with `filter`, e.g. `\"{}\" dir view --mode recent -q \"filter (type video) (within 1d) (sort mtime desc)\"` or `\"{}\" dir query -q \"filter (ext rs md) (within 7d)\"`. To open an item from the active Directory View by reference ID, run `\"{}\" dir open entry:1`.\n\
         Delegated tasks: When the user asks to start, observe, restart, or stop a command/server/build so its logs stay visible in Sapium Text, use `\"{}\" task run \"<cmd>\" [--open-buffer]`, `\"{}\" task list`, `\"{}\" task logs <id> [--tail N]`, `\"{}\" task restart <id>`, or `\"{}\" task stop <id>`.\n\
         Buffer commands (accept `1` or `buf:1`): `\"{}\" buf read [buf:N] [--selection|--lines S:E]`, `\"{}\" buf replace [buf:N] [--selection|--lines S:E]`, `\"{}\" skill`.\n\
         Do not run `buf save` unless the user explicitly asks to save to disk.\n\n\
         User request:\n{user_prompt}",
        ctx.workspace_ref,
        ctx.workspace_name,
        ctx.workspace_root,
        ctx.active_dir,
        ctx.active_feature_summary,
        ctx.active_title,
        ctx.buffer_coord,
        ctx.sapium_exe,
        ctx.sapium_exe,
        ctx.sapium_exe,
        ctx.sapium_exe,
        ctx.sapium_exe,
        ctx.sapium_exe,
        ctx.sapium_exe,
        ctx.sapium_exe,
        ctx.sapium_exe,
        ctx.sapium_exe,
        ctx.sapium_exe,
        ctx.sapium_exe,
        ctx.sapium_exe,
    )
}

/// Spawn `agy -p <prompt> --output-format stream-json --dangerously-skip-permissions`
/// and stream parsed NDJSON events back to the UI.
pub fn spawn_agy_turn(
    full_prompt: String,
    model_id: Option<String>,
    conversation_id: Option<String>,
    cwd: Option<PathBuf>,
) -> RunningChat {
    let (tx, rx) = mpsc::channel::<ChatEvent>();
    let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let child_for_thread = child_slot.clone();

    thread::spawn(move || {
        let agy_bin = resolve_agy_binary();
        logger::info(
            "ai_chat",
            format!(
                "Spawning agy: bin={} model={:?} conv={:?} cwd={:?}",
                agy_bin.display(),
                model_id,
                conversation_id,
                cwd
            ),
        );
        let mut cmd = Command::new(&agy_bin);
        cmd.arg("-p")
            .arg(&full_prompt)
            .arg("--output-format")
            .arg("stream-json")
            .arg("--dangerously-skip-permissions")
            .env("PATH", augmented_path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        if let Some(model) = model_id
            && !model.trim().is_empty()
        {
            cmd.arg("--model").arg(model);
        }
        if let Some(conv_id) = conversation_id
            && !conv_id.trim().is_empty()
        {
            cmd.arg("--conversation").arg(conv_id);
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }

        let _ = tx.send(ChatEvent::Status("Starting agy...".into()));

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                logger::error(
                    "ai_chat",
                    format!("Failed to spawn `{}`: {err}", agy_bin.display()),
                );
                let _ = tx.send(ChatEvent::Error(format!(
                    "Failed to launch `{}`: {err}\n(Set SAPIUM_AGY_BIN if agy is installed elsewhere.)",
                    agy_bin.display()
                )));
                let _ = tx.send(ChatEvent::Done(1));
                return;
            }
        };

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        if let Ok(mut guard) = child_for_thread.lock() {
            *guard = Some(child);
        }

        let stderr_handle = thread::spawn(move || {
            let mut err_buf = String::new();
            if let Some(mut err_pipe) = stderr {
                let _ = err_pipe.read_to_string(&mut err_buf);
            }
            err_buf
        });

        let mut streamed_any_text = false;

        if let Some(out_pipe) = stdout {
            let reader = BufReader::new(out_pipe);
            for line_res in reader.lines() {
                let Ok(line) = line_res else {
                    break;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    // Non-JSON diagnostic line (ignore warnings like mode fallback)
                    if trimmed.starts_with("error:") || trimmed.starts_with("Failed") {
                        let _ = tx.send(ChatEvent::Error(trimmed.to_string()));
                    }
                    continue;
                };

                let event = val.get("event").and_then(Value::as_str).unwrap_or("");
                match event {
                    "init" => {
                        if let Some(cid) = val.get("conversation_id").and_then(Value::as_str) {
                            let _ = tx.send(ChatEvent::ConversationId(cid.to_string()));
                        }
                        let _ = tx.send(ChatEvent::Status("Thinking...".into()));
                    }
                    "step_update" => {
                        if let Some(su) = val.get("step_update") {
                            let step_type = su
                                .get("step_type")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let state = su.get("state").and_then(Value::as_str).unwrap_or("");

                            if let Some(delta) = su.get("text_delta").and_then(Value::as_str)
                                && !delta.is_empty()
                            {
                                streamed_any_text = true;
                                let _ = tx.send(ChatEvent::Chunk(delta.to_string()));
                            } else if state == "ACTIVE" && !step_type.is_empty() {
                                let label = match step_type {
                                    "run_command" => "Running buffer CLI...",
                                    "agent_response" => "Writing response...",
                                    "planner_response" | "thinking" => "Thinking...",
                                    other => other,
                                };
                                let _ = tx.send(ChatEvent::Status(label.to_string()));
                            }
                        }
                    }
                    "result" => {
                        if let Some(res) = val.get("result") {
                            if let Some(cid) = res.get("conversation_id").and_then(Value::as_str) {
                                let _ = tx.send(ChatEvent::ConversationId(cid.to_string()));
                            }
                            let status = res.get("status").and_then(Value::as_str).unwrap_or("");
                            if status != "SUCCESS" {
                                let msg = res
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("agy turn failed");
                                let _ = tx.send(ChatEvent::Error(msg.to_string()));
                            } else if !streamed_any_text
                                && let Some(resp) = res.get("response").and_then(Value::as_str)
                                && !resp.is_empty()
                            {
                                let _ = tx.send(ChatEvent::Chunk(resp.to_string()));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let exit_code = if let Ok(mut guard) = child_for_thread.lock()
            && let Some(mut c) = guard.take()
        {
            c.wait().ok().and_then(|s| s.code()).unwrap_or(1)
        } else {
            1
        };

        let stderr_text = stderr_handle.join().unwrap_or_default();
        if !stderr_text.trim().is_empty() {
            logger::warn("ai_chat", format!("agy stderr: {}", stderr_text.trim()));
        }
        logger::info("ai_chat", format!("agy finished with exit_code={exit_code}"));
        if exit_code != 0 && !stderr_text.trim().is_empty() {
            let _ = tx.send(ChatEvent::Error(stderr_text.trim().to_string()));
        }

        let _ = tx.send(ChatEvent::Done(exit_code));
    });

    RunningChat {
        rx,
        child: child_slot,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_models_output_with_spinner() {
        let raw = "\r⠋ Fetching available models...\rgemini-4-neon-low             Gemini Neon (Low)\nclaude-sonnet-5-5-medium      Claude Sonnet 5.5 (Medium)\n";
        let models = parse_models_output(raw);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gemini-4-neon-low");
        assert_eq!(models[0].label, "Gemini Neon (Low)");
        assert_eq!(models[1].id, "claude-sonnet-5-5-medium");
    }
}
