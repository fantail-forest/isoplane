//! Each build command owns one process tree and the streams selected by
//! the caller. Platform code controls the lifetime of the whole tree.
//! Native handles are created only when the caller takes the launch result.
use std::{
    collections::BTreeMap,
    io,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
    time::Duration,
};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::ProcessTree;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::ProcessTree;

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
        let mut tree = ProcessTree::spawn(command, self.cleanup_grace)?;
        let child: &mut Child = tree.leader();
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
