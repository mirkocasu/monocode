//! Clocks for budgets that should measure work rather than waiting.
use std::time::Duration;

/// CPU time the calling thread has used. A time budget charged in it does not
/// cut short a call that a busy machine preempted.
pub fn thread_cpu_time() -> Duration {
    #[cfg(unix)]
    {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `now` is a valid timespec for the call to fill in.
        if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) } == 0 {
            return Duration::new(now.tv_sec as u64, now.tv_nsec as u32);
        }
    }
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn waiting_to_be_scheduled_is_not_charged_to_the_time_budget() {
        let before = thread_cpu_time();
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            thread_cpu_time() - before < Duration::from_millis(60),
            "a sleeping thread uses no CPU time"
        );
        let before = thread_cpu_time();
        let started = Instant::now();
        while thread_cpu_time() - before < Duration::from_millis(20)
            && started.elapsed() < Duration::from_secs(30)
        {
            std::hint::black_box(0);
        }
        assert!(thread_cpu_time() - before >= Duration::from_millis(20));
    }
}
