use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

#[derive(Debug, Clone)]
pub struct ShellPolicy {
    pub cwd: PathBuf,
    pub timeout: Duration,
    pub env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    pub max_output_bytes: usize,
}

impl ShellPolicy {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            timeout: Duration::from_secs(120),
            env: std::env::vars_os().collect(),
            max_output_bytes: 100_000,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_env(mut self, env: Vec<(std::ffi::OsString, std::ffi::OsString)>) -> Self {
        self.env = env;
        self
    }

    pub fn with_max_output_bytes(mut self, n: usize) -> Self {
        self.max_output_bytes = n;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellExit {
    Success,
    NonZero(i32),
    TimedOut,
    SpawnFailed,
    Killed,
}

#[derive(Debug, Clone)]
pub struct ShellOutput {
    pub exit: ShellExit,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone)]
pub enum ShellError {
    Sandbox(String),
}

impl std::fmt::Display for ShellError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sandbox(msg) => write!(f, "sandbox violation: {msg}"),
        }
    }
}

impl std::error::Error for ShellError {}

/// Run a shell command under the policy. The command is executed via
/// `/bin/sh -c` (or `cmd /C` on Windows). The policy's cwd is enforced
/// regardless of what the LLM asked for. Each output stream is truncated to
/// `max_output_bytes`.
///
/// At the timeout the command ends together with everything it started. The
/// same happens when the caller drops the future, which is how a stop works.
pub async fn run_shell(command: &str, policy: &ShellPolicy) -> Result<ShellOutput, ShellError> {
    if command.trim().is_empty() {
        return Err(ShellError::Sandbox("empty command".to_string()));
    }

    let mut cmd = shell_command(command);
    cmd.current_dir(&policy.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Replace the entire env with the policy's.
        .env_clear()
        .envs(policy.env.iter().map(|(key, value)| (key, value)));

    let failed = |stderr: String| ShellOutput {
        exit: ShellExit::SpawnFailed,
        stdout: String::new(),
        stderr,
    };
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => return Ok(failed(format!("failed to spawn shell: {error}"))),
    };
    let mut tree = ProcessTree::of(&child);

    let max = policy.max_output_bytes;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let finished = tokio::time::timeout(policy.timeout, async {
        tokio::join!(collect(out, &mut stdout, max), collect(err, &mut stderr, max));
        child.wait().await
    })
    .await;

    let exit = match finished {
        Ok(Ok(status)) => {
            tree.release();
            match status.code() {
                Some(0) => ShellExit::Success,
                Some(code) => ShellExit::NonZero(code),
                None => ShellExit::Killed,
            }
        }
        Ok(Err(error)) => return Ok(failed(format!("failed to wait on child: {error}"))),
        Err(_) => {
            tree.end();
            // Collect the exit status, so that nothing is left behind.
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            ShellExit::TimedOut
        }
    };
    Ok(ShellOutput { exit, stdout: bounded(&stdout, max), stderr: bounded(&stderr, max) })
}

#[cfg(windows)]
fn shell_command(command: &str) -> Command {
    let mut cmd = Command::new("cmd");
    // cmd does not read quotes the way other programs do, so the text goes as it is.
    cmd.arg("/C").raw_arg(command);
    cmd
}

#[cfg(not(windows))]
fn shell_command(command: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", command]).process_group(0);
    cmd
}

/// Reads to the end, but keeps only the start.
async fn collect(stream: Option<impl AsyncRead + Unpin>, kept: &mut Vec<u8>, max: usize) {
    let Some(mut stream) = stream else { return };
    let mut buffer = [0; 8192];
    while let Ok(read @ 1..) = stream.read(&mut buffer).await {
        // One byte more than allowed shows that something was left out.
        let room = (max + 1).saturating_sub(kept.len()).min(read);
        kept.extend_from_slice(&buffer[..room]);
    }
}

fn bounded(bytes: &[u8], max: usize) -> String {
    if bytes.len() <= max {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let end = (0..=max).rev().find(|&end| bytes[end] & 0xC0 != 0x80).unwrap_or(0);
    format!("{}\n...[truncated]", String::from_utf8_lossy(&bytes[..end]))
}

/// A command and all the programs it started. They end with it, unless it
/// finished by itself: a server that it left in the background may go on.
#[cfg(windows)]
struct ProcessTree(Option<std::os::windows::io::OwnedHandle>);

#[cfg(windows)]
impl ProcessTree {
    fn of(child: &Child) -> Self {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};

        let Some(process) = child.raw_handle() else {
            return Self(None);
        };
        // SAFETY: both arguments may be null. The new handle has no other owner.
        let job = unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Self(None);
            }
            OwnedHandle::from_raw_handle(job)
        };
        // SAFETY: `job` and `process` are open while they are borrowed here.
        let assigned = unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) };
        Self((assigned != 0).then_some(job))
    }

    fn end(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;

        if let Some(job) = self.0.take() {
            // SAFETY: `job` is open until the end of this block.
            unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
        }
    }

    fn release(&mut self) {
        self.0 = None;
    }
}

#[cfg(unix)]
struct ProcessTree(Option<libc::pid_t>);

#[cfg(unix)]
impl ProcessTree {
    fn of(child: &Child) -> Self {
        Self(child.id().and_then(|id| libc::pid_t::try_from(id).ok()))
    }

