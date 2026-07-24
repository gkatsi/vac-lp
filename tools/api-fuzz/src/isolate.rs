//! Running a program in a child process, under a wall clock.
//!
//! In-process execution is what a campaign wants nearly all of the time: it is
//! an order of magnitude faster and it keeps the failure's own diagnosis in the
//! same address space. A child process buys the things `catch_unwind` cannot
//! see (§10.3): a fatal signal, an aborting assertion, a stack overflow, and a
//! run that simply never comes back.
//!
//! The protocol is the one `--replay` already speaks, so the parent here and
//! the child there are the same binary and the same classification.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long to leave a child alone before concluding it is not coming back.
///
/// This is a wall clock, and it answers a different question from the tick
/// budget a program carries. The budget is deterministic and part of the
/// program: exhausting it is an ordinary result the solver reports and the
/// campaign checks. A wall-clock timeout is a property of *this* run on *this*
/// machine, and means the run stopped making progress at all.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// How often the parent looks at a running child.
const POLL: Duration = Duration::from_millis(5);

/// What a child process did with a program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Isolated {
    /// The child ran the program to the end and its oracles were satisfied.
    /// It reports what it checked, so a campaign that never sees the solves
    /// itself can still say how much was checked on its behalf.
    Passed { checkpoints: usize, proofs: usize },
    /// The child classified a failure and reported it.
    Failed { kind: String, message: String },
    /// The child died on a signal — the case in-process execution cannot
    /// report, because the process reporting it is the one that died.
    Signaled { signal: i32 },
    /// The child was still running when the clock ran out, and was killed.
    TimedOut { after: Duration },
    /// The child said something that is not a verdict. Reported verbatim
    /// rather than guessed at: it is the process failing to run, not a result.
    Unreadable { output: String, status: String },
}

impl Isolated {
    /// Whether this outcome is one a campaign should preserve and shrink.
    pub fn is_failure(&self) -> bool {
        !matches!(self, Isolated::Passed { .. })
    }

    /// The classification to file this outcome under, in the vocabulary
    /// `ExecutionFailure::kind` uses.
    pub fn kind(&self) -> &str {
        match self {
            Isolated::Passed { .. } => "Passed",
            Isolated::Failed { kind, .. } => kind,
            Isolated::Signaled { .. } => "Signaled",
            Isolated::TimedOut { .. } => "Timeout",
            Isolated::Unreadable { .. } => "Unreadable",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Isolated::Passed { .. } => "the program ran to the end".to_owned(),
            Isolated::Failed { message, .. } => message.clone(),
            Isolated::Signaled { signal } => {
                format!("the child died on signal {signal}")
            }
            Isolated::TimedOut { after } => format!(
                "the child was still running after {:.1}s of wall clock and was killed",
                after.as_secs_f64()
            ),
            Isolated::Unreadable { output, status } => {
                format!("the child exited {status} saying {output:?}")
            }
        }
    }
}

/// The command that asks `binary` what `trace` does, in the format `replay`
/// writes and `read_verdict` reads.
pub fn replay_command(
    binary: &Path,
    trace: &Path,
    artifacts: &Path,
    veripb: &Path,
    tolerate: &[String],
) -> Command {
    let mut command = Command::new(binary);
    command
        .arg("--replay")
        .arg(trace)
        .arg("--artifacts")
        .arg(artifacts)
        .arg("--veripb")
        .arg(veripb);
    for kind in tolerate {
        command.arg("--tolerate").arg(kind);
    }
    command
}

/// What a child process left behind: how it exited and everything it wrote to
/// stdout. A timed-out child reports `timed_out` and whatever it managed to
/// print before it was killed.
#[derive(Debug, Clone)]
pub struct Captured {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: String,
    pub timed_out: Option<Duration>,
}

/// Run `command` to completion, or kill it once `timeout` has passed, and return
/// how it exited together with its stdout.
///
/// The child's stdout is collected to a temporary file rather than a pipe. A
/// pipe would be the obvious choice for one line of output, but the parent
/// cannot read a pipe while it is waiting with a clock, and a child that fills
/// the buffer would block forever — deadlocking exactly the case this exists to
/// catch. Its stderr is left alone, so a campaign's own progress reporting
/// still reaches the terminal.
pub fn capture(mut command: Command, timeout: Duration) -> io::Result<Captured> {
    let captured = tempfile::NamedTempFile::new()?;
    let path: PathBuf = captured.path().to_owned();
    command.stdout(Stdio::from(captured.reopen()?));
    command.stdin(Stdio::null());

    let started = Instant::now();
    let mut child = command.spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            let stdout = std::fs::read_to_string(&path).unwrap_or_default();
            return Ok(Captured {
                code: exit_code(&status),
                signal: signal(&status),
                stdout,
                timed_out: None,
            });
        }
        let waited = started.elapsed();
        if waited >= timeout {
            child.kill()?;
            // Reap it, so the campaign does not accumulate zombies over a run
            // that times out often.
            child.wait()?;
            let stdout = std::fs::read_to_string(&path).unwrap_or_default();
            return Ok(Captured {
                code: None,
                signal: None,
                stdout,
                timed_out: Some(waited),
            });
        }
        std::thread::sleep(POLL.min(timeout.saturating_sub(waited)));
    }
}

