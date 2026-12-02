//! A Mono's details as the phone shows them (`mono.profile`): the Overview
//! tab's numbers without its drawing, its habits and documents. And the look
//! the phone edits (`mono.update`), saved as the desktop's own editor does,
//! and its soul and memory as Markdown (`mono.file`, `mono.saveFile`).
use super::{
    Monos,
    dashboard::{Day, habit_when, levels, streak},
};
use crate::shell::monos::MonoSession;
use chrono::Local;
use gpui::Context;
use monocode_core::mono::{
    files,
    habits::{self, Habit},
};
use monocode_core::project_appearance::MASCOTS;
use monocode_core::provider::Kind;
use monocode_core::time::now_ms;
use serde_json::{Value, json};

impl Monos {
    /// The Overview as data, read from what the desktop already holds: the
    /// contributions as last loaded (a first look starts them loading), the
    /// Mono's sessions (`views`), and its habits, loaded on the background
    /// executor when this Mono isn't the active one.
    pub(crate) fn mobile_profile(
        &mut self,
        id: &str,
        views: Vec<MonoSession>,
        cx: &mut Context<Self>,
    ) -> gpui::Task<Result<Value, String>> {
        if self.roster.get(id).is_none() {
            return gpui::Task::ready(Err("Mono is no longer available".into()));
        }
        if self.roster.active.as_deref() == Some(id) {
            let habits = self.scheduler.habits.clone();
            return gpui::Task::ready(self.build_mobile_profile(id, &views, &habits, cx));
        }
        let root = self.root.clone();
        let target = id.to_owned();
        let load = cx
            .background_executor()
            .spawn(async move { habits::load(&root, &target).unwrap_or_default() });
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let habits = load.await;
            this.update(cx, |this, cx| {
                this.build_mobile_profile(&id, &views, &habits, cx)
            })
            .unwrap_or_else(|_| Err("Mono is no longer available".into()))
        })
    }

    fn build_mobile_profile(
        &mut self,
        id: &str,
        views: &[MonoSession],
        habits: &[Habit],
        cx: &mut Context<Self>,
    ) -> Result<Value, String> {
        let mono = self
            .roster
            .get(id)
            .cloned()
            .ok_or("Mono is no longer available")?;
        let now = now_ms();
        let today = Local::now().date_naive();
        let (days, merged_today) = self.contributions_for(&mono, today, cx);
        let today_stats = days.last().copied();
        let profile = self.profile(&mono, views, habits, now, today, cx);
        let mut documents = mono.documents.clone();
        documents.sort_by_key(|d| std::cmp::Reverse(d.updated_at.max(d.created_at)));

        Ok(json!({
            "status": profile.ticker,
            "state": profile.state.id(),
            "contributions": {
                "total": days.iter().map(Day::count).sum::<u32>(),
                "streak": streak(&days),
                // Day by day from a Sunday, 0 to 4, as the graph's columns.
                "levels": levels(&days),
            },
            "today": {
                "merged": merged_today,
                "additions": today_stats.map_or(0, |d| d.additions),
                "deletions": today_stats.map_or(0, |d| d.deletions),
                "sessions": profile.sessions_today,
                "habitsRan": profile.habits_ran,
                "habitsTotal": profile.habits_ran + profile.habits_due,
            },
            "upNext": profile.upcoming.iter().take(3).map(|(running, h)| json!({
                "id": h.id,
                "name": h.name,
                "schedule": h.schedule.label(),
                "when": habit_when(*running, h, now, today),
                "running": running.is_some(),
            })).collect::<Vec<_>>(),
            // Each habit whole for its page, its latest runs first.
            "habits": habits.iter().map(|h| json!({
                "id": h.id,
                "name": h.name,
                "instructions": h.instructions,
                "schedule": h.schedule.label(),
                "enabled": h.enabled,
                "when": habit_when(self.habit_running_since(h), h, now, today),
                "running": self.habit_running_since(h).is_some(),
                "lastRunAt": h.last_run_at,
                "lastOutcome": h.last_outcome,
                "lastError": h.last_error,
                "runs": h.runs.iter().rev().take(10).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "documents": documents.iter().map(|d| json!({
                "id": d.id,
                "title": d.title,
                "kind": d.kind,
                "summary": d.summary,
                "updatedAt": d.updated_at.max(d.created_at),
            })).collect::<Vec<_>>(),
            "colors": monocode_core::mono::COLORS_MONO.iter().map(|c| format!("#{c:06x}")).collect::<Vec<_>>(),
            "mascots": MASCOTS,
        }))
    }

    /// A new Mono from the phone's drawer, with the roster's next mascot and
    /// colour and no projects yet, its chat ready to talk to.
    pub(crate) fn mobile_create(&mut self, cx: &mut Context<Self>) -> Result<Value, String> {
        let id = self.roster.data.create(Vec::new()).id.clone();
        self.save(cx);
        self.ensure_chat(&id, cx);
        cx.notify();
        Ok(json!({ "monoId": id }))
    }

    /// The phone's Reset conversation or Delete Mono, confirmed there.
    pub(crate) fn mobile_reset(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Result<Value, String> {
        self.roster.get(id).ok_or("Mono is no longer available")?;
        self.clear_conversation(id, cx);
        cx.notify();
        Ok(Value::Null)
    }
    pub(crate) fn mobile_delete(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Result<Value, String> {
        self.roster.get(id).ok_or("Mono is no longer available")?;
        self.remove_mono(id, cx);
        cx.notify();
        Ok(Value::Null)
    }

    /// The name, mascot and colour from the phone, kept as the desktop's
    /// editor keeps them: a name of at most 40 characters (empty falls back
    /// to the mascot's), a known mascot, a colour as `#rrggbb`.
    pub(crate) fn mobile_update(
        &mut self,
        id: &str,
        params: &Value,
        cx: &mut Context<Self>,
    ) -> Result<Value, String> {
        let mono = self
            .roster
            .get_mut(id)
            .ok_or("Mono is no longer available")?;
        if let Some(name) = params["name"].as_str() {
            mono.set_name(name);
        }
        if let Some(mascot) = params["mascot"].as_str() {
            mono.set_mascot(mascot)?;
        }
        if let Some(color) = params["color"].as_str() {
            let parsed = crate::theme::parse_hex(color).ok_or("Unknown colour")?;
            mono.set_color(parsed)?;
        }
        // The model and effort for sessions it starts; null inherits its own.
        if let Some(value) = params.get("subsessions") {
            mono.subsessions = if value.is_null() {
                None
            } else {
                let mut next: monocode_core::mono::Subsessions =
                    serde_json::from_value(value.clone()).map_err(|_| "Unknown model")?;
                let kind = match next.harness.as_deref() {
                    Some(harness) => Some(Kind::parse(harness).ok_or("Unknown provider")?),
                    None => None,
                };
                // Kept as the desktop's own picker keeps it, without the
                // provider the phone's catalog names it with.
                if let (Some(kind), Some(model)) = (kind, next.model.take()) {
                    next.model = monocode_core::store::native_model(&model, kind.id());
                }
                if [&next.model, &next.effort]
                    .iter()
                    .any(|v| v.as_ref().is_some_and(|v| v.len() > 256))
                {
                    return Err("Unknown model".into());
                }
                next.normalized()
            };
        }
        // Projects as the desktop's settings add and remove them.
        if let Some(path) = params["addPath"].as_str() {
            mono.projects.push(path.into());
        }
        if let Some(paths) = params["removePaths"].as_array() {
            mono.projects
                .retain(|p| !paths.iter().any(|r| r.as_str() == Some(p.as_str())));
        }
        mono.normalize();
        self.configure_chat(id, cx);
        self.save(cx);
        cx.notify();
        Ok(Value::Null)
    }

    /// The soul or memory whole, as the phone's editor opens it, or saved over
    /// the text it opened: a save whose `expectedHash` no longer matches is
    /// refused, so the phone never overwrites what the Mono wrote meanwhile.
    pub(crate) fn mobile_file(
        &mut self,
        id: &str,
        params: &Value,
        cx: &mut Context<Self>,
    ) -> gpui::Task<Result<Value, String>> {
        let path = match params["file"].as_str() {
            Some("soul") => "SOUL.md",
            Some("memory") => "MEMORY.md",
            _ => return gpui::Task::ready(Err("Unknown file".into())),
        };
        if self.roster.get(id).is_none() {
            return gpui::Task::ready(Err("Mono is no longer available".into()));
        }
        let root = self.root.clone();
        let target = id.to_owned();
        let save = params["text"].as_str().map(|text| {
            (
                text.to_owned(),
                params["expectedHash"].as_str().map(str::to_owned),
            )
        });
        let saving = save.is_some();
        let work = cx.background_executor().spawn(async move {
            match save {
                Some((text, expected)) => {
                    match files::save(&root, &target, None, path, &text, expected.as_deref()) {
                        Ok(hash) => Ok(json!({ "hash": hash })),
                        Err(files::SaveError::Conflict) => Err(
                            "It changed on the desktop while you were editing. Reopen it to see the latest."
                                .into(),
                        ),
                        Err(e) => Err(e.into()),
                    }
                }
                None => files::read(&root, &target, None, path).map(|file| {
                    json!({ "text": file.text.unwrap_or_default(), "hash": file.hash })
                }),
            }
        });
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let result = work.await;
            // The desktop's open editor and the next turn read the new text.
            if saving && result.is_ok() {
                let _ = this.update(cx, |this, cx| {
                    this.reload_files(&id, cx);
                    cx.notify();
                });
            }
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Database;
    use gpui::{AppContext, TestAppContext};
    use monocode_core::store::Store;
    use std::path::PathBuf;

    fn test_dir(prefix: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("{prefix}-{}", monocode_core::util::ids::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[gpui::test]
    fn mobile_update_uses_shared_validation_rules(cx: &mut TestAppContext) {
        let dir = test_dir("monocode-monos-mobile-val");
        let store = Database::new(Store::open(&dir.join("db.sqlite")).unwrap());
        let prefs = crate::settings::Preferences::default();
        let manager = cx.new(|cx| {
            Monos::new(
                store,
                gpui::WeakEntity::new_invalid(),
                prefs,
                None,
                crate::ui::AnchorSlot::default(),
                cx,
            )
        });
        let id = manager.update(cx, |m, cx| {
            m.mobile_create(cx).unwrap()["monoId"]
                .as_str()
                .unwrap()
                .to_owned()
        });
        cx.run_until_parked();
        manager.update(cx, |m, cx| {
            assert!(
                m.mobile_update(&id, &json!({"mascot": "not-a-mascot"}), cx)
                    .is_err()
            );
            assert!(
                m.mobile_update(&id, &json!({"color": "not-hex"}), cx)
                    .is_err()
            );
            let long = format!("  {}  ", "a".repeat(60));
            m.mobile_update(
                &id,
                &json!({"name": long, "mascot": MASCOTS[0], "color": "#112233"}),
                cx,
            )
            .unwrap();
            let mono = m.roster.get(&id).unwrap();
            assert_eq!(mono.name.chars().count(), monocode_core::mono::MAX_NAME_LEN);
            assert_eq!(mono.color, 0x112233);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn mobile_profile_loads_non_active_mono_habits_off_ui_thread(cx: &mut TestAppContext) {
        let dir = test_dir("monocode-monos-mobile-prof");
        let store = Database::new(Store::open(&dir.join("db.sqlite")).unwrap());
        let prefs = crate::settings::Preferences::default();
        let manager = cx.new(|cx| {
            Monos::new(
                store,
                gpui::WeakEntity::new_invalid(),
                prefs,
                None,
                crate::ui::AnchorSlot::default(),
                cx,
            )
        });
        let id = manager.update(cx, |m, _| {
            let id = m.roster.data.create(Vec::new()).id.clone();
            let habit = Habit::new(
                "Morning check".into(),
                "Check CI".into(),
                habits::Schedule::default(),
                1_000,
            )
            .unwrap();
            habits::update(&m.root, &id, |list| {
                list.push(habit.clone());
                Ok(())
            })
            .unwrap();
            assert_ne!(m.roster.active.as_deref(), Some(id.as_str()));
            id
        });
        let task = manager.update(cx, |m, cx| m.mobile_profile(&id, Vec::new(), cx));
        let (tx, rx) = async_channel::bounded(1);
        cx.spawn(|_| async move {
            let _ = tx.send(task.await).await;
        })
        .detach();
        cx.run_until_parked();
        let profile = rx.try_recv().unwrap().unwrap();
        assert_eq!(profile["habits"].as_array().unwrap().len(), 1);
        assert_eq!(profile["habits"][0]["name"], "Morning check");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
