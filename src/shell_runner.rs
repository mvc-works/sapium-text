use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use crate::logger;

pub enum ShellEvent {
    Output(String),
    Done(i32),
}

pub struct RunningShell {
    pub rx: mpsc::Receiver<ShellEvent>,
    child: Arc<Mutex<Option<Child>>>,
}

impl RunningShell {
    pub fn cancel(&self) {
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.as_mut()
        {
            let _ = child.kill();
        }
    }
}

impl Drop for RunningShell {
    fn drop(&mut self) {
        self.cancel();
    }
}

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

/// Run a shell command via `/bin/zsh -c` in `cwd`, streaming stdout + stderr back.
pub fn spawn_shell_command(command: String, cwd: PathBuf) -> RunningShell {
    let (tx, rx) = mpsc::channel::<ShellEvent>();
    let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let child_for_thread = child_slot.clone();

    thread::spawn(move || {
        logger::info(
            "shell",
            format!("Running command `{command}` in {}", cwd.display()),
        );
        let mut cmd = Command::new("/bin/zsh");
        cmd.arg("-c")
            .arg(&command)
            .current_dir(&cwd)
            .env("PATH", augmented_path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                logger::error("shell", format!("Spawn failed: {err}"));
                let _ = tx.send(ShellEvent::Output(format!("Failed to run command: {err}\n")));
                let _ = tx.send(ShellEvent::Done(1));
                return;
            }
        };

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        if let Ok(mut guard) = child_for_thread.lock() {
            *guard = Some(child);
        }

        let tx_err = tx.clone();
        let err_thread = thread::spawn(move || {
            if let Some(pipe) = stderr {
                stream_pipe(pipe, tx_err);
            }
        });

        if let Some(pipe) = stdout {
            stream_pipe(pipe, tx.clone());
        }
        let _ = err_thread.join();

        let code = if let Ok(mut guard) = child_for_thread.lock()
            && let Some(mut c) = guard.take()
        {
            c.wait().ok().and_then(|s| s.code()).unwrap_or(1)
        } else {
            1
        };

        logger::info("shell", format!("Command finished with exit_code={code}"));
        let _ = tx.send(ShellEvent::Done(code));
    });

    RunningShell {
        rx,
        child: child_slot,
    }
}

fn stream_pipe(mut pipe: impl Read, tx: mpsc::Sender<ShellEvent>) {
    let mut buf = [0u8; 1024];
    let mut pending = Vec::new();
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                pending.extend_from_slice(&buf[..n]);
                match std::str::from_utf8(&pending) {
                    Ok(s) => {
                        if !s.is_empty() {
                            let _ = tx.send(ShellEvent::Output(s.to_string()));
                        }
                        pending.clear();
                    }
                    Err(e) => {
                        let valid = e.valid_up_to();
                        if valid > 0 {
                            if let Ok(s) = std::str::from_utf8(&pending[..valid]) {
                                let _ = tx.send(ShellEvent::Output(s.to_string()));
                            }
                            pending.drain(..valid);
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }
    if !pending.is_empty() {
        let _ = tx.send(ShellEvent::Output(
            String::from_utf8_lossy(&pending).into_owned(),
        ));
    }
}
