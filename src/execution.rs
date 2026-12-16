//! Process lifecycle and output routing shared by all ecosystem plugins.
use crate::retry::{AfterFailure, Judge, Retry};
use crate::tasks::TaskCommand;
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};

pub(crate) struct Invocation<'a> {
    pub(crate) program: &'a str,
    pub(crate) args: &'a [String],
    pub(crate) cwd: &'a Path,
    pub(crate) variables: &'a BTreeMap<String, String>,
    pub(crate) capture_stdout: bool,
}

/// Plugins may shape an invocation and interpret its stdout protocol. They do
/// not spawn or wait on the task. Dropping the observer releases its guards.
pub(crate) struct PreparedInvocation {
    pub(crate) command: Command,
    pub(crate) observer: Box<dyn ExecutionObserver>,
}

pub(crate) trait ExecutionObserver {
    /// Return whether this line belongs in user-visible/captured task stdout.
    fn stdout(&mut self, line: &[u8]) -> bool;
    /// Called only after successful execution and output capture. Observation
    /// failures are diagnostic and cannot change a successful task's outcome.
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

/// A failed compile can write megabytes; why a command failed is at the end.
const KEPT_STDERR_BYTES: usize = 64 * 1024;

struct TaskChild(Child);
impl Drop for TaskChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `retry` judges failed runs; `None` for a command covering several
/// packages, which is never judged (see `crate::retry`).
pub(crate) fn execute(
    task: &TaskCommand,
    cwd: &Path,
    variables: &BTreeMap<String, String>,
    capture_stdout: bool,
    retry: Option<&Retry>,
) -> Result<Option<String>> {
    execute_with_plugins(
        task,
        cwd,
        variables,
        capture_stdout,
        retry,
        &crate::plugins::default_plugins(),
    )
}

pub(crate) fn execute_with_plugins(
    task: &TaskCommand,
    cwd: &Path,
    variables: &BTreeMap<String, String>,
    capture_stdout: bool,
    retry: Option<&Retry>,
    plugins: &[Box<dyn crate::plugins::ManifestPlugin>],
) -> Result<Option<String>> {
    let judge = retry.and_then(|retry| retry.judge(task, plugins));
    let mut observer = None;
    let mut command = match task {
        TaskCommand::Shell(_) => spawnable(task, cwd, variables)?,
        TaskCommand::Argv(argv) => {
            let (program, args) = argv
                .split_first()
                .context("resolved task command was empty")?;
            let invocation = Invocation {
                program,
                args,
                cwd,
                variables,
                capture_stdout,
            };
            if let Some(prepared) = crate::plugins::prepare_execution_with(plugins, &invocation) {
                observer = Some(prepared.observer);
                prepared.command
            } else {
                spawnable(task, cwd, variables)?
            }
        }
    };
    if observer.is_some() || judge.is_some() || capture_stdout {
        return execute_observed(&mut command, observer, judge, cwd, capture_stdout);
    }
    ensure!(
        command.status()?.success(),
        "task execution failed in {}",
        cwd.display()
    );
    Ok(None)
}

fn spawnable(
    task: &TaskCommand,
    cwd: &Path,
    variables: &BTreeMap<String, String>,
) -> Result<Command> {
    let mut command = match task {
        TaskCommand::Shell(script) => {
            let mut command = Command::new("sh");
            command.arg("-lc").arg(script);
            command
        }
        TaskCommand::Argv(argv) => {
            let (program, args) = argv
                .split_first()
                .context("resolved task command was empty")?;
            let mut command = Command::new(program);
            command.args(args);
            command
        }
    };
    command.current_dir(cwd).envs(variables);
    Ok(command)
}

fn execute_observed(
    command: &mut Command,
    mut observer: Option<Box<dyn ExecutionObserver>>,
    mut judge: Option<Judge>,
    cwd: &Path,
    capture_stdout: bool,
) -> Result<Option<String>> {
    let captured = loop {
        let run = run_observed(command, &mut observer, judge.is_some(), capture_stdout)?;
        if run.status.success() {
            break run.captured;
        }
        let after = match (run.stderr, judge.as_mut()) {
            (Some(stderr), Some(judge)) => judge.after_failure(&stderr),
            _ => AfterFailure::Fail,
        };
        match after {
            AfterFailure::Fail => bail!("task execution failed in {}", cwd.display()),
            AfterFailure::RunAgain(wait) => std::thread::sleep(wait),
            AfterFailure::AlreadyDone => break run.captured,
        }
    };
    let captured = if capture_stdout {
        if !captured.is_empty() && !captured.ends_with(b"\n") {
            writeln!(std::io::stdout())?;
        }
        Some(String::from_utf8(captured).context("task stdout was not UTF-8")?)
    } else {
        None
    };
    if let Some(observer) = observer.as_mut()
        && let Err(error) = observer.finish()
    {
        eprintln!("task observation unavailable: {error:#}");
    }
    Ok(captured)
}

struct ObservedRun {
    status: ExitStatus,
    captured: Vec<u8>,
    stderr: Option<String>,
}

fn run_observed(
    command: &mut Command,
    observer: &mut Option<Box<dyn ExecutionObserver>>,
    reads_stderr: bool,
    capture_stdout: bool,
) -> Result<ObservedRun> {
    let stderr = if reads_stderr {
        Stdio::piped()
    } else {
        Stdio::inherit()
    };
    let mut child = TaskChild(command.stdout(Stdio::piped()).stderr(stderr).spawn()?);
    let relay = child
        .0
        .stderr
        .take()
        .map(|stderr| std::thread::spawn(move || relay_stderr(stderr)));
    let mut captured = Vec::new();
    let mut output = BufReader::new(child.0.stdout.take().context("task stdout")?);
    let mut line = Vec::new();
    while output.read_until(b'\n', &mut line)? != 0 {
        if observer
            .as_mut()
            .is_none_or(|observer| observer.stdout(&line))
        {
            std::io::stdout().write_all(&line)?;
            if capture_stdout {
                captured.extend_from_slice(&line);
            }
        }
        line.clear();
    }
    let status = child.0.wait()?;
    let stderr = relay
        .map(|relay| {
            relay
                .join()
                .map_err(|_| anyhow!("task stderr relay panicked"))?
                .context("task stderr")
        })
        .transpose()?;
    Ok(ObservedRun {
        status,
        captured,
        stderr,
    })
}

fn relay_stderr(mut stderr: ChildStderr) -> std::io::Result<String> {
    let mut kept = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let read = match stderr.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        std::io::stderr().write_all(&buffer[..read])?;
        kept.extend_from_slice(&buffer[..read]);
        if kept.len() > KEPT_STDERR_BYTES {
            kept.drain(..kept.len() - KEPT_STDERR_BYTES);
        }
    }
    Ok(String::from_utf8_lossy(&kept).into_owned())
}
