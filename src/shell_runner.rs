use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use crate::logger;

pub enum ShellEvent {
    Output(String),
    Done(i32),
}

pub struct RunningShell {
    pub rx: mpsc::Receiver<ShellEvent>,
    child: Arc<Mutex<Option<Child>>>,
    pid: Arc<AtomicU32>,
}

impl RunningShell {
    pub fn pid(&self) -> Option<u32> {
        let p = self.pid.load(Ordering::SeqCst);
        (p > 0).then_some(p)
    }

    pub fn cancel(&self) {
        let pgid = self.pid.swap(0, Ordering::SeqCst);
        if pgid > 0 {
            let pg = format!("-{pgid}");
            let _ = Command::new("/bin/kill").args(["-TERM", &pg]).status();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(180));
                let _ = Command::new("/bin/kill").args(["-KILL", &pg]).status();
            });
        }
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
    let pid_slot = Arc::new(AtomicU32::new(0));
    let pid_for_thread = pid_slot.clone();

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
            .stderr(Stdio::piped())
            .process_group(0);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                logger::error("shell", format!("Spawn failed: {err}"));
                let _ = tx.send(ShellEvent::Output(format!("Failed to run command: {err}\n")));
                let _ = tx.send(ShellEvent::Done(1));
                return;
            }
        };

        pid_for_thread.store(child.id(), Ordering::SeqCst);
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
        pid_for_thread.store(0, Ordering::SeqCst);

        logger::info("shell", format!("Command finished with exit_code={code}"));
        let _ = tx.send(ShellEvent::Done(code));
    });

    RunningShell {
        rx,
        child: child_slot,
        pid: pid_slot,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawns_in_own_process_group_and_cancels_cleanly() {
        let dir = std::env::temp_dir();
        let running = spawn_shell_command("echo boot-ok && sleep 10".into(), dir);
        let mut saw_boot = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if let Ok(ShellEvent::Output(chunk)) =
                running.rx.recv_timeout(Duration::from_millis(100))
                && chunk.contains("boot-ok")
            {
                saw_boot = true;
                break;
            }
        }
        assert!(saw_boot, "expected initial stdout chunk");
        assert!(running.pid().is_some(), "expected tracked process group pid");
        running.cancel();
        let mut finished = false;
        let stop_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < stop_deadline {
            if let Ok(ShellEvent::Done(_)) = running.rx.recv_timeout(Duration::from_millis(100)) {
                finished = true;
                break;
            }
        }
        assert!(finished, "expected shell task to terminate promptly on cancel");
    }
}
