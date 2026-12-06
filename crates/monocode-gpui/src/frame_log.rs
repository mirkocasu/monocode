//! A frame readout for profiling: launched with `MONOCODE_FRAME_LOG=<file>`,
//! the app appends one line per second it drew anything or woke the main
//! thread for more than this readout, so you can see how many frames streaming
//! or scrolling costs, which views keep asking for them, and what keeps an
//! idle app awake.
//! `open --env MONOCODE_FRAME_LOG=/tmp/monocode-frames.log "Monocode Native.app"`
//!
//! - `fps`: draws per second, split into `layout` (content changed),
//!   `paint` (only animation steps), `live` (live paint alone, no view
//!   rendered) and `refresh` (whole-window redraws).
//! - `wake`: times work was queued for the main thread, drawing or not; one
//!   of them is this readout's own timer.
//! - `draw`: average and slowest time inside GPUI's draw, in milliseconds.
//! - `main`: main-thread CPU over the second, the number to keep low.
//! - `views`: entity views rendered vs. cached ones reused.
//! - `by`: the views whose own `notify` caused frames, with frame counts.
//! - after `|`: counts the app adds with `gpui::frame_stats::count`.
use gpui::App;
use std::{
    io::Write,
    time::{Duration, Instant},
};

const PERIOD: Duration = Duration::from_secs(1);
const ORIGINS: usize = 6;

pub(crate) fn start(cx: &mut App) {
    let Some(path) = std::env::var_os("MONOCODE_FRAME_LOG") else {
        return;
    };
    gpui::frame_stats::enable();
    cx.spawn(async move |cx| {
        // The task runs on the main thread, so this is the thread to measure.
        let mut cpu = MainThreadCpu::new();
        let mut last = Instant::now();
        loop {
            cx.background_executor().timer(PERIOD).await;
            let stats = gpui::frame_stats::take();
            let now = Instant::now();
            let main = cpu.percent_since_last(now.duration_since(last));
            last = now;
            let Some(line) = format_line(&stats, main) else {
                continue;
            };
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                let _ = writeln!(file, "{line}");
            }
        }
    })
    .detach();
}

/// The readout's own timer wakes the main thread once each period.
const OWN_WAKEUPS: u32 = 1;

fn format_line(stats: &gpui::frame_stats::FrameStats, main: Option<f64>) -> Option<String> {
    if stats.frames == 0 && stats.wakeups <= OWN_WAKEUPS {
        return None;
    }
    let ms = |d: Duration| d.as_secs_f64() * 1000.;
    let average = ms(stats.draw_time) / f64::from(stats.frames.max(1));
    let by = stats
        .origins
        .iter()
        .take(ORIGINS)
        .map(|(name, frames)| format!("{name}={frames}"))
        .collect::<Vec<_>>()
        .join(" ");
    let counters = stats
        .counters
        .iter()
        .map(|(name, count)| format!(" {name}={count}"))
        .collect::<String>();
    let main = main.map_or_else(|| "?".into(), |main| format!("{main:.1}%"));
    Some(format!(
        "{} fps={} layout={} paint={} live={} refresh={} wake={} \
         draw={average:.2}/{:.2}ms busy={:.1}% main={main} views={}/{} by: {by}{}",
        chrono::Local::now().format("%H:%M:%S"),
        stats.frames,
        stats.layout_frames,
        stats.paint_frames,
        stats.live_frames,
        stats.refresh_frames,
        stats.wakeups,
        ms(stats.max_draw),
        100. * stats.draw_time.as_secs_f64() / PERIOD.as_secs_f64(),
        stats.views_rendered,
        stats.views_reused,
        if counters.is_empty() {
            String::new()
        } else {
            format!(" |{counters}")
        },
    ))
}

/// CPU time of the thread that created it, read through Mach.
struct MainThreadCpu {
    #[cfg(target_os = "macos")]
    thread: libc::mach_port_t,
    last: Option<Duration>,
}

impl MainThreadCpu {
    fn new() -> Self {
        let mut cpu = Self {
            // SAFETY: names the calling thread's Mach port without taking a
            // new right, so there is nothing to deallocate.
            #[cfg(target_os = "macos")]
            thread: unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) },
            last: None,
        };
        cpu.last = cpu.used();
        cpu
    }

    fn percent_since_last(&mut self, wall: Duration) -> Option<f64> {
        let used = self.used()?;
        let previous = self.last.replace(used)?;
        let busy = used.saturating_sub(previous);
        Some(100. * busy.as_secs_f64() / wall.as_secs_f64().max(f64::EPSILON))
    }

    #[cfg(target_os = "macos")]
    fn used(&self) -> Option<Duration> {
        let mut info = std::mem::MaybeUninit::<libc::thread_basic_info>::zeroed();
        let mut count = libc::THREAD_BASIC_INFO_COUNT;
        // SAFETY: the buffer is a thread_basic_info and `count` its size in
        // integers, which is what THREAD_BASIC_INFO fills.
        let status = unsafe {
            libc::thread_info(
                self.thread,
                libc::THREAD_BASIC_INFO as u32,
                info.as_mut_ptr().cast(),
                &mut count,
            )
        };
        if status != libc::KERN_SUCCESS {
            return None;
        }
        // SAFETY: a successful call initialized the struct.
        let info = unsafe { info.assume_init() };
        let time = |t: libc::time_value_t| {
            Duration::from_secs(t.seconds as u64) + Duration::from_micros(t.microseconds as u64)
        };
        Some(time(info.user_time) + time(info.system_time))
    }

    #[cfg(not(target_os = "macos"))]
    fn used(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::frame_stats::FrameStats;

    #[test]
    fn a_second_that_only_woke_the_main_thread_is_logged() {
        let idle = FrameStats {
            wakeups: OWN_WAKEUPS,
            ..Default::default()
        };
        assert_eq!(format_line(&idle, None), None);
        let woken = FrameStats {
            wakeups: 40,
            ..Default::default()
        };
        let line = format_line(&woken, None).unwrap();
        assert!(line.contains(" fps=0 "), "{line}");
        assert!(line.contains(" wake=40 "), "{line}");
        let live = FrameStats {
            frames: 30,
            live_frames: 30,
            wakeups: 31,
            ..Default::default()
        };
        let line = format_line(&live, Some(2.)).unwrap();
        assert!(line.contains(" paint=0 live=30 "), "{line}");
    }
}
