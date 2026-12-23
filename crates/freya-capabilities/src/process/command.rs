//! Default bounded process runner backed by `std::process::Command`.
//!
//! [`CommandProcessRunner`] spawns the host-allowlisted executable directly
//! with no shell and no ambient standard input, clears the ambient environment
//! before applying the host policy environment, captures stdout and stderr on
//! bounded reader threads, and polls the child until it exits or a bound is
//! violated. On deadline, cancellation or an output quota violation it kills
//! and waits for the direct child so no direct child is left unreaped. It uses
//! only the standard library and adds no OS sandbox: the child runs with the
//! host user's OS authority, and descendants spawned by the child are outside
//! this adapter's direct-child boundary.

use std::io::{ErrorKind, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use freya_kernel::Cancellation;

use super::error::{ProcessError, ProcessErrorCode};
use super::plan::ProcessPlan;
use super::request::ProcessOutput;
use super::runner::ProcessRunner;

const POLL_INTERVAL: Duration = Duration::from_millis(5);
const READ_CHUNK_BYTES: usize = 8192;

/// Default bounded runner that spawns a child with `std::process::Command`.
///
/// The runner enforces the plan's fixed executable, working directory,
/// host-owned environment, stdout/stderr byte quotas, positive deadline and
/// cancellation token. It provides no OS process, filesystem, network or
/// resource isolation; a process plan only reaches this runner after the
/// adapter has confirmed the caller accepts the documented host-policy
/// boundary and has not requested OS sandbox isolation.
#[derive(Clone, Copy, Debug, Default)]
pub struct CommandProcessRunner;

impl CommandProcessRunner {
    /// Creates a bounded standard-library process runner.
    pub const fn new() -> Self {
        Self
    }
}

impl ProcessRunner for CommandProcessRunner {
    fn run(&self, plan: &ProcessPlan) -> Result<ProcessOutput, ProcessError> {
        if plan.cancellation().is_some_and(Cancellation::is_cancelled) {
            return Err(cancelled("the process was cancelled before it started"));
        }
        let Some(deadline) = Instant::now().checked_add(plan.timeout()) else {
            return Err(ProcessError::new(
                ProcessErrorCode::InvalidRequest,
                "the process timeout is too large to schedule a deadline",
            ));
        };

        let mut command = Command::new(plan.executable());
        command
            .args(plan.args())
            .current_dir(plan.working_directory())
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in plan.environment() {
            command.env(name, value);
        }
        let child = command.spawn().map_err(|error| {
            ProcessError::new(
                ProcessErrorCode::SpawnFailed,
                format!(
                    "cannot spawn allowlisted executable `{}`: {error}",
                    plan.executable().display()
                ),
            )
        })?;
        let mut guard = ChildGuard::new(child);

        let Some(stdout) = guard.child_mut().stdout.take() else {
            guard.terminate();
            return Err(io_failed(
                "the spawned process did not expose stdout for capture",
            ));
        };
        let Some(stderr) = guard.child_mut().stderr.take() else {
            guard.terminate();
            return Err(io_failed(
                "the spawned process did not expose stderr for capture",
            ));
        };
        let (sender, receiver) = mpsc::channel();
        let stdout_handle = match spawn_reader(
            stdout,
            StreamKind::Stdout,
            plan.stdout_limit(),
            sender.clone(),
        ) {
            Ok(handle) => handle,
            Err(error) => {
                guard.terminate();
                return Err(io_failed(format!(
                    "cannot start the stdout capture thread: {error}"
                )));
            }
        };
        let stderr_handle = match spawn_reader(
            stderr,
            StreamKind::Stderr,
            plan.stderr_limit(),
            sender.clone(),
        ) {
            Ok(handle) => handle,
            Err(error) => {
                guard.terminate();
                drop(receiver);
                let _ = stdout_handle.join();
                return Err(io_failed(format!(
                    "cannot start the stderr capture thread: {error}"
                )));
            }
        };
        drop(sender);

        let mut exit_status: Option<ExitStatus> = None;
        let mut stdout_data: Option<Vec<u8>> = None;
        let mut stderr_data: Option<Vec<u8>> = None;
        let stdout_limit = plan.stdout_limit();
        let stderr_limit = plan.stderr_limit();

        loop {
            if plan.cancellation().is_some_and(Cancellation::is_cancelled) {
                guard.terminate();
                return Err(cancelled("the process was cancelled"));
            }
            if Instant::now() >= deadline {
                guard.terminate();
                return Err(timeout(plan.timeout()));
            }
            if exit_status.is_none() {
                match guard.child_mut().try_wait() {
                    Ok(Some(status)) => {
                        exit_status = Some(status);
                        guard.mark_reaped();
                    }
                    Ok(None) => {}
                    Err(error) => {
                        guard.terminate();
                        return Err(io_failed(format!(
                            "waiting for the allowlisted process failed: {error}"
                        )));
                    }
                }
            }

            loop {
                match receiver.try_recv() {
                    Ok(event) => {
                        if let Err(error) = record_event(
                            event,
                            &mut stdout_data,
                            &mut stderr_data,
                            stdout_limit,
                            stderr_limit,
                        ) {
                            guard.terminate();
                            return Err(error);
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        if stdout_data.is_none() || stderr_data.is_none() {
                            guard.terminate();
                            return Err(io_failed(
                                "process output capture ended before both streams reported their result",
                            ));
                        }
                        break;
                    }
                }
            }

            if exit_status.is_some() && stdout_data.is_some() && stderr_data.is_some() {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                continue;
            }
            let wait = remaining.min(POLL_INTERVAL);
            match receiver.recv_timeout(wait) {
                Ok(event) => {
                    if let Err(error) = record_event(
                        event,
                        &mut stdout_data,
                        &mut stderr_data,
                        stdout_limit,
                        stderr_limit,
                    ) {
                        guard.terminate();
                        return Err(error);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {}
            }
        }

        let (Some(status), Some(stdout_data), Some(stderr_data)) =
            (exit_status, stdout_data, stderr_data)
        else {
            guard.terminate();
            return Err(io_failed(
                "the process exited without complete captured stdout and stderr",
            ));
        };
        let _ = stdout_handle.join();
        let _ = stderr_handle.join();
        Ok(ProcessOutput::new(
            stdout_data,
            stderr_data,
            status.code(),
            status.success(),
        ))
    }
}

struct ChildGuard {
    child: Child,
    reaped: bool,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    fn mark_reaped(&mut self) {
        self.reaped = true;
    }

    fn terminate(&mut self) {
        if self.reaped {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.reaped = true;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamKind {
    Stdout,
    Stderr,
}

impl StreamKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }

    const fn thread_name(self) -> &'static str {
        match self {
            Self::Stdout => "freya-process-stdout",
            Self::Stderr => "freya-process-stderr",
        }
    }
}

enum ReadEvent {
    Done(StreamKind, Vec<u8>),
    Exceeded(StreamKind),
    Failed(StreamKind),
}

fn spawn_reader<R: Read + Send + 'static>(
    mut reader: R,
    kind: StreamKind,
    limit: usize,
    sender: Sender<ReadEvent>,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name(kind.thread_name().to_owned())
        .spawn(move || {
            let mut collected = Vec::new();
            let mut chunk = [0u8; READ_CHUNK_BYTES];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => {
                        let _ = sender.send(ReadEvent::Done(kind, collected));
                        return;
                    }
                    Ok(count) => {
                        if collected.len().saturating_add(count) > limit {
                            let _ = sender.send(ReadEvent::Exceeded(kind));
                            return;
                        }
                        collected.extend_from_slice(&chunk[..count]);
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(_) => {
                        let _ = sender.send(ReadEvent::Failed(kind));
                        return;
                    }
                }
            }
        })
}

fn record_event(
    event: ReadEvent,
    stdout_data: &mut Option<Vec<u8>>,
    stderr_data: &mut Option<Vec<u8>>,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<(), ProcessError> {
    match event {
        ReadEvent::Done(StreamKind::Stdout, data) => {
            *stdout_data = Some(data);
            Ok(())
        }
        ReadEvent::Done(StreamKind::Stderr, data) => {
            *stderr_data = Some(data);
            Ok(())
        }
        ReadEvent::Exceeded(kind) => {
            let limit = match kind {
                StreamKind::Stdout => stdout_limit,
                StreamKind::Stderr => stderr_limit,
            };
            Err(ProcessError::new(
                ProcessErrorCode::OutputLimitExceeded,
                format!(
                    "process {} exceeded the {limit} byte quota and was terminated",
                    kind.label()
                ),
            ))
        }
        ReadEvent::Failed(kind) => Err(io_failed(format!(
            "capturing process {} failed",
            kind.label()
        ))),
    }
}

fn cancelled(message: impl Into<String>) -> ProcessError {
    ProcessError::new(ProcessErrorCode::Cancelled, message)
}

fn timeout(duration: Duration) -> ProcessError {
    ProcessError::new(
        ProcessErrorCode::Timeout,
        format!("the process exceeded its deadline of {duration:?} and was terminated"),
    )
}

fn io_failed(message: impl Into<String>) -> ProcessError {
    ProcessError::new(ProcessErrorCode::IoFailed, message)
}
