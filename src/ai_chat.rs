use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use serde_json::Value;

use crate::logger;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    User,
    Assistant,
    System,
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
}

pub fn default_models() -> Vec<ModelOption> {
    vec![
        ModelOption {
            id: "gemini-4-neon-low".into(),
            label: "Gemini Neon (Low)".into(),
        },
        ModelOption {
            id: "gemini-4-neon-medium".into(),
            label: "Gemini Neon (Medium)".into(),
        },
        ModelOption {
            id: "gemini-4-neon-high".into(),
            label: "Gemini Neon (High)".into(),
        },
        ModelOption {
            id: "gemini-4-carbon-low".into(),
            label: "Gemini Carbon (Low)".into(),
        },
        ModelOption {
            id: "gemini-4-carbon-medium".into(),
            label: "Gemini Carbon (Medium)".into(),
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

pub fn build_agent_prompt(
    user_prompt: &str,
    buffer_coord: &str,
    file_path: Option<&str>,
    sapium_exe: &str,
) -> String {
    let path_line = file_path
        .map(|p| format!("Active file path: {p}\n"))
        .unwrap_or_default();

    format!(
        "You are assisting the user inside Sapium Text (a live GPU text editor).\n\
         Current buffer coordinate: {buffer_coord}\n\
         {path_line}\
         Live buffer CLI binary: \"{sapium_exe}\"\n\
         Run `\"{sapium_exe}\" skill` if you need the full CLI & JSON schema reference for reading/editing live buffers.\n\
         Do not run `buf save` unless the user explicitly asks to save to disk.\n\n\
         User request:\n{user_prompt}"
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
