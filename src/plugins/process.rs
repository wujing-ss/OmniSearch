use anyhow::{Context, Result};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, BOOL, HANDLE};

const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateJobObjectW(lp_job_attributes: *const std::ffi::c_void, lp_name: *const u16) -> HANDLE;
    fn SetInformationJobObject(
        h_job: HANDLE,
        job_object_information_class: u32,
        lp_job_object_information: *const std::ffi::c_void,
        cb_job_object_information_length: u32,
    ) -> BOOL;
    fn AssignProcessToJobObject(h_job: HANDLE, h_process: HANDLE) -> BOOL;
    fn TerminateJobObject(h_job: HANDLE, u_exit_code: u32) -> BOOL;
}

struct ChildTree {
    child: Child,
    job: HANDLE,
}

// SAFETY: Exclusive access is serialized by Mutex and Win32 job/process handles are process-wide.
unsafe impl Send for ChildTree {}

impl ChildTree {
    fn new(child: Child) -> Self {
        let job = unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if !job.is_null() {
                let mut info = JobObjectExtendedLimitInformation::default();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const JobObjectExtendedLimitInformation).cast(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                );
                if ok == 0 || AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) == 0 {
                    CloseHandle(job);
                    std::ptr::null_mut()
                } else {
                    job
                }
            } else {
                std::ptr::null_mut()
            }
        };
        Self { child, job }
    }

    fn kill_tree(&mut self) {
        if !self.job.is_null() {
            unsafe {
                TerminateJobObject(self.job, 1);
            }
        }
        let _ = self.child.kill();
    }

    fn kill_and_reap(mut self) {
        self.kill_tree();
        let _ = self.child.wait();
        if !self.job.is_null() {
            unsafe {
                CloseHandle(self.job);
            }
            self.job = std::ptr::null_mut();
        }
    }
}

impl Drop for ChildTree {
    fn drop(&mut self) {
        self.kill_tree();
        let _ = self.child.wait();
        if !self.job.is_null() {
            unsafe {
                CloseHandle(self.job);
            }
            self.job = std::ptr::null_mut();
        }
    }
}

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

/// Cloneable handle that can forcefully terminate a running `JsonLineProcess`
/// (including grandchild processes via Windows Job Object) from another thread.
#[derive(Clone, Default)]
pub struct ProcessKillHandle {
    tree: Arc<Mutex<Option<ChildTree>>>,
}

impl ProcessKillHandle {
    pub fn kill(&self) {
        if let Ok(mut guard) = self.tree.lock() {
            if let Some(tree) = guard.as_mut() {
                tree.kill_tree();
            }
        }
    }
}

/// Manages a long-lived worker subprocess communicating via UTF-8 JSON lines
/// over stdin/stdout, guaranteeing full process-tree termination and wait on `Drop`.
pub struct JsonLineProcess {
    tree: Arc<Mutex<Option<ChildTree>>>,
    stdin: Option<ChildStdin>,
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

        let stdin = child.stdin.take();
        let stdout = child.stdout.take().context("子进程标准输出管道不可用")?;
        let tree = ChildTree::new(child);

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

        Ok(Self {
            tree: Arc::new(Mutex::new(Some(tree))),
            stdin,
            replies,
        })
    }

    pub fn kill_handle(&self) -> ProcessKillHandle {
        ProcessKillHandle {
            tree: Arc::clone(&self.tree),
        }
    }

    pub fn send_line(&mut self, line: &str) -> Result<()> {
        let stdin = self.stdin.as_mut().context("子进程标准输入管道已关闭")?;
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
        self.stdin.take();
        if let Ok(mut guard) = self.tree.lock() {
            if let Some(tree) = guard.take() {
                tree.kill_and_reap();
            }
        }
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
        let proc = JsonLineProcess::spawn(sleep_cmd, ProcessConfig::default()).unwrap();
        let pid = proc.tree.lock().unwrap().as_ref().unwrap().child.id();
        assert!(proc
            .tree
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .child
            .try_wait()
            .unwrap()
            .is_none());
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

        // 4. Cross-thread kill_handle immediately unblocks recv_line and reaps child.
        let mut slow_cmd = Command::new("cmd.exe");
        slow_cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"]);
        let proc = JsonLineProcess::spawn(slow_cmd, ProcessConfig::default()).unwrap();
        let kill_handle = proc.kill_handle();
        let killer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            kill_handle.kill();
        });
        let started = std::time::Instant::now();
        let err = proc
            .recv_line(Duration::from_secs(10), "timed out")
            .unwrap_err();
        killer.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(err.to_string().contains("异常退出"), "unexpected: {err}");
    }
}
