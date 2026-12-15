use anyhow::{Context, Result};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// `CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS`
pub const HIDDEN_BELOW_NORMAL_FLAGS: u32 = 0x0800_0000 | 0x0000_4000;

/// Configuration for spawning a line-delimited JSON worker subprocess.
pub struct ProcessConfig {
    pub creation_flags: u32,
    pub max_line_bytes: Option<u64>,
    pub bounded_queue: bool,
    pub stderr: Stdio,
}

impl Default for ProcessConfig {
    fn default() -> Self {
        Self {
            creation_flags: HIDDEN_BELOW_NORMAL_FLAGS,
            max_line_bytes: None,
            bounded_queue: false,
            stderr: Stdio::null(),
        }
    }
}

/// Manages a long-lived worker subprocess communicating via UTF-8 JSON lines
/// over stdin/stdout, guaranteeing process termination and wait on `Drop`.
pub struct JsonLineProcess {
    child: Child,
    replies: mpsc::Receiver<String>,
}

impl JsonLineProcess {
    pub fn spawn(mut cmd: Command, cfg: ProcessConfig) -> Result<Self> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(cfg.stderr)
            .creation_flags(cfg.creation_flags)
            .spawn()?;

        let stdout = child.stdout.take().context("子进程标准输出管道不可用")?;

        let replies = if cfg.bounded_queue {
            let (tx, rx) = mpsc::sync_channel(1);
            spawn_stdout_reader(stdout, cfg.max_line_bytes, move |line| {
                tx.send(line).is_ok()
            });
            rx
        } else {
            let (tx, rx) = mpsc::channel();
            spawn_stdout_reader(stdout, cfg.max_line_bytes, move |line| {
                tx.send(line).is_ok()
            });
            rx
        };

        Ok(Self { child, replies })
    }

    pub fn send_line(&mut self, line: &str) -> Result<()> {
        let stdin = self
            .child
            .stdin
            .as_mut()
            .context("子进程标准输入管道已关闭")?;
        writeln!(stdin, "{line}")?;
        stdin.flush()?;
        Ok(())
    }

    pub fn recv_line(&self, timeout: Duration, timeout_msg: &str) -> Result<String> {
        match self.replies.recv_timeout(timeout) {
            Ok(line) => Ok(line),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(anyhow::anyhow!("{timeout_msg}")),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(anyhow::anyhow!("插件进程异常退出")),
        }
    }

    pub fn request_line(
        &mut self,
        payload: &str,
        timeout: Duration,
        timeout_msg: &str,
    ) -> Result<String> {
        self.send_line(payload)?;
        self.recv_line(timeout, timeout_msg)
    }
}

fn spawn_stdout_reader(
    stdout: std::process::ChildStdout,
    max_line_bytes: Option<u64>,
    emit: impl Fn(String) -> bool + Send + 'static,
) {
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        match max_line_bytes {
            Some(limit) => loop {
                let mut line = String::new();
                let Ok(n) = reader.by_ref().take(limit).read_line(&mut line) else {
                    break;
                };
                if n == 0 || !line.ends_with('\n') {
                    break;
                }
                if !emit(line) {
                    break;
                }
            },
            None => {
                for line in reader.lines().map_while(Result::ok) {
                    if !emit(line) {
                        break;
                    }
                }
            }
        }
    });
}

impl Drop for JsonLineProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subprocess_abnormal_exit_is_detected_and_drop_reclaims_child() {
        // 1. Immediate abnormal exit reports explicit worker exit error (not timeout).
        let mut crash_cmd = Command::new("cmd.exe");
        crash_cmd.args(["/C", "exit", "1"]);
        let proc = JsonLineProcess::spawn(crash_cmd, ProcessConfig::default()).unwrap();
        let err = proc
            .recv_line(Duration::from_secs(3), "timed out")
            .unwrap_err();
        assert!(
            err.to_string().contains("异常退出"),
            "unexpected error: {err}"
        );

        // 2. Request/reply round-trip works over JSON line pipe.
        let mut echo_cmd = Command::new("cmd.exe");
        echo_cmd.args(["/C", "echo", "ready-ok"]);
        let proc = JsonLineProcess::spawn(echo_cmd, ProcessConfig::default()).unwrap();
        let line = proc.recv_line(Duration::from_secs(3), "timed out").unwrap();
        assert_eq!(line.trim(), "ready-ok");

        // 3. Long-running child is forcefully terminated and reaped on Drop.
        let mut sleep_cmd = Command::new("cmd.exe");
        sleep_cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"]);
        let mut proc = JsonLineProcess::spawn(sleep_cmd, ProcessConfig::default()).unwrap();
        let pid = proc.child.id();
        assert!(proc.child.try_wait().unwrap().is_none());
        drop(proc);

        // Verify the OS process no longer exists after Drop.
        let status = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .creation_flags(HIDDEN_BELOW_NORMAL_FLAGS)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&status.stdout);
        assert!(
            !text.contains(&pid.to_string()),
            "child PID {pid} should be terminated on Drop, tasklist output: {text}"
        );
    }
}
