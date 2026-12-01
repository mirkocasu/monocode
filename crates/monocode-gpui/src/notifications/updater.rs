//! Shared app updater: one check/install across windows; no I/O on the UI thread.
use super::app_update as installed;
use crate::ui::icon;
use crate::{
    runtime::{Database, locked},
    theme::*,
};
use gpui::{App, Context, Entity, EventEmitter, Global, Role, div, prelude::*, px};
use monocode_core::app_update::{self, Config, Installation, Installed, Update};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone)]
pub(crate) struct Shared(pub Entity<Updater>, Arc<Mutex<InstallGate>>);
impl Global for Shared {}
#[derive(Default)]
struct InstallGate {
    installing: bool,
    quitting: bool,
    /// The exit held back by a running install, resumed once it ends.
    deferred: Option<Exit>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    Quit,
    Restart,
}

/// A normal quit can cancel a download, but must not interrupt a file swap or
/// a privileged package install. Keep this gate outside the entity borrow so
/// successful installation can call the regular quit path from its callback.
pub(crate) fn defer_quit(cx: &App) -> bool {
    defer_exit(cx, Exit::Quit)
}
/// The same gate for a reload, which relaunches once the install has ended.
pub(crate) fn defer_restart(cx: &App) -> bool {
    defer_exit(cx, Exit::Restart)
}
fn defer_exit(cx: &App, exit: Exit) -> bool {
    let Some(shared) = cx.try_global::<Shared>() else {
        return false;
    };
    let mut gate = shared.1.lock().unwrap_or_else(|e| e.into_inner());
    gate.quitting = true;
    if gate.installing {
        gate.deferred = Some(exit);
    }
    gate.installing
}
/// An exit that was not held back is already under way; repeating it would
/// relaunch twice.
fn resume_deferred_exit(gate: &Mutex<InstallGate>, cx: &mut App) {
    let deferred = gate
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .deferred
        .take();
    match deferred {
        Some(Exit::Quit) => crate::quit(cx),
        Some(Exit::Restart) => crate::restart(cx),
        None => {}
    }
}
pub(crate) enum Event {
    Changed,
    Error(String),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Disabled,
    Idle,
    Checking,
    Current,
    Available,
    Downloading,
    Installing,
}
enum Progress {
    Download(u64, Option<u64>),
    Installing,
}

