//! The one detector of main-thread stalls. A scheduler job beats on the main
//! thread while a window is in view, and counts how late each beat ran. The
//! resource monitor reads that lateness as stall share. A dedicated thread
//! watches the beat and samples the process while a UI stall is happening,
//! before a restart erases the blocked stacks; it works even if GPUI's
//! workers stall. A hidden app's timers are throttled by the system, so both
//! sleep while no window is in view.
use crate::schedule::{self, Next, Rule};
use gpui::{App, Global};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// How often the main thread beats.
const BEAT: Duration = Duration::from_millis(500);

enum Control {
    /// A window is in view: watch for a stalled beat.
    Arm,
    Disarm,
    Stop,
}

/// Beats since the monitor last asked, as time spent late.
#[derive(Default)]
struct Lateness(Duration);
impl Global for Lateness {}

/// How late the main thread's beats ran since this was last called. A beat
/// that is late by a few frames is the main thread being busy, not a stall.
pub(crate) fn take_lateness(cx: &mut App) -> Duration {
    std::mem::take(&mut cx.default_global::<Lateness>().0)
}

pub(crate) fn start(directory: PathBuf, cx: &mut App) {
    let epoch = Instant::now();
    let heartbeat = Arc::new(AtomicU64::new(0));
    let beat = heartbeat.clone();
    let (control, controlled) = mpsc::channel();
    let arm = control.clone();
    let mut armed = false;
    schedule::every_app(cx, BEAT, Rule::Always, move |cx, tick| {
        if !tick.visibility.is_visible() {
            if std::mem::take(&mut armed) {
                arm.send(Control::Disarm).ok();
            }
            take_lateness(cx);
            return Next::Idle;
        }
        beat.store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
        if !std::mem::replace(&mut armed, true) {
            arm.send(Control::Arm).ok();
        } else if tick.late > Duration::from_millis(100) {
            cx.default_global::<Lateness>().0 += tick.late;
        }
        Next::Every
    });
    cx.on_app_quit(move |_| {
        let _ = control.send(Control::Stop);
        async {}
    })
    .detach();
    #[cfg(target_os = "macos")]
    sampler::spawn(directory, epoch, heartbeat, controlled);
    #[cfg(not(target_os = "macos"))]
    drop((directory, controlled));
}

