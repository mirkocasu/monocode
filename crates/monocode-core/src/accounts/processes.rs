use super::Profile;
use crate::provider::Kind;
use std::{
    collections::HashMap,
    sync::{Condvar, Mutex, OnceLock},
    time::Duration,
};
type Children = HashMap<u32, (Kind, Profile, Option<String>)>;
#[derive(Default)]
struct Registry {
    children: Mutex<Children>,
    /// Signalled whenever a child leaves the registry.
    left: Condvar,
}
fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}
fn children() -> &'static Mutex<Children> {
    &registry().children
}
pub(crate) struct Tracked(u32);
pub(crate) fn track(pid: u32, kind: Kind, profile: &Profile) -> Tracked {
    children().lock().unwrap_or_else(|e| e.into_inner()).insert(
        pid,
        (kind, profile.clone(), crate::resources::identity(pid)),
    );
    Tracked(pid)
}
impl Drop for Tracked {
    fn drop(&mut self) {
        children()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
        registry().left.notify_all();
    }
}
/// Run on a worker before logout/removal. Transport workers reap the children.
pub fn stop_processes(kind: Kind, profile: &Profile) {
    let targets: Vec<_> = children()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(_, (k, p, _))| *k == kind && p == profile)
        .map(|(pid, (_, _, id))| (*pid, id.clone()))
        .collect();
    for (pid, identity) in targets {
        if identity.is_some() && crate::resources::identity(pid) != identity {
            continue;
        }
        #[cfg(unix)]
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .creation_flags(0x0800_0000)
                .status();
        }
    }
    wait_until_gone(kind, profile, Duration::from_secs(2));
}
/// Waits until no tracked child of the profile is left. False when `limit`
/// passes first.
fn wait_until_gone(kind: Kind, profile: &Profile, limit: Duration) -> bool {
    let registry = registry();
    let (_children, outcome) = registry
        .left
        .wait_timeout_while(
            registry.children.lock().unwrap_or_else(|e| e.into_inner()),
            limit,
            |children| {
                children
                    .values()
                    .any(|(k, p, _)| *k == kind && p == profile)
            },
        )
        .unwrap_or_else(|e| e.into_inner());
    !outcome.timed_out()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(id: &str) -> Profile {
        Profile {
            id: id.into(),
            root: None,
        }
    }

    #[test]
    fn waiting_ends_when_the_last_child_of_the_profile_is_dropped() {
        let profile = profile("processes-wait-ends");
        let child = track(u32::MAX - 1, Kind::Claude, &profile);
        let other = track(
            u32::MAX - 2,
            Kind::Claude,
            &self::profile("processes-other"),
        );
        assert!(!wait_until_gone(Kind::Claude, &profile, Duration::ZERO));
        let dropper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(child);
        });
        // A generous limit: the drop wakes the wait, the limit is never reached.
        assert!(wait_until_gone(
            Kind::Claude,
            &profile,
            Duration::from_secs(30)
        ));
        dropper.join().unwrap();
        drop(other);
    }
}
