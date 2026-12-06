//! One way to run a child process to completion: lowered priority, piped
//! output kept within a bound, and an optional deadline or cancel flag that
//! stops the child instead of waiting on it forever. A supervised child also
//! gets its own process group, so stopping it stops what it started, and a
//! place on the quit list.
//!
//! Every run blocks the calling thread until the child is gone: call it from
//! a worker, never from the UI thread.
use std::{
    ffi::OsStr,
    io::{Read, Write},
    path::Path,
    process::{Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// How often a cancel flag, or whether a supervised child has exited, is
/// checked while the child runs.
const CHECK_EVERY: Duration = Duration::from_millis(50);

/// How much of one output stream to keep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    All,
    /// The first bytes. A child that writes more is stopped, and the output
    /// is marked truncated.
    Head(usize),
    /// The last bytes; the rest is read and dropped.
    Tail(usize),
    /// Not even a pipe.
    Nothing,
}

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// An output outgrew its `Keep::Head` bound and the child was stopped.
    pub truncated: bool,
}

impl Output {
    /// What the child said about a failure: stderr, else stdout, trimmed.
    pub fn complaint(&self) -> String {
        let stderr = String::from_utf8_lossy(&self.stderr);
        if !stderr.trim().is_empty() {
            return stderr.trim().to_owned();
        }
        String::from_utf8_lossy(&self.stdout).trim().to_owned()
    }
}

#[derive(Debug)]
pub enum Failure {
    Start(std::io::Error),
    Wait(std::io::Error),
    TimedOut,
    Cancelled,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Start(error) | Self::Wait(error) => error.fmt(f),
            Self::TimedOut => f.write_str("timed out"),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}

pub struct Run<'a> {
    command: Command,
    input: Option<Vec<u8>>,
    deadline: Option<Duration>,
    cancel: Option<&'a AtomicBool>,
    stdout: Keep,
    stderr: Keep,
    supervised: bool,
    truncate_at_deadline: bool,
}