pub(crate) fn version() -> &'static str {
    option_env!("MONOCODE_NATIVE_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}
pub(crate) fn shared(store: Database, cx: &mut App) -> Entity<Updater> {
    if let Some(shared) = cx.try_global::<Shared>() {
        return shared.0.clone();
    }
    let entity = cx.new(|cx| Updater::new(store, cx));
    let gate = entity.read(cx).gate.clone();
    cx.set_global(Shared(entity.clone(), gate));
    entity
}

pub(crate) struct Updater {
    config: Option<Config>,
    installation: Option<Installation>,
    store: Database,
    phase: Phase,
    pending: Option<Update>,
    progress: Option<u64>,
    message: Option<String>,
    poll: Option<gpui::Task<()>>,
    gate: Arc<Mutex<InstallGate>>,
}
impl EventEmitter<Event> for Updater {}
impl Updater {
    fn new(store: Database, cx: &mut Context<Self>) -> Self {
        let setup = (|| {
            let endpoint = option_env!("MONOCODE_NATIVE_UPDATER_ENDPOINT")
                .filter(|v| !v.is_empty())
                .ok_or("Automatic updates aren’t configured for this build")?;
            let key = option_env!("MONOCODE_NATIVE_UPDATER_PUBKEY")
                .filter(|v| !v.is_empty())
                .ok_or("This build has no update verification key")?;
            Config::new(endpoint, key, version())
        })();
        let (config, message) = match setup {
            Ok(config) => (Some(config), None),
            Err(error) => (None, Some(error)),
        };
        let mut this = Self {
            phase: if config.is_some() {
                Phase::Idle
            } else {
                Phase::Disabled
            },
            config,
            installation: None,
            store,
            pending: None,
            progress: None,
            message,
            poll: None,
            gate: Arc::new(Mutex::new(InstallGate::default())),
        };
        if this.config.is_some() {
            this.check(false, cx);
            this.poll = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_secs(4 * 60 * 60))
                        .await;
                    if this.update(cx, |this, cx| this.check(false, cx)).is_err() {
                        break;
                    }
                }
            }));
        }
        this
    }
    fn busy(&self) -> bool {
        matches!(
            self.phase,
            Phase::Checking | Phase::Downloading | Phase::Installing
        )
    }
    pub(crate) fn actionable(&self) -> bool {
        matches!(
            self.phase,
            Phase::Available | Phase::Downloading | Phase::Installing
        )
    }
    fn changed(&self, cx: &mut Context<Self>) {
        cx.emit(Event::Changed);
        cx.notify();
    }
    pub(crate) fn check(&mut self, manual: bool, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let Some(config) = self.config.clone() else {
            self.changed(cx);
            return;
        };
        self.phase = Phase::Checking;
        self.message = None;
        self.changed(cx);
        let installation = self.installation.clone();
        let work = cx.background_executor().spawn(async move {
            let installation = match installation {
                Some(installation) => installation,
                None => Installation::detect()?,
            };
            let update = app_update::check(&config, &installation)?;
            Ok::<_, String>((installation, update))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok((installation, update)) => {
                        this.installation = Some(installation);
                        this.phase = if update.is_some() {
                            Phase::Available
                        } else {
                            Phase::Current
                        };
                        this.pending = update;
                    }
                    Err(error) => {
                        this.phase = if this.pending.is_some() {
                            Phase::Available
                        } else {
                            Phase::Idle
                        };
                        this.message = Some(error.clone());
                        if manual {
                            cx.emit(Event::Error(format!("Couldn’t check for updates: {error}")));
                        }
                    }
                }
                this.changed(cx);
            });
        })
        .detach();
    }
    pub(crate) fn install(&mut self, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let (Some(update), Some(installation)) = (self.pending.clone(), self.installation.clone())
        else {
            return;
        };
        self.phase = Phase::Downloading;
        self.progress = Some(0);
        self.message = None;
        self.changed(cx); // Close the double-click window before starting I/O.
        let store = self.store.clone();
        let gate = self.gate.clone();
        let (tx, rx) = async_channel::bounded(8);
        let work = cx.background_executor().spawn(async move {
            let result = (|| {
                let mut last_bytes = 0;
                let mut last_percent = None;
                let download = update.download(|n, total| {
                    let percent = total
                        .filter(|n| *n > 0)
                        .map(|total| n.saturating_mul(100) / total);
                    if (percent.is_some() && percent != last_percent)
                        || (percent.is_none() && n - last_bytes >= 1024 * 1024)
                    {
                        let _ = tx.try_send(Progress::Download(n, total));
                        last_percent = percent;
                        last_bytes = n;
                    }
                })?;
                {
                    let mut gate = gate.lock().unwrap_or_else(|e| e.into_inner());
                    if gate.quitting {
                        return Err("The app is closing; the update was not installed".into());
                    }
                    gate.installing = true;
                }
                let _ = tx.send_blocking(Progress::Installing);
                let guard = locked(&store)?;
                installed::record_install(&guard, &update.version.to_string(), &update.notes)?;
                drop(guard);
                update.install(download, &installation)
            })();
            if result.is_err() {
                let _ = locked(&store).and_then(|store| installed::clear_install_marker(&store));
            }
            gate.lock().unwrap_or_else(|e| e.into_inner()).installing = false;
            result
        });
        cx.spawn(async move |this, cx| {
            while let Ok(progress) = rx.recv().await {
                if this
                    .update(cx, |this, cx| {
                        match progress {
                            Progress::Download(n, total) => {
                                this.progress = total
                                    .filter(|n| *n > 0)
                                    .map(|total| (n.saturating_mul(100) / total).min(100))
                            }
                            Progress::Installing => this.phase = Phase::Installing,
                        }
                        this.changed(cx);
                    })
                    .is_err()
                {
                    return;
                }
            }
            let result = work.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(Installed::Relaunch(path)) => {
                    if let Err(error) = app_update::schedule_relaunch(&path) {
                        this.phase = Phase::Available;
                        this.message = Some(error.clone());
                        cx.emit(Event::Error(format!(
                            "The update was installed. Reopen {} to finish: {error}",
                            crate::app_menu::APP_NAME
                        )));
                        this.changed(cx);
                    } else {
                        crate::quit(cx);
                    }
                }
                Ok(Installed::InstallerStarted) => crate::quit(cx),
                Err(error) => {
                    this.phase = Phase::Available;
                    this.message = Some(error.clone());
                    cx.emit(Event::Error(format!(
                        "Couldn’t install the update: {error}"
                    )));
                    this.changed(cx);
                    let gate = this.gate.clone();
                    resume_deferred_exit(&gate, cx);
                }
            });
        })
        .detach();
    }
}
/// What the updater offers right now, for Settings' About button.
pub(crate) enum Action {
    Check,
    Install(String),
    Busy(String),
}
impl Updater {
    pub(crate) fn action(&self) -> Action {
        match self.phase {
            Phase::Available => Action::Install(self.pending_version()),
            Phase::Checking => Action::Busy("Checking…".into()),
            Phase::Downloading | Phase::Installing => Action::Busy(self.progress_label()),
            Phase::Disabled | Phase::Idle | Phase::Current => Action::Check,
        }
    }
    /// A line for Settings' About description: the last check's outcome, if any.
    pub(crate) fn status(&self) -> Option<String> {
        match self.phase {
            Phase::Current => Some("You’re on the latest version.".into()),
            Phase::Checking => None,
            _ => self.message.clone(),
        }
    }
    fn pending_version(&self) -> String {
        self.pending
            .as_ref()
            .map(|u| u.version.to_string())
            .unwrap_or_default()
    }
    fn progress_label(&self) -> String {
        match self.phase {
            Phase::Installing => "Installing…".into(),
            _ => self
                .progress
                .map(|p| format!("Downloading {p}%"))
                .unwrap_or_else(|| "Downloading…".into()),
        }
    }
}
/// The sidebar's update card, shown while an update is available or installing.
pub(crate) fn row(entity: Entity<Updater>, cx: &App) -> gpui::AnyElement {
    let action = entity.clone();
    let state = entity.read(cx);
    let available = state.phase == Phase::Available;
    // Matches the desktop footer: one line, accent-tinted until it starts.
    let label = if available {
        format!("Update to v{}", state.pending_version())
    } else {
        state.progress_label()
    };
    let glyph = if state.busy() {
        crate::pulse::looping(
            "native-update-spin",
            Duration::from_secs(1),
            crate::pulse::Rate::Half,
            |turn| {
                icon("loader", 16.)
                    .text_color(content(0.7))
                    .with_transformation(gpui::Transformation::rotate(gpui::percentage(turn)))
            },
        )
        .into_any_element()
    } else {
        icon("arrow-down-circle", 16.)
            .text_color(accent_color())
            .into_any_element()
    };
    let mut button = div()
        .id("install-native-update")
        .role(Role::Button)
        .rounded(px(8.))
        .px_2()
        .py_2()
        .flex()
        .items_center()
        .gap_2()
        .bg(if available {
            accent_color().opacity(0.15)
        } else {
            content(0.05)
        })
        .text_color(content(if available { 1. } else { 0.75 }))
        .child(
            div()
                .size(px(18.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(glyph),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(label),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .text_color(content(0.4))
                        .child(format!("v{}", version())),
                ),
        );
    if available {
        button = button
            .aria_label(format!(
                "Install the available {} update",
                crate::app_menu::APP_NAME
            ))
            .cursor_pointer()
            .hover(|s| s.bg(accent_color().opacity(0.2)))
            .on_click(move |_, _, cx| action.update(cx, |updater, cx| updater.install(cx)));
    }
    div()
        .id("native-app-update")
        .role(Role::Status)
        .w_full()
        .min_w_0()
        .child(button)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use std::sync::{Arc, Mutex};
    #[gpui::test]
    fn quit_waits_for_installation_to_finish(cx: &mut TestAppContext) {
        let store = Arc::new(Mutex::new(
            monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
        ));
        let updater = cx.update(|cx| shared(store, cx));
        let gate = updater.read_with(cx, |updater, _| updater.gate.clone());
        gate.lock().unwrap().installing = true;
        assert!(cx.update(|cx| defer_quit(cx)));
        assert!(gate.lock().unwrap().quitting);
        gate.lock().unwrap().installing = false;
        assert!(!cx.update(|cx| defer_quit(cx)));
    }
    #[gpui::test]
    fn reload_waits_for_installation_to_finish(cx: &mut TestAppContext) {
        let store = Arc::new(Mutex::new(
            monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
        ));
        let updater = cx.update(|cx| shared(store, cx));
        let gate = updater.read_with(cx, |updater, _| updater.gate.clone());
        gate.lock().unwrap().installing = true;
        cx.update(crate::restart);
        {
            let gate = gate.lock().unwrap();
            assert!(gate.quitting, "no new install starts");
            assert_eq!(
                gate.deferred,
                Some(Exit::Restart),
                "the reload is held back"
            );
        }
        assert!(cx.update(|cx| defer_quit(cx)));
        assert_eq!(gate.lock().unwrap().deferred, Some(Exit::Quit));
    }
    #[gpui::test]
    fn an_exit_that_was_not_held_back_is_not_repeated(cx: &mut TestAppContext) {
        let store = Arc::new(Mutex::new(
            monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
        ));
        let updater = cx.update(|cx| shared(store, cx));
        let gate = updater.read_with(cx, |updater, _| updater.gate.clone());
        assert!(!cx.update(|cx| defer_restart(cx)));
        assert!(gate.lock().unwrap().quitting);
        assert_eq!(
            gate.lock().unwrap().deferred,
            None,
            "a failed install must not relaunch a second time"
        );
    }
    #[gpui::test]
    fn windows_share_one_updater_and_busy_operations_cannot_start_again(cx: &mut TestAppContext) {
        let store = Arc::new(Mutex::new(
            monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
        ));
        let first = cx.update(|cx| shared(store.clone(), cx));
        let second = cx.update(|cx| shared(store, cx));
        assert_eq!(first.entity_id(), second.entity_id());
        first.update(cx, |view, cx| {
            assert!(!view.actionable());
            for phase in [Phase::Downloading, Phase::Installing] {
                view.phase = phase;
                view.progress = Some(42);
                view.install(cx);
                view.check(true, cx);
                assert_eq!(view.phase, phase);
                assert_eq!(view.progress, Some(42));
                assert!(view.actionable());
            }
            view.phase = Phase::Current;
            assert!(!view.actionable());
        });
    }

    #[gpui::test]
    fn the_install_spinner_turns_at_half_pace(cx: &mut TestAppContext) {
        use std::{cell::Cell, rc::Rc};
        struct Host {
            updater: Entity<Updater>,
            renders: Rc<Cell<usize>>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
                self.renders.set(self.renders.get() + 1);
                row(self.updater.clone(), cx)
            }
        }
        cx.update(|cx| cx.set_reduce_motion(false));
        let store = Arc::new(Mutex::new(
            monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
        ));
        let updater = cx.update(|cx| shared(store, cx));
        updater.update(cx, |updater, _| updater.phase = Phase::Downloading);
        let renders = Rc::new(Cell::new(0));
        let (_host, cx) = cx.add_window_view(|_, _| Host {
            updater,
            renders: renders.clone(),
        });
        cx.run_until_parked();
        let start = renders.get();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(33 * 4));
        cx.run_until_parked();
        assert_eq!(renders.get() - start, 2, "a wait of minutes ticks at 15fps");
    }
}
