//! Each build command owns one process tree and the streams selected by
//! the caller. Platform code controls the lifetime of the whole tree.
//! Native handles are created only when the caller takes the launch result.
use parking_lot::Mutex;
use std::{
    collections::BTreeMap,
    io,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix::Group;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::Group;

/// The child and its OS group stay together until the managed waiter
/// finishes. Stopping the group never waits on the child mutex.
pub(crate) struct ProcessTree {
    child: Mutex<Child>,
    group: Group,
    cleanup_grace: Duration,
}

enum Descendants {
    Exited,
    Survived,
}

impl ProcessTree {
    pub(crate) fn terminate(&self) -> io::Result<()> {
        self.group.terminate()
    }

    pub(crate) fn wait(&self) -> io::Result<i32> {
        let (status, descendants) = self
            .group
            .reap(&mut self.child.lock(), self.cleanup_grace)?;
        if status.success() && matches!(descendants, Descendants::Survived) {
            return Ok(125);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            Ok(status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
        }
        #[cfg(windows)]
        Ok(status.code().unwrap_or(1))
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        // A failed handoff or waiter must leave no process behind. Child
        // caches a completed wait, so this also works after a normal exit.
        let child = self.child.get_mut();
        if let Err(error) = self
            .group
            .terminate()
            .and_then(|()| child.wait().map(|_| ()))
        {
            tracing::error!(pid = child.id(), %error, "owned process cleanup failed");
        }
    }
}

fn cleanup_deadline(grace: Duration) -> io::Result<Instant> {
    Instant::now().checked_add(grace).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "process cleanup grace is too large",
        )
    })
}

/// The build-tool process to start and own.
pub(crate) struct ToolCommand {
    pub(crate) executable: String,
    pub(crate) arguments: Vec<String>,
    pub(crate) directory: String,
    /// The child's whole environment; it inherits nothing.
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) capture_output: bool,
    pub(crate) capture_errors: bool,
    /// How long descendants may outlive the leader before its group is killed.
    pub(crate) cleanup_grace: Duration,
}

pub(crate) struct RunningTool {
    pub(crate) tree: ProcessTree,
    pub(crate) pid: u32,
    pub(crate) stdin: ChildStdin,
    pub(crate) stdout: Option<ChildStdout>,
    pub(crate) stderr: Option<ChildStderr>,
}

impl ToolCommand {
    pub(crate) fn start(self) -> io::Result<RunningTool> {
        let capture = |enabled| {
            if enabled {
                Stdio::piped()
            } else {
                Stdio::inherit()
            }
        };
        let mut command = Command::new(self.executable);
        command
            .args(self.arguments)
            .current_dir(self.directory)
            .env_clear()
            .envs(self.environment)
            .stdin(Stdio::piped())
            .stdout(capture(self.capture_output))
            .stderr(capture(self.capture_errors));

        // Attach the group before lending any streams to the caller. If
        // stream setup fails, dropping the owner joins the process tree.
        let (child, group) = Group::spawn(command)?;
        let mut tree = ProcessTree {
            child: Mutex::new(child),
            group,
            cleanup_grace: self.cleanup_grace,
        };
        let child = tree.child.get_mut();
        Ok(RunningTool {
            pid: child.id(),
            stdin: child
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("owned child has no stdin pipe"))?,
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            tree,
        })
    }
}