impl<'a> Run<'a> {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            command: Command::new(program),
            input: None,
            deadline: None,
            cancel: None,
            stdout: Keep::All,
            stderr: Keep::All,
            supervised: false,
            truncate_at_deadline: false,
        }
    }

    /// `new` with the PATH and identity a login terminal would give it.
    pub fn gui(program: impl AsRef<OsStr>) -> Self {
        let mut run = Self::new(program);
        crate::util::env::apply_gui_env(&mut run.command);
        run
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.command.arg(arg);
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command.args(args);
        self
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.command.env(key, value);
        self
    }

    pub fn env_remove(mut self, key: impl AsRef<OsStr>) -> Self {
        self.command.env_remove(key);
        self
    }

    pub fn current_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.command.current_dir(dir);
        self
    }

    /// For callers that configure the command through their own helpers
    /// (an account profile, provider settings).
    pub fn command_mut(&mut self) -> &mut Command {
        &mut self.command
    }

    /// Bytes written to the child's stdin; without them stdin is empty.
    pub fn input(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.input = Some(bytes.into());
        self
    }

    pub fn deadline(mut self, after: Duration) -> Self {
        self.deadline = Some(after);
        self
    }

    pub fn cancel(mut self, cancel: Option<&'a AtomicBool>) -> Self {
        self.cancel = cancel;
        self
    }

    /// At the deadline, stop the child and return what it printed so far,
    /// marked truncated, instead of failing.
    pub fn truncate_at_deadline(mut self) -> Self {
        self.truncate_at_deadline = true;
        self
    }

    pub fn stdout(mut self, keep: Keep) -> Self {
        self.stdout = keep;
        self
    }

    pub fn stderr(mut self, keep: Keep) -> Self {
        self.stderr = keep;
        self
    }

    /// Its own process group, stopped as a whole as soon as the child exits
    /// or is stopped, and on the quit list.
    pub fn supervised(mut self) -> Self {
        self.supervised = true;
        self
    }

    /// Start a supervised child for a caller that converses with it over
    /// piped stdin and stdout; stderr is dropped. The registration keeps it on
    /// the quit list until it drops.
    pub(crate) fn spawn_piped(
        mut self,
    ) -> Result<(std::process::Child, crate::process::Registration), Failure> {
        self.command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        crate::process::isolate(&mut self.command);
        #[cfg(test)]
        SPAWNED.with(|spawned| spawned.set(spawned.get() + 1));
        let child = self.command.spawn().map_err(Failure::Start)?;
        let registration = crate::process::register(child.id(), None);
        Ok((child, registration))
    }

    pub fn run_blocking(self) -> Result<Output, Failure> {
        self.run_blocking_tracked(|_| ())
    }

    #[cfg(test)]
    pub(crate) fn into_prepared_command(mut self) -> Command {
        if self.supervised {
            crate::process::isolate(&mut self.command);
        } else {
            #[cfg(unix)]
            {
                self.command = crate::util::env::wrap_background_command(self.command);
            }
            #[cfg(not(unix))]
            {
                crate::process::configure_child(&mut self.command);
            }
        }
        self.command
    }

    /// `run_blocking`, holding what `track` returns for the child's pid
    /// until the child is gone.
    pub fn run_blocking_tracked<G>(
        mut self,
        track: impl FnOnce(u32) -> G,
    ) -> Result<Output, Failure> {
        let pipe = |keep: Keep| {
            if keep == Keep::Nothing {
                Stdio::null()
            } else {
                Stdio::piped()
            }
        };
        if self.supervised {
            crate::process::isolate(&mut self.command);
        } else {
            #[cfg(unix)]
            {
                self.command = crate::util::env::wrap_background_command(self.command);
            }
            #[cfg(not(unix))]
            {
                crate::process::configure_child(&mut self.command);
            }
        }
        self.command
            .stdin(if self.input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(pipe(self.stdout))
            .stderr(pipe(self.stderr));
        #[cfg(test)]
        SPAWNED.with(|spawned| spawned.set(spawned.get() + 1));
        let mut child = self.command.spawn().map_err(Failure::Start)?;
        let _registration = self
            .supervised
            .then(|| crate::process::register(child.id(), None));
        let _tracked = track(child.id());
        let writer = match (self.input.take(), child.stdin.take()) {
            (Some(bytes), Some(mut stdin)) => Some(thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            })),
            _ => None,
        };
        let (events, received) = mpsc::channel();
        let mut stdout = child
            .stdout
            .take()
            .map(|pipe| Reader::spawn(pipe, self.stdout, Stream::Stdout, events.clone()));
        let mut stderr = child
            .stderr
            .take()
            .map(|pipe| Reader::spawn(pipe, self.stderr, Stream::Stderr, events));
        let started = Instant::now();
        let limit = Limit {
            deadline: self.deadline.map(|after| started + after),
            cancel: self.cancel,
        };
        let mut open = stdout.is_some() as usize + stderr.is_some() as usize;
        let mut truncated = false;
        let mut stop = None;
        let mut exited = None;
        while open > 0 && stop.is_none() {
            let watch_leader = self.supervised && exited.is_none();
            if watch_leader {
                if let Ok(Some(status)) = child.try_wait() {
                    // What the leader left running (an MCP server, a helper)
                    // would hold the pipes open until it exits by itself.
                    exited = Some(status);
                    crate::process::terminate(&mut child);
                }
            }
            let slice = match limit.slice() {
                slice if watch_leader => {
                    Some(slice.map_or(CHECK_EVERY, |slice| slice.min(CHECK_EVERY)))
                }
                slice => slice,
            };
            let event = match slice {
                None => received.recv().ok(),
                Some(slice) => match received.recv_timeout(slice) {
                    Ok(event) => Some(event),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        stop = limit.reached();
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => None,
                },
            };
            match event {
                Some(Event::Closed(stream)) => {
                    open -= 1;
                    match stream {
                        Stream::Stdout => stdout.as_mut().map(Reader::close),
                        Stream::Stderr => stderr.as_mut().map(Reader::close),
                    };
                }
                Some(Event::Overflowed(stream, kept)) => {
                    truncated = true;
                    let reader = match stream {
                        Stream::Stdout => stdout.as_mut(),
                        Stream::Stderr => stderr.as_mut(),
                    };
                    if let Some(reader) = reader {
                        reader.kept = Some(kept);
                    }
                    stop = Some(Stop::Truncated);
                }
                None => open = 0,
            }
        }
        let status = match stop {
            Some(stop) => {
                crate::process::terminate(&mut child);
                match stop {
                    Stop::TimedOut if self.truncate_at_deadline => {
                        truncated = true;
                        // The readers reach the end of what was printed once
                        // the child is gone, unless something it started
                        // still holds a pipe.
                        let grace = Instant::now() + Duration::from_secs(1);
                        while open > 0 {
                            let left = grace.saturating_duration_since(Instant::now());
                            match received.recv_timeout(left) {
                                Ok(Event::Closed(stream)) => match stream {
                                    Stream::Stdout => stdout.as_mut().map(Reader::close),
                                    Stream::Stderr => stderr.as_mut().map(Reader::close),
                                },
                                Ok(Event::Overflowed(stream, kept)) => match stream {
                                    Stream::Stdout => stdout.as_mut(),
                                    Stream::Stderr => stderr.as_mut(),
                                }
                                .map(|reader| reader.kept = Some(kept)),
                                Err(_) => break,
                            };
                            open -= 1;
                        }
                        child.try_wait().map_err(Failure::Wait)?
                    }
                    Stop::TimedOut => return Err(Failure::TimedOut),
                    Stop::Cancelled => return Err(Failure::Cancelled),
                    Stop::Truncated => child.try_wait().map_err(Failure::Wait)?,
                }
            }
            None => match limit.wait(&mut child) {
                Ok(status) => {
                    if self.supervised && exited.is_none() {
                        // Clear whatever the leader left running in its group.
                        crate::process::terminate(&mut child);
                    }
                    Some(status)
                }
                Err(failure) => {
                    crate::process::terminate(&mut child);
                    return Err(failure);
                }
            },
        };
        let status = match status {
            Some(status) => status,
            None => child.wait().map_err(Failure::Wait)?,
        };
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        Ok(Output {
            status,
            stdout: stdout.map(Reader::finish).unwrap_or_default(),
            stderr: stderr.map(Reader::finish).unwrap_or_default(),
            truncated,
        })
    }
}