    fn end(&mut self) {
        if let Some(group) = self.0.take() {
            // SAFETY: only sends a signal. The child leads this group, and it
            // was not waited for yet, so its id is still its own.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
    }

    fn release(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.end();
    }
}

/// Sanity-check that the policy is sensible. Returns Err if cwd doesn't
/// exist (which would make every shell call fail).
pub fn validate(policy: &ShellPolicy) -> Result<(), ShellError> {
    if !policy.cwd.exists() {
        return Err(ShellError::Sandbox(format!(
            "cwd '{}' does not exist",
            policy.cwd.display()
        )));
    }
    if !policy.cwd.is_dir() {
        return Err(ShellError::Sandbox(format!(
            "cwd '{}' is not a directory",
            policy.cwd.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn policy_for(dir: &Path) -> ShellPolicy {
        ShellPolicy::new(dir).with_timeout(Duration::from_secs(10))
    }

    #[tokio::test]
    async fn runs_simple_command() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_shell("echo hello", &policy_for(dir.path())).await.unwrap();
        assert_eq!(out.exit, ShellExit::Success);
        assert!(out.stdout.contains("hello"));
    }

    #[tokio::test]
    async fn enforces_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_for(dir.path());
        let out = run_shell("pwd", &policy).await.unwrap();
        // pwd returns the canonicalized path; both forms should be acceptable.
        let actual = std::fs::canonicalize(dir.path()).unwrap();
        assert!(
            out.stdout.trim() == actual.to_string_lossy()
                || out.stdout.trim() == dir.path().to_string_lossy()
        );
    }

    #[tokio::test]
    async fn captures_non_zero_exit() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_shell("false", &policy_for(dir.path())).await.unwrap();
        assert_eq!(out.exit, ShellExit::NonZero(1));
    }

    #[tokio::test]
    async fn captures_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_shell("echo error >&2; exit 3", &policy_for(dir.path())).await.unwrap();
        assert_eq!(out.exit, ShellExit::NonZero(3));
        assert!(out.stderr.contains("error"));
    }

    #[tokio::test]
    async fn times_out_long_running_command() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_for(dir.path()).with_timeout(Duration::from_millis(300));
        let started = std::time::Instant::now();
        let out = run_shell(&slow_child("late.txt"), &policy).await.unwrap();
        assert_eq!(out.exit, ShellExit::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2));
        // The program that the shell started ended as well.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!dir.path().join("late.txt").exists());
    }

    /// A command whose child writes a file after two seconds.
    fn slow_child(file: &str) -> String {
        if cfg!(windows) {
            format!(r#"cmd /C "ping -n 3 127.0.0.1 >nul & echo late> {file}" & echo end"#)
        } else {
            format!("sh -c 'sleep 2; echo late > {file}'; echo end")
        }
    }

    #[tokio::test]
    async fn dropping_the_call_ends_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_for(dir.path());
        let command = slow_child("late.txt");
        let run = run_shell(&command, &policy);
        assert!(tokio::time::timeout(Duration::from_millis(500), run).await.is_err());
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!dir.path().join("late.txt").exists());
    }

    #[tokio::test]
    async fn commands_leave_the_worker_threads_free() {
        // One thread for everything: a blocking wait would stop the clock below.
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_for(dir.path());
        let command = slow_child("done.txt");
        let run = run_shell(&command, &policy);
        let ticks = async {
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            _ = run => panic!("the command finished first"),
            () = ticks => {}
        }
    }

    #[tokio::test]
    async fn quotes_reach_the_program() {
        let dir = tempfile::tempdir().unwrap();
        let command = r#"git -c "alias.say=!echo one two" say "three four""#;
        let mut policy = policy_for(dir.path());
        policy.max_output_bytes = 1000;
        let out = run_shell(command, &policy).await.unwrap();
        assert_eq!(out.stdout.trim(), "one two three four", "{}", out.stderr);
    }

    #[test]
    fn a_cut_never_splits_a_character() {
        assert_eq!(bounded("aéb".as_bytes(), 2), "a\n...[truncated]");
        assert_eq!(bounded("aéb".as_bytes(), 3), "aé\n...[truncated]");
        assert_eq!(bounded("aéb".as_bytes(), 4), "aéb");
    }

    #[tokio::test]
    async fn empty_command_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let result = run_shell("   ", &policy_for(dir.path())).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn truncates_long_output() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_for(dir.path()).with_max_output_bytes(10);
        let out = run_shell("yes | head -n 100", &policy).await.unwrap();
        assert!(out.stdout.contains("[truncated]"));
    }

    #[tokio::test]
    async fn env_scrubbing_removes_secrets() {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("OPENAI_API_KEY_FOR_TEST", "sk-should-not-leak");
        let env: Vec<_> = std::env::vars_os()
            .filter(|(k, _)| k.to_string_lossy() != "OPENAI_API_KEY_FOR_TEST")
            .chain(std::iter::once((
                std::ffi::OsString::from("OPENAI_API_KEY_FOR_TEST"),
                std::ffi::OsString::from("sk-should-not-leak"),
            )))
            .collect();
        let policy = policy_for(dir.path()).with_env(crate::sandbox::env::scrub_env(&env));
        let out = run_shell("env | grep OPENAI || true", &policy).await.unwrap();
        assert!(!out.stdout.contains("sk-should-not-leak"));
        std::env::remove_var("OPENAI_API_KEY_FOR_TEST");
    }

    #[test]
    fn validate_rejects_nonexistent_cwd() {
        let policy = ShellPolicy::new("/nonexistent/path/abc");
        assert!(validate(&policy).is_err());
    }

    #[test]
    fn validate_accepts_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_for(dir.path());
        assert!(validate(&policy).is_ok());
    }
}