/// `sample` is macOS's.
#[cfg(target_os = "macos")]
mod sampler {
    use super::Control;
    use std::{
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
            mpsc,
        },
        time::{Duration, Instant},
    };

    const PERIOD: Duration = Duration::from_secs(1);
    const STALL: Duration = Duration::from_secs(5);
    const COOLDOWN: Duration = Duration::from_secs(60);
    const MAX_REPORTS: usize = 5;

    pub(super) fn spawn(
        directory: PathBuf,
        epoch: Instant,
        heartbeat: Arc<AtomicU64>,
        controlled: mpsc::Receiver<Control>,
    ) {
        if let Err(error) = std::thread::Builder::new()
            .name("ui-watchdog".into())
            .spawn(move || {
                let mut watch = Watch::default();
                let mut armed = false;
                loop {
                    let message = if armed {
                        match controlled.recv_timeout(PERIOD) {
                            Ok(message) => Some(message),
                            Err(mpsc::RecvTimeoutError::Timeout) => None,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    } else {
                        match controlled.recv() {
                            Ok(message) => Some(message),
                            Err(_) => return,
                        }
                    };
                    let now = epoch.elapsed();
                    match message {
                        Some(Control::Stop) => return,
                        Some(Control::Arm) => {
                            armed = true;
                            watch.resume(now);
                        }
                        Some(Control::Disarm) => armed = false,
                        None => {
                            let beat = Duration::from_millis(heartbeat.load(Ordering::Relaxed));
                            if watch.poll(now, beat) {
                                capture(&directory);
                            }
                        }
                    }
                }
            })
        {
            eprintln!("Could not start UI watchdog: {error}");
        }
    }

    #[derive(Default)]
    struct Watch {
        polled: Duration,
        captured: Option<Duration>,
        heartbeat: Option<Duration>,
        /// One report per stall; a resumed heartbeat arms the watchdog again.
        reported: bool,
        /// When a window last came into view. The main thread had no reason to
        /// beat before that.
        resumed: Duration,
    }
    impl Watch {
        /// A window came into view: beats from before do not count as a stall.
        fn resume(&mut self, now: Duration) {
            self.resumed = now;
            self.polled = now;
            self.heartbeat = None;
            self.reported = false;
        }
        fn poll(&mut self, now: Duration, heartbeat: Duration) -> bool {
            let paused = now.saturating_sub(self.polled) > PERIOD * 3;
            self.polled = now;
            if self.heartbeat != Some(heartbeat) {
                self.heartbeat = Some(heartbeat);
                self.reported = false;
            }
            if paused {
                // After system sleep, give the main thread a chance to resume.
                self.reported = true;
            }
            let last = heartbeat.max(self.resumed);
            if !self.reported
                && now.saturating_sub(last) >= STALL
                && self
                    .captured
                    .is_none_or(|at| now.saturating_sub(at) >= COOLDOWN)
            {
                self.captured = Some(now);
                self.reported = true;
                return true;
            }
            false
        }
    }

    fn capture(directory: &Path) {
        capture_with(directory, |path| {
            std::process::Command::new("/usr/bin/sample")
                .args([
                    std::process::id().to_string(),
                    "2".into(),
                    "10".into(),
                    "-file".into(),
                ])
                .arg(path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
        });
    }

    fn capture_with(
        directory: &Path,
        sample: impl FnOnce(&Path) -> std::io::Result<std::process::ExitStatus>,
    ) {
        let result = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(directory)?;
            let mut reports = std::fs::read_dir(directory)?
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with("ui-hang-"))
                        && path.extension().is_some_and(|ext| ext == "txt")
                })
                .collect::<Vec<_>>();
            reports.sort();
            let keep = reports.len().saturating_sub(MAX_REPORTS - 1);
            for path in reports.into_iter().take(keep) {
                let _ = std::fs::remove_file(path);
            }
            let path = directory.join(format!(
                "ui-hang-{}-{}.txt",
                chrono::Local::now().format("%Y%m%d-%H%M%S"),
                std::process::id()
            ));
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            let status = sample(&path)?;
            if !status.success() {
                let _ = std::fs::remove_file(&path);
                return Err(std::io::Error::other(format!(
                    "sample exited with {status}"
                )));
            }
            eprintln!(
                "UI stalled for at least {}s; saved {}",
                STALL.as_secs(),
                path.display()
            );
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("Could not sample UI stall: {error}");
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        fn seconds(value: u64) -> Duration {
            Duration::from_secs(value)
        }

        #[test]
        fn healthy_heartbeats_do_not_capture_and_a_stall_is_sampled_once() {
            let mut watch = Watch::default();
            for time in 1..10 {
                assert!(!watch.poll(seconds(time), seconds(time)));
            }
            for time in 10..14 {
                assert!(!watch.poll(seconds(time), seconds(9)));
            }
            assert!(watch.poll(seconds(14), seconds(9)));
            for time in 15..100 {
                assert!(!watch.poll(seconds(time), seconds(9)));
            }
            assert!(!watch.poll(seconds(100), seconds(100)));
            for time in 101..105 {
                assert!(!watch.poll(seconds(time), seconds(100)));
            }
            assert!(watch.poll(seconds(105), seconds(100)));
        }

        #[test]
        fn a_stale_beat_from_before_the_app_was_hidden_is_not_a_stall() {
            let mut watch = Watch::default();
            for time in 1..5 {
                assert!(!watch.poll(seconds(time), seconds(time)));
            }
            // The window is hidden for ten minutes and the main thread's timers
            // are throttled; the last beat is far in the past when it returns.
            watch.resume(seconds(600));
            for time in 601..605 {
                assert!(!watch.poll(seconds(time), seconds(4)), "at {time}s");
            }
            assert!(
                watch.poll(seconds(605), seconds(4)),
                "a main thread that never beats after the return is a stall"
            );
            assert!(!watch.poll(seconds(606), seconds(606)));
        }

        #[test]
        fn sleep_and_repeated_short_stalls_do_not_flood_reports() {
            let mut watch = Watch::default();
            assert!(!watch.poll(seconds(1), seconds(1)));
            assert!(!watch.poll(seconds(600), seconds(1)));
            assert!(!watch.poll(seconds(601), seconds(601)));
            for time in 602..606 {
                assert!(!watch.poll(seconds(time), seconds(601)));
            }
            assert!(watch.poll(seconds(606), seconds(601)));
            assert!(!watch.poll(seconds(607), seconds(607)));
            for time in 608..666 {
                assert!(!watch.poll(seconds(time), seconds(607)));
            }
            assert!(watch.poll(seconds(666), seconds(607)));
        }

        #[test]
        fn a_stall_report_is_private_and_only_the_newest_five_are_kept() {
            let directory = std::env::temp_dir().join(format!(
                "monocode-watchdog-test-{}",
                monocode_core::util::ids::new_id()
            ));
            std::fs::create_dir_all(&directory).unwrap();
            for i in 0..MAX_REPORTS {
                std::fs::write(
                    directory.join(format!("ui-hang-20000101-00000{i}.txt")),
                    "old report",
                )
                .unwrap();
            }
            let other = directory.join("unrelated.txt");
            std::fs::write(&other, "keep").unwrap();
            capture_with(&directory, |path| {
                std::fs::write(path, "Call graph:\n")?;
                Ok(std::os::unix::process::ExitStatusExt::from_raw(0))
            });
            let reports = std::fs::read_dir(&directory)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("ui-hang-")
                })
                .collect::<Vec<_>>();
            assert_eq!(reports.len(), MAX_REPORTS);
            let report = reports
                .iter()
                .find(|path| {
                    !path
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("ui-hang-2000")
                })
                .expect("watchdog did not save a stack sample");
            let sample = std::fs::read_to_string(report).unwrap();
            assert!(
                sample.contains("Call graph:"),
                "missing stack sample: {sample}"
            );
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(report).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep");
            std::fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn a_failed_sample_leaves_no_empty_report() {
            let directory = std::env::temp_dir().join(format!(
                "monocode-watchdog-test-{}",
                monocode_core::util::ids::new_id()
            ));
            capture_with(&directory, |_| {
                Ok(std::os::unix::process::ExitStatusExt::from_raw(1 << 8))
            });
            assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
            std::fs::remove_dir_all(&directory).unwrap();
        }
    }
}