#[cfg(test)]
thread_local! {
    static SPAWNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Children this thread has started, so tests can count the processes an
/// operation costs.
#[cfg(test)]
pub(crate) fn spawned() -> usize {
    SPAWNED.with(std::cell::Cell::get)
}

enum Stop {
    TimedOut,
    Cancelled,
    Truncated,
}

struct Limit<'a> {
    deadline: Option<Instant>,
    cancel: Option<&'a AtomicBool>,
}

impl Limit<'_> {
    /// How long to block before looking at the deadline and cancel flag
    /// again, or `None` to block until the child is done.
    fn slice(&self) -> Option<Duration> {
        let until_deadline = self
            .deadline
            .map(|at| at.saturating_duration_since(Instant::now()));
        match (until_deadline, self.cancel) {
            (None, None) => None,
            (Some(left), None) => Some(left),
            (left, Some(_)) => Some(left.map_or(CHECK_EVERY, |left| left.min(CHECK_EVERY))),
        }
    }

    fn reached(&self) -> Option<Stop> {
        if self
            .cancel
            .is_some_and(|cancel| cancel.load(Ordering::Acquire))
        {
            return Some(Stop::Cancelled);
        }
        self.deadline
            .is_some_and(|at| Instant::now() >= at)
            .then_some(Stop::TimedOut)
    }

    /// The child has closed its pipes; it normally exits right after.
    fn wait(&self, child: &mut std::process::Child) -> Result<ExitStatus, Failure> {
        if self.slice().is_none() {
            return child.wait().map_err(Failure::Wait);
        }
        let mut pause = Duration::from_millis(1);
        loop {
            if let Some(status) = child.try_wait().map_err(Failure::Wait)? {
                return Ok(status);
            }
            match self.reached() {
                Some(Stop::Cancelled) => return Err(Failure::Cancelled),
                Some(_) => return Err(Failure::TimedOut),
                None => {}
            }
            thread::sleep(pause.min(self.slice().unwrap_or(pause)));
            pause = (pause * 2).min(Duration::from_millis(20));
        }
    }
}

#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

enum Event {
    Closed(Stream),
    /// The `Keep::Head` bytes. The reader stops reading but holds the pipe
    /// until released, so the child cannot run on past its bound unseen.
    Overflowed(Stream, Vec<u8>),
}

struct Reader {
    handle: Option<thread::JoinHandle<Vec<u8>>>,
    release: Option<mpsc::Sender<()>>,
    kept: Option<Vec<u8>>,
    closed: bool,
}