/// Run `command` under `timeout` and read its `--replay` verdict.
pub fn run_isolated(command: Command, timeout: Duration) -> io::Result<Isolated> {
    let captured = capture(command, timeout)?;
    if let Some(after) = captured.timed_out {
        return Ok(Isolated::TimedOut { after });
    }
    Ok(read_verdict(
        &captured.stdout,
        captured.code,
        captured.signal,
    ))
}

/// Read one line of `--replay` output, given how the child exited.
///
/// A signal outranks whatever was on stdout: a child that died mid-sentence may
/// still have printed something, and what killed it is the finding.
pub fn read_verdict(output: &str, code: Option<i32>, signal: Option<i32>) -> Isolated {
    if let Some(signal) = signal {
        return Isolated::Signaled { signal };
    }
    let line = output.lines().last().unwrap_or("").trim();
    let body = line.split_once(": ").map(|(_backend, body)| body);
    match (code, body) {
        (Some(0), Some(body)) if body == "pass" || body.starts_with("pass ") => Isolated::Passed {
            checkpoints: field(body, "checkpoints"),
            proofs: field(body, "proofs"),
        },
        (Some(1), Some(body)) if body.starts_with("fail ") => {
            let body = &body["fail ".len()..];
            let (kind, message) = body.split_once(": ").unwrap_or((body, ""));
            Isolated::Failed {
                kind: kind.to_owned(),
                message: message.to_owned(),
            }
        }
        (code, _) => Isolated::Unreadable {
            output: line.to_owned(),
            status: code.map_or_else(|| "abnormally".to_owned(), |code| format!("with {code}")),
        },
    }
}

/// One `name=<count>` field of a verdict line, or zero if it is not there.
fn field(body: &str, name: &str) -> usize {
    body.split_whitespace()
        .filter_map(|token| token.split_once('='))
        .find(|(key, _)| *key == name)
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0)
}

#[cfg(unix)]
fn signal(status: &std::process::ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(status)
}

#[cfg(not(unix))]
fn signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

fn exit_code(status: &std::process::ExitStatus) -> Option<i32> {
    status.code()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child that never returns is killed and reported as a timeout, not
    /// waited on. This is the case in-process execution has no answer for.
    #[cfg(unix)]
    #[test]
    fn a_child_that_does_not_return_is_killed() {
        let mut command = Command::new("sh");
        command.arg("-c").arg("sleep 30");
        let started = Instant::now();
        let outcome = run_isolated(command, Duration::from_millis(200)).unwrap();
        assert!(matches!(outcome, Isolated::TimedOut { .. }), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the parent waited for the child instead of killing it"
        );
        assert_eq!(outcome.kind(), "Timeout");
    }

    /// A fatal signal is a finding, and it is one only a parent can see.
    #[cfg(unix)]
    #[test]
    fn a_child_killed_by_a_signal_is_reported_as_one() {
        let mut command = Command::new("sh");
        command.arg("-c").arg("kill -SEGV $$");
        let outcome = run_isolated(command, Duration::from_secs(10)).unwrap();
        assert!(matches!(outcome, Isolated::Signaled { .. }), "{outcome:?}");
        assert!(outcome.is_failure());
    }

    /// A child that fills its output buffer must not deadlock the parent, which
    /// is why the capture is a file and not a pipe.
    #[cfg(unix)]
    #[test]
    fn a_talkative_child_does_not_wedge_the_parent() {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("yes 0123456789abcdef | head -c 400000; echo 'dyadic: pass'");
        let outcome = run_isolated(command, Duration::from_secs(20)).unwrap();
        assert!(matches!(outcome, Isolated::Passed { .. }), "{outcome:?}");
    }

    #[test]
    fn a_verdict_is_read_the_way_replay_writes_it() {
        assert_eq!(
            read_verdict("dyadic: pass checkpoints=5 proofs=1", Some(0), None),
            Isolated::Passed {
                checkpoints: 5,
                proofs: 1
            }
        );
        assert_eq!(
            read_verdict("rational: fail Crash: overflow at x.rs:1", Some(1), None),
            Isolated::Failed {
                kind: "Crash".to_owned(),
                message: "overflow at x.rs:1".to_owned(),
            }
        );
        // A signal outranks anything the child managed to print.
        assert_eq!(
            read_verdict("dyadic: pass", None, Some(11)),
            Isolated::Signaled { signal: 11 }
        );
        // Not a verdict: reported as it arrived.
        assert!(matches!(
            read_verdict("error while loading shared libraries", Some(127), None),
            Isolated::Unreadable { .. }
        ));
    }
}
