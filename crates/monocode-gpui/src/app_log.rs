//! Keeps GPUI's own warnings. GPUI reports failed draws, stalled frames and
//! display link restarts through the `log` crate, and without a logger those
//! reports were dropped, so a window that stopped repainting left no trace.
//! Warnings from every crate, plus the macOS window's info lines, go to
//! `gpui.log` in the platform's log directory.
use std::{
    collections::HashMap,
    ffi::OsString,
    fs::{File, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};

const MAX_BYTES: u64 = 4 * 1024 * 1024;
/// A failing draw logs every frame; keep one line per message per period.
const REPEAT: Duration = Duration::from_secs(1);

struct FileLog {
    path: PathBuf,
    state: Mutex<State>,
}

struct State {
    file: Option<File>,
    recent: HashMap<String, (Instant, u32)>,
}

#[derive(Clone, Copy)]
enum Os {
    Mac,
    Windows,
    Other,
}

impl Os {
    const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Mac
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Other
        }
    }
}

fn log_dir(
    os: Os,
    home: Option<PathBuf>,
    local_app_data: Option<OsString>,
    xdg_state_home: Option<OsString>,
) -> Option<PathBuf> {
    match os {
        Os::Mac => Some(home?.join("Library/Logs/Monocode Native")),
        Os::Windows => {
            let base = local_app_data.filter(|value| !value.is_empty())?;
            Some(PathBuf::from(base).join("Monocode Native/Logs"))
        }
        Os::Other => {
            let base = match xdg_state_home.filter(|value| !value.is_empty()) {
                Some(base) => PathBuf::from(base),
                None => home?.join(".local/state"),
            };
            Some(base.join("monocode-native"))
        }
    }
}

pub(crate) fn init() {
    let Some(directory) = log_dir(
        Os::current(),
        monocode_core::util::env::home(),
        std::env::var_os("LOCALAPPDATA"),
        std::env::var_os("XDG_STATE_HOME"),
    ) else {
        return;
    };
    if std::fs::create_dir_all(&directory).is_err() {
        return;
    }
    let path = directory.join("gpui.log");
    rotate(&path);
    let logger = FileLog {
        state: Mutex::new(State {
            file: open(&path),
            recent: HashMap::new(),
        }),
        path,
    };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
        record_panics();
    }
}

/// A panic in an AppKit event handler cannot unwind into Objective-C, so the
/// process aborts and the crash report names only the event route. The panic
/// message goes to stderr, which a launched app does not keep: write it,
/// with where it happened and the stack, to `gpui.log` first.
fn record_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!(
            "{}",
            panic_report(info, &std::backtrace::Backtrace::force_capture())
        );
        previous(info);
    }));
}

fn panic_report(info: &std::panic::PanicHookInfo, backtrace: &impl std::fmt::Display) -> String {
    let message = info
        .payload()
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| info.payload().downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-text panic payload".into());
    let location = info
        .location()
        .map_or_else(|| "unknown location".into(), ToString::to_string);
    let thread = std::thread::current();
    let thread = thread.name().unwrap_or("unnamed");
    format!("panic on thread {thread} at {location}: {message}\n{backtrace}")
}

fn open(path: &PathBuf) -> Option<File> {
    OpenOptions::new().create(true).append(true).open(path).ok()
}

fn rotate(path: &PathBuf) {
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("log.1"));
    }
}

fn wanted(metadata: &log::Metadata) -> bool {
    metadata.level() <= log::Level::Warn
        || (metadata.level() <= log::Level::Info && metadata.target().starts_with("gpui_macos"))
}

impl log::Log for FileLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        wanted(metadata)
    }

    fn log(&self, record: &log::Record) {
        if !wanted(record.metadata()) {
            return;
        }
        let message = record.args().to_string();
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let now = Instant::now();
        let repeats = match state.recent.get_mut(&message) {
            Some((last, suppressed)) if now.duration_since(*last) < REPEAT => {
                *suppressed += 1;
                return;
            }
            Some((last, suppressed)) => {
                *last = now;
                std::mem::take(suppressed)
            }
            None => {
                if state.recent.len() > 256 {
                    state
                        .recent
                        .retain(|_, (last, _)| now.duration_since(*last) < REPEAT);
                }
                state.recent.insert(message.clone(), (now, 0));
                0
            }
        };
        if state
            .file
            .as_ref()
            .and_then(|file| file.metadata().ok())
            .is_some_and(|meta| meta.len() > MAX_BYTES)
        {
            state.file = None;
            rotate(&self.path);
            state.file = open(&self.path);
        }
        let Some(file) = state.file.as_mut() else {
            return;
        };
        let repeated = if repeats > 0 {
            format!(" (+{repeats} repeats)")
        } else {
            String::new()
        };
        let _ = writeln!(
            file,
            "{} {:<5} {}: {message}{repeated}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            record.level(),
            record.target(),
        );
    }

    fn flush(&self) {
        if let Ok(mut state) = self.state.lock()
            && let Some(file) = state.file.as_mut()
        {
            let _ = file.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_dir_follows_each_platform_convention() {
        let home = Some(PathBuf::from("/home/ada"));
        assert_eq!(
            log_dir(Os::Mac, home.clone(), None, None),
            Some(PathBuf::from("/home/ada/Library/Logs/Monocode Native"))
        );
        assert_eq!(
            log_dir(Os::Other, home.clone(), None, None),
            Some(PathBuf::from("/home/ada/.local/state/monocode-native"))
        );
        assert_eq!(
            log_dir(Os::Other, home.clone(), None, Some("/state".into())),
            Some(PathBuf::from("/state/monocode-native"))
        );
        assert_eq!(
            log_dir(Os::Windows, None, Some("C:\\Local".into()), None),
            Some(PathBuf::from("C:\\Local").join("Monocode Native/Logs"))
        );
        assert_eq!(log_dir(Os::Windows, home, None, None), None);
    }

    #[test]
    fn linux_log_dir_never_uses_the_macos_library_path() {
        let dir = log_dir(Os::Other, Some("/home/ada".into()), None, None).unwrap();
        assert!(!dir.starts_with("/home/ada/Library"));
    }
}