impl Reader {
    fn spawn(
        mut pipe: impl Read + Send + 'static,
        keep: Keep,
        stream: Stream,
        events: mpsc::Sender<Event>,
    ) -> Self {
        let (release, released) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            let mut kept = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let read = match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => &chunk[..read],
                };
                match keep {
                    Keep::All | Keep::Nothing => kept.extend_from_slice(read),
                    Keep::Head(limit) => {
                        let room = limit.saturating_sub(kept.len());
                        kept.extend_from_slice(&read[..read.len().min(room)]);
                        if read.len() > room {
                            let _ = events.send(Event::Overflowed(stream, kept));
                            let _ = released.recv();
                            return Vec::new();
                        }
                    }
                    Keep::Tail(limit) => {
                        kept.extend_from_slice(read);
                        if kept.len() > limit {
                            kept.drain(..kept.len() - limit);
                        }
                    }
                }
            }
            let _ = events.send(Event::Closed(stream));
            kept
        });
        Self {
            handle: Some(handle),
            release: Some(release),
            kept: None,
            closed: false,
        }
    }

    fn close(&mut self) {
        self.closed = true;
    }

    /// What the stream kept. A stream that never closed (a stopped child's
    /// descendant can still hold the pipe) is left to its thread, which ends
    /// when that descendant does.
    fn finish(mut self) -> Vec<u8> {
        drop(self.release.take());
        if let Some(kept) = self.kept.take() {
            return kept;
        }
        match self.handle.take() {
            Some(handle) if self.closed => handle.join().unwrap_or_default(),
            _ => Vec::new(),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh<'a>(script: &str) -> Run<'a> {
        Run::new("/bin/sh").args(["-c", script])
    }

    fn alive(pid: i32) -> bool {
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[test]
    fn a_hung_child_is_stopped_at_its_deadline_with_what_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let started = Instant::now();
        let result = sh(&format!(
            "sleep 30 & echo $$ $! > '{}'; wait",
            pids.display()
        ))
        .supervised()
        .deadline(Duration::from_millis(300))
        .run_blocking();
        assert!(matches!(result, Err(Failure::TimedOut)), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
        let pids = std::fs::read_to_string(pids).unwrap();
        for pid in pids.split_whitespace() {
            let pid: i32 = pid.parse().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while alive(pid) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(!alive(pid), "{pid} survived the deadline");
        }
    }

    #[test]
    fn a_supervised_run_ends_with_its_child_and_stops_what_it_left_running() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let output = sh(&format!(
            "sleep 30 & echo $! > '{}'; echo done",
            pid.display()
        ))
        .supervised()
        .deadline(Duration::from_secs(20))
        .run_blocking()
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"done\n");
        let pid: i32 = std::fs::read_to_string(pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!alive(pid), "{pid} outlived the run");
    }

    #[test]
    fn a_child_truncated_at_its_deadline_keeps_what_it_printed() {
        let started = Instant::now();
        let output = sh("echo early; exec sleep 30")
            .deadline(Duration::from_millis(300))
            .truncate_at_deadline()
            .run_blocking()
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(output.truncated);
        assert_eq!(output.stdout, b"early\n");
    }

    #[test]
    fn a_cancelled_child_is_stopped() {
        let cancel = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Release);
            });
            let result = sh("sleep 30").cancel(Some(&cancel)).run_blocking();
            assert!(matches!(result, Err(Failure::Cancelled)), "{result:?}");
        });
    }

    #[test]
    fn output_past_its_bound_stops_the_child_instead_of_buffering_it() {
        let dir = tempfile::tempdir().unwrap();
        let finished = dir.path().join("finished");
        let output = sh(&format!(
            "head -c 4000000 /dev/zero; touch '{}'",
            finished.display()
        ))
        .stdout(Keep::Head(1000))
        .run_blocking()
        .unwrap();
        assert!(output.truncated);
        assert_eq!(output.stdout.len(), 1000);
        assert!(!output.status.success());
        assert!(!finished.exists(), "the child ran to completion");
    }

    #[test]
    fn a_tail_keeps_the_end_and_input_reaches_the_child() {
        let before = spawned();
        let output = sh("cat; printf done; echo oops >&2; exit 3")
            .input("x".repeat(100_000))
            .stdout(Keep::Tail(6))
            .run_blocking()
            .unwrap();
        assert_eq!(output.stdout, b"xxdone");
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.complaint(), "oops");
        assert!(!output.truncated);
        assert_eq!(spawned(), before + 1);
    }

    #[test]
    fn non_supervised_run_sets_background_priority_and_reports_missing_binary() {
        let output = sh("ps -o nice= -p $$").run_blocking().unwrap();
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let niceness: i32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!(niceness >= 10, "expected nice >= 10, got {niceness}");

        let err = Run::new("monocode-missing-binary-run-test")
            .run_blocking()
            .unwrap_err();
        assert!(
            matches!(err, Failure::Start(ref io) if io.kind() == std::io::ErrorKind::NotFound),
            "{err:?}"
        );
    }
}
