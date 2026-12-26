use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::process::{ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use nix::libc;

use super::pipe::{io_result, nonblocking, ready};
use super::{OWNED_DRAIN_IDLE, Placement, Running, Supervisor, TICK};

/// For a child whose input or output has ended.
const EXIT_LIMIT: Duration = Duration::from_secs(5);
/// For a child that is no longer wanted.
const EXIT_GRACE: Duration = Duration::from_millis(250);

/// A probe that answers requests on its stdin, one at a time. Its stderr is
/// discarded, so the child can only ever wait for the pipe being served here.
/// Dropping it stops the child's process group.
pub(crate) struct Conversation<'a> {
    requests: Option<ChildStdin>,
    replies: ChildStdout,
    running: Running<'a>,
    /// Set once the child is collected, after which it cannot be polled.
    ended: Option<ExitStatus>,
    /// How long the child has kept its pipes waiting since the last request or
    /// output. Counted in ticks, so that a suspended dots adds nothing.
    idle: Duration,
    pub(super) idle_limit: Duration,
}

impl Supervisor<'_> {
    pub(crate) fn converse(&self, mut command: Command) -> io::Result<Conversation<'_>> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut running = self.spawn(command, Placement::Probe, false)?;
        let requests = running.child.stdin.take().unwrap();
        let replies = running.child.stdout.take().unwrap();
        nonblocking(requests.as_raw_fd())?;
        nonblocking(replies.as_raw_fd())?;
        Ok(Conversation {
            requests: Some(requests),
            replies,
            running,
            ended: None,
            idle: Duration::ZERO,
            idle_limit: OWNED_DRAIN_IDLE,
        })
    }
}

impl Conversation<'_> {
    /// Close the input, and report whether the child then exited successfully
    /// without further output.
    pub(crate) fn finish(mut self) -> io::Result<bool> {
        self.requests = None;
        let quiet = self.complete(EXIT_LIMIT)?;
        if self.cancelled() {
            return Err(cancelled());
        }
        Ok(quiet && self.ended.is_some_and(|status| status.success()))
    }

    /// Discard further output until the child is collected, as other probes
    /// do, and report whether there was none. Only this learns of an interrupt
    /// typed at a child that had taken the terminal, and records the status it
    /// chose to exit with. Cancellation brings its own deadline.
    fn complete(&mut self, limit: Duration) -> io::Result<bool> {
        let start = Instant::now();
        let mut bytes = [0; 8192];
        let mut quiet = true;
        let mut drained = false;
        while self.ended.is_none() {
            self.ended = self.running.poll(drained, false)?;
            if self.ended.is_none() && start.elapsed() >= limit && !self.cancelled() {
                return Err(timed_out("the command did not exit"));
            }
            if drained {
                std::thread::sleep(TICK);
                continue;
            }
            match io_result(self.replies.read(&mut bytes))? {
                Some(0) => drained = true,
                Some(_) => {
                    quiet = false;
                    self.running.output_progress();
                }
                None => {
                    ready(self.replies.as_raw_fd(), libc::POLLIN, TICK)?;
                }
            }
        }
        Ok(quiet)
    }

    fn cancelled(&self) -> bool {
        self.running.supervisor.cancelled()
    }

    fn check(&mut self) -> io::Result<()> {
        if self.cancelled() {
            self.complete(EXIT_LIMIT)?;
            return Err(cancelled());
        }
        Ok(())
    }

    fn wait(&mut self, fd: libc::c_int, events: libc::c_short) -> io::Result<()> {
        self.ended = self.running.poll(false, false)?;
        if self.ended.is_none() && !ready(fd, events, TICK)? {
            self.idle += TICK;
            // A child that took the terminal may be waiting for its user.
            if self.idle >= self.idle_limit && self.running.terminal.is_none() {
                return Err(timed_out("the command did not answer"));
            }
        }
        Ok(())
    }
}

/// Not `Interrupted`, which `Read` and `Write` helpers retry forever.
fn cancelled() -> io::Error {
    io::Error::other("dots run was cancelled")
}

fn timed_out(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, message)
}

impl Read for Conversation<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            self.check()?;
            if self.ended.is_some() || bytes.is_empty() {
                return Ok(0);
            }
            match io_result(self.replies.read(bytes))? {
                Some(0) => {
                    self.requests = None;
                    self.complete(EXIT_LIMIT)?;
                }
                Some(count) => {
                    self.running.output_progress();
                    self.idle = Duration::ZERO;
                    return Ok(count);
                }
                None => self.wait(self.replies.as_raw_fd(), libc::POLLIN)?,
            }
        }
    }
}

impl Write for Conversation<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            self.check()?;
            let Some(requests) = self.requests.as_mut().filter(|_| self.ended.is_none()) else {
                return Err(io::ErrorKind::BrokenPipe.into());
            };
            let fd = requests.as_raw_fd();
            match io_result(requests.write(bytes)) {
                Ok(Some(count)) => {
                    self.idle = Duration::ZERO;
                    return Ok(count);
                }
                Ok(None) => self.wait(fd, libc::POLLOUT)?,
                Err(error) => {
                    self.requests = None;
                    self.complete(EXIT_LIMIT)?;
                    return Err(error);
                }
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Conversation<'_> {
    fn drop(&mut self) {
        // An abandoned reply can be the first sign of an interrupt, so leave
        // the child a moment to exit by itself.
        self.requests = None;
        let _ = self.complete(EXIT_GRACE);
    }
}
