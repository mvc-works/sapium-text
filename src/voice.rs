use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use serde_json::Value;

use crate::logger;

#[derive(Debug, Clone)]
pub enum VoiceEvent {
    Ready,
    Partial(String),
    Final(String),
    Error(String),
    Done,
}

pub struct RunningVoice {
    pub rx: mpsc::Receiver<VoiceEvent>,
    child: Arc<Mutex<Option<Child>>>,
}

impl RunningVoice {
    pub fn stop(&self) {
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut child) = guard.take()
        {
            // Dropping stdin signals sapium-dictate to flush final text and exit cleanly.
            drop(child.stdin.take());
            thread::spawn(move || {
                thread::sleep(std::time::Duration::from_millis(500));
                let _ = child.kill();
                let _ = child.wait();
            });
        }
    }
}

fn find_dictate_helper() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let bundled = dir.join("sapium-dictate");
        if bundled.is_file() {
            return Some(bundled);
        }
    }
    None
}

pub fn spawn_voice_dictation(locale: &str) -> RunningVoice {
    let (tx, rx) = mpsc::channel();
    let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let child_slot_bg = child_slot.clone();
    let locale = locale.to_string();

    thread::spawn(move || {
        let Some(helper_path) = find_dictate_helper() else {
            let _ = tx.send(VoiceEvent::Error(
                "sapium-dictate helper not found (run ./scripts/package-macos.sh)".into(),
            ));
            let _ = tx.send(VoiceEvent::Done);
            return;
        };

        logger::info(
            "voice",
            format!("spawning {} locale={locale}", helper_path.display()),
        );

        let spawned = Command::new(&helper_path)
            .arg(&locale)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();

        let mut child = match spawned {
            Ok(c) => c,
            Err(err) => {
                logger::error("voice", format!("failed to spawn sapium-dictate: {err}"));
                let _ = tx.send(VoiceEvent::Error(format!(
                    "Failed to start voice dictation: {err}"
                )));
                let _ = tx.send(VoiceEvent::Done);
                return;
            }
        };

        let stdout = child.stdout.take();
        if let Ok(mut guard) = child_slot_bg.lock() {
            *guard = Some(child);
        }

        if let Some(stdout) = stdout {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                    let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
                    match kind {
                        "ready" => {
                            let _ = tx.send(VoiceEvent::Ready);
                        }
                        "partial" => {
                            if let Some(text) = v.get("text").and_then(Value::as_str) {
                                let _ = tx.send(VoiceEvent::Partial(text.to_string()));
                            }
                        }
                        "final" => {
                            if let Some(text) = v.get("text").and_then(Value::as_str) {
                                let _ = tx.send(VoiceEvent::Final(text.to_string()));
                            }
                        }
                        "error" => {
                            let msg = v
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("Voice recognition error");
                            logger::warn("voice", format!("dictation error: {msg}"));
                            let _ = tx.send(VoiceEvent::Error(msg.to_string()));
                        }
                        _ => {}
                    }
                }
            }
        }

        if let Ok(mut guard) = child_slot_bg.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.wait();
        }
        let _ = tx.send(VoiceEvent::Done);
    });

    RunningVoice {
        rx,
        child: child_slot,
    }
}
