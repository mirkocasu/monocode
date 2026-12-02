//! One mutation at a time per checkout. Git takes `index.lock` for every
//! write, so two writers on one checkout collide: the Changes panel, the
//! review pane, the file editor, the phone and the Monos panel all write the
//! same index. They share this queue instead of each guarding itself.
use monocode_core::files::path_key;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

/// How long a write waits for a lock held by a Git process of somebody else
/// (an editor's integration, the user's terminal) before giving up.
const LOCK_RETRIES: usize = 20;
const LOCK_WAIT: Duration = Duration::from_millis(100);

fn lock_for(root: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if locks.len() > 64 {
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    locks
        .entry(path_key(&root.to_string_lossy()))
        .or_default()
        .clone()
}

/// Runs `write` once no other mutation of this checkout is running. A write
/// that Git refused because another process held `index.lock` has changed
/// nothing, so it is tried again for a moment. Blocks: call it from a
/// background thread.
pub(crate) fn mutate<T>(
    root: &Path,
    mut write: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    let lock = lock_for(root);
    let _turn = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut attempt = 0;
    loop {
        match write() {
            Err(error) if attempt < LOCK_RETRIES && error.contains("index.lock") => {
                attempt += 1;
                std::thread::sleep(LOCK_WAIT);
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn writes_to_one_checkout_never_overlap() {
        let running = Arc::new(AtomicUsize::new(0));
        let overlapped = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..6)
            .map(|_| {
                let (running, overlapped) = (running.clone(), overlapped.clone());
                std::thread::spawn(move || {
                    mutate(Path::new("/queue-test/one"), || {
                        if running.fetch_add(1, Ordering::SeqCst) > 0 {
                            overlapped.fetch_add(1, Ordering::SeqCst);
                        }
                        std::thread::sleep(Duration::from_millis(20));
                        running.fetch_sub(1, Ordering::SeqCst);
                        Ok(())
                    })
                    .unwrap();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(overlapped.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn writes_to_different_checkouts_do_not_wait_for_each_other() {
        let (entered, release) = std::sync::mpsc::channel::<()>();
        let (held, wait) = std::sync::mpsc::channel::<()>();
        let slow = std::thread::spawn(move || {
            mutate(Path::new("/queue-test/slow"), || {
                entered.send(()).unwrap();
                wait.recv().unwrap();
                Ok(())
            })
        });
        release.recv().unwrap();
        mutate(Path::new("/queue-test/quick"), || Ok(())).unwrap();
        held.send(()).unwrap();
        slow.join().unwrap().unwrap();
    }

    #[test]
    fn a_write_that_met_a_held_index_lock_is_tried_again() {
        let calls = AtomicUsize::new(0);
        let result = mutate(Path::new("/queue-test/lock"), || {
            if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                Err("fatal: Unable to create '/r/.git/index.lock': File exists.".into())
            } else {
                Ok("staged")
            }
        });
        assert_eq!(result.unwrap(), "staged");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn other_failures_are_reported_at_once() {
        let calls = AtomicUsize::new(0);
        let result: Result<(), String> = mutate(Path::new("/queue-test/fail"), || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err("pathspec 'x' did not match any files".into())
        });
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
