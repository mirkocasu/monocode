//! The project menu's Theme colors dialog: Appearance's color settings, kept
//! for one project and shown live while it is open.
use crate::ui::AnchorSlot;
use crate::ui::icon_button;
use crate::{
    project_settings::{Event, button},
    settings::{ACCENTS, PALETTES, SliderKind, preset_tint, slider, swatch},
    theme::*,
};
use gpui::{
    AnyElement, App, Context, EventEmitter, FocusHandle, Focusable, MouseButton, MouseDownEvent,
    Role, Window, div, prelude::*, px, rgb,
};
use monocode_core::project_appearance::{ProjectAppearance, ProjectTheme};

const SLIDERS: [(SliderKind, &str); 3] = [
    (SliderKind::Hue, "project-theme-hue"),
    (SliderKind::Saturation, "project-theme-saturation"),
    (SliderKind::DarkLightness, "project-theme-dark-lightness"),
];
/// The values `SLIDERS` set, in their order.
fn channels(theme: &ProjectTheme) -> [u32; 3] {
    [theme.hue, theme.saturation, theme.dark_lightness]
}
fn set_channel(theme: &mut ProjectTheme, ix: usize, value: u32) {
    let mut channels = channels(theme);
    channels[ix] = value;
    [theme.hue, theme.saturation, theme.dark_lightness] = channels;
}

pub(crate) struct ThemeDialog {
    project: String,
    appearance: ProjectAppearance,
    /// The app-wide colors, where a project without its own starts.
    app: ProjectTheme,
    focus: FocusHandle,
    sliders: [FocusHandle; 3],
    /// The held slider, by its place in `SLIDERS`.
    dragging: Option<usize>,
    tracks: [AnchorSlot; 3],
    bounds: AnchorSlot,
}
impl EventEmitter<Event> for ThemeDialog {}
impl Focusable for ThemeDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl ThemeDialog {
    pub(crate) fn new(
        project: String,
        appearance: ProjectAppearance,
        app: ProjectTheme,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            project,
            appearance,
            app,
            focus: cx.focus_handle(),
            sliders: [cx.focus_handle(), cx.focus_handle(), cx.focus_handle()],
            dragging: None,
            tracks: Default::default(),
            bounds: AnchorSlot::default(),
        }
    }
    pub(crate) fn measured_height(&self) -> Option<f32> {
        self.bounds.get().map(|bounds| bounds.size.height.as_f32())
    }
    fn shown(&self) -> ProjectTheme {
        self.appearance
            .theme
            .clone()
            .unwrap_or_else(|| self.app.clone())
    }
    /// The first change gives the project its own colors.
    fn change(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut ProjectTheme)) {
        let mut theme = self.shown();
        change(&mut theme);
        theme.normalize();
        if self.appearance.theme.as_ref() == Some(&theme) {
            return;
        }
        self.appearance.theme = Some(theme);
        cx.emit(Event::Changed(self.appearance.clone()));
        cx.notify();
    }
    fn use_app_colors(&mut self, cx: &mut Context<Self>) {
        self.appearance.theme = None;
        cx.emit(Event::Changed(self.appearance.clone()));
        cx.notify();
    }
    fn heading(text: &'static str) -> gpui::Div {
        div()
            .text_size(px(13.))
            .line_height(px(19.5))
            .font_weight(gpui::FontWeight::MEDIUM)
            .child(text)
    }
    fn section() -> gpui::Div {
        div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_2()
            .pt_4()
            .border_t_1()
            .border_color(content(0.07))
    }
    fn palettes(&self, theme: &ProjectTheme, cx: &mut Context<Self>) -> AnyElement {
        let light = is_light();
        div()
            .debug_selector(|| "project-theme-palettes".into())
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::heading("Workspace theme"))
            .child(
                div()
                    .id("project-theme-palette-group")
                    .role(Role::RadioGroup)
                    .aria_label("Workspace theme")
                    .flex()
                    .flex_wrap()
                    .gap(px(6.))
                    .children(
                        PALETTES
                            .iter()
                            .enumerate()
                            .map(|(ix, &(id, label, dark, pale))| {
                                let palette = if light { pale } else { dark };
                                let selected = theme.workspace_theme == id;
                                div()
                                    .id(("project-theme-palette", ix))
                                    .debug_selector(move || format!("project-theme-palette-{id}"))
                                    .role(Role::RadioButton)
                                    .aria_label(label)
                                    .aria_selected(selected)
                                    .h(px(28.))
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .rounded_md()
                                    .border_1()
                                    .border_color(content(if selected { 0.35 } else { 0.1 }))
                                    .when(selected, |d| d.bg(content(0.08)))
                                    .text_size(px(12.))
                                    .text_color(content(if selected { 1. } else { 0.7 }))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(content(0.06)).text_color(content(1.)))
                                    .child(swatch(
                                        palette.surface,
                                        palette.panel,
                                        palette.solid,
                                        palette.accent,
                                    ))
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let (hue, saturation, lightness) = preset_tint(id);
                                        this.change(cx, |theme| {
                                            theme.workspace_theme = id.into();
                                            theme.hue = hue;
                                            theme.saturation = saturation;
                                            theme.dark_lightness = lightness;
                                        });
                                    }))
                            }),
                    ),
            )
            .into_any_element()
    }
    fn accents(&self, theme: &ProjectTheme, cx: &mut Context<Self>) -> AnyElement {
        let current = theme.accent_color.as_deref().and_then(parse_hex);
        let choices = std::iter::once((None, "Default"))
            .chain(ACCENTS.iter().map(|&(c, label)| (Some(c), label)));
        Self::section()
            .debug_selector(|| "project-theme-accent".into())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(Self::heading("Accent color"))
                    .child(
                        div()
                            .id("project-theme-accent-group")
                            .role(Role::RadioGroup)
                            .aria_label("Accent color")
                            .flex()
                            .items_center()
                            .gap_1()
                            .children(choices.enumerate().map(|(ix, (color, label))| {
                                let selected = current == color;
                                let fill = color.map_or(content(1.), |c| rgb(c).into());
                                div()
                                    .id(("project-theme-accent", ix))
                                    .debug_selector(move || format!("project-theme-accent-{ix}"))
                                    .role(Role::RadioButton)
                                    .aria_label(label)
                                    .aria_selected(selected)
                                    .size(px(22.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(content(0.08)))
                                    .child(
                                        div()
                                            .size(px(14.))
                                            .rounded_full()
                                            .bg(fill)
                                            .when(selected, |d| {
                                                d.border_2().border_color(content(0.8))
                                            }),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.change(cx, |theme| {
                                            theme.accent_color = color.map(|c| format!("#{c:06x}"))
                                        })
                                    }))
                            })),
                    ),
            )
            .into_any_element()
    }
    fn slide(&mut self, ix: usize, x: gpui::Pixels, cx: &mut Context<Self>) {
        let Some(bounds) = self.tracks[ix].get() else {
            return;
        };
        let value = SLIDERS[ix].0.value_at(bounds, x);
        self.change(cx, |theme| set_channel(theme, ix, value));
    }
    fn drag(&mut self, x: Option<gpui::Pixels>, cx: &mut Context<Self>) {
        match (self.dragging, x) {
            (Some(ix), Some(x)) => self.slide(ix, x, cx),
            _ => self.dragging = None,
        }
    }
    fn slider(&self, ix: usize, theme: &ProjectTheme, cx: &mut Context<Self>) -> AnyElement {
        let (kind, id) = SLIDERS[ix];
        let value = channels(theme)[ix];
        let disabled = kind == SliderKind::DarkLightness && is_light();
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(Self::heading(kind.label()))
            .child(
                div()
                    .w(px(224.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_3()
                    .when(disabled, |d| d.opacity(0.4))
                    .child(
                        slider::track(&self.tracks[ix], kind.fraction(value))
                            .id(id)
                            .debug_selector(move || id.into())
                            .role(Role::Slider)
                            .aria_label(kind.label())
                            .aria_value(kind.display(value))
                            .track_focus(&self.sliders[ix])
                            .tab_index(0)
                            .w(px(172.))
                            .flex_shrink_0()
                            .when(!disabled, |d| {
                                d.on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                        window.focus(&this.sliders[ix], cx);
                                        this.dragging = Some(ix);
                                        this.slide(ix, event.position.x, cx);
                                        cx.stop_propagation();
                                    }),
                                )
                                .on_key_down(cx.listener(
                                    move |this, event: &gpui::KeyDownEvent, _, cx| {
                                        let old = channels(&this.shown())[ix];
                                        let Some(next) = kind.step(old, &event.keystroke.key)
                                        else {
                                            return;
                                        };
                                        this.change(cx, |theme| set_channel(theme, ix, next));
                                        cx.stop_propagation();
                                    },
                                ))
                            }),
                    )
                    .child(
                        div()
                            .w(px(40.))
                            .text_right()
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .font_features(crate::ui::tabular())
                            .child(kind.display(value)),
                    ),
            )
            .into_any_element()
    }
}
impl Render for ThemeDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.shown();
        let custom = self.appearance.theme.is_some();
        let label = self.appearance.label(&self.project);
        div()
            .id("project-theme-dialog")
            .debug_selector(|| "project-theme-dialog".into())
            .role(Role::Dialog)
            .aria_label("Theme Colors")
            .track_focus(&self.focus)
            .relative()
            .min_h_0()
            .max_h(px(window.viewport_size().height.as_f32() - 34.))
            .flex()
            .flex_col()
            .text_color(content(1.))
            .child(self.bounds.layout_probe())
            .on_key_down(cx.listener(|_, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.emit(Event::Close);
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .child(slider::drag_watch(cx.weak_entity(), Self::drag))
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_start()
                    .gap_2()
                    .px_4()
                    .pt_3()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .pt(px(2.))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(16.))
                                    .line_height(px(20.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("Theme Colors"),
                            )
                            .child(
                                div()
                                    .mt(px(2.))
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .line_height(px(16.5))
                                    .text_color(content(0.5))
                                    .child(if custom {
                                        format!("Used while {label} is open")
                                    } else {
                                        format!("{label} uses the app colors")
                                    }),
                            ),
                    )
                    .child(
                        icon_button("close-project-theme", "Close theme colors", "close")
                            .size(px(28.))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::Close))),
                    ),
            )
            .child(
                div()
                    .id("project-theme-body")
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .p_4()
                    .child(self.palettes(&theme, cx))
                    .child(self.accents(&theme, cx))
                    .child(
                        Self::section()
                            .gap_3()
                            .children((0..SLIDERS.len()).map(|ix| self.slider(ix, &theme, cx))),
                    )
                    .child(
                        Self::section()
                            .child(
                                button("project-theme-use-app-colors", "Use app colors")
                                    .flex_shrink_0()
                                    .when(!custom, |d| d.opacity(0.4))
                                    .when(custom, |d| {
                                        d.on_click(
                                            cx.listener(|this, _, _, cx| this.use_app_colors(cx)),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .line_height(px(17.875))
                                    .text_color(content(0.45))
                                    .child(
                                        "Light or dark mode, translucency and diff colors follow Settings › Appearance.",
                                    ),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, point};

    fn open(cx: &mut TestAppContext) -> (Entity<ThemeDialog>, &mut VisualTestContext) {
        let (view, cx) = cx.add_window_view(|_, cx| {
            ThemeDialog::new(
                "/work/monocode".into(),
                ProjectAppearance::default(),
                ProjectTheme::default(),
                cx,
            )
        });
        cx.run_until_parked();
        (view, cx)
    }

    #[gpui::test]
    fn a_held_thumb_follows_the_pointer_off_its_track(cx: &mut TestAppContext) {
        let (view, cx) = open(cx);
        let hue = |cx: &mut VisualTestContext| view.read_with(cx, |d, _| d.shown().hue);
        let track = cx.debug_bounds("project-theme-hue").unwrap();
        cx.simulate_mouse_down(track.center(), MouseButton::Left, Modifiers::none());
        assert_eq!(hue(cx), 180);
        let below = point(track.right() + px(40.), track.bottom() + px(30.));
        cx.simulate_mouse_move(below, MouseButton::Left, Modifiers::none());
        assert_eq!(hue(cx), 360);
        cx.simulate_mouse_up(below, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(track.center(), None, Modifiers::none());
        assert_eq!(hue(cx), 360, "a released thumb stays put");
    }

    #[gpui::test]
    fn dark_lightness_follows_the_theme_on_screen(cx: &mut TestAppContext) {
        let light = crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
            theme: "light".into(),
            ..Default::default()
        });
        crate::theme::configure(&light.theme_input(), false);
        let (view, cx) = open(cx);
        let lightness =
            |cx: &mut VisualTestContext| view.read_with(cx, |d, _| d.shown().dark_lightness);
        let track = cx.debug_bounds("project-theme-dark-lightness").unwrap();
        let end = point(track.right() - px(1.), track.center().y);
        cx.simulate_click(end, Modifiers::none());
        assert_eq!(
            lightness(cx),
            9,
            "light mode leaves dark-mode lightness alone"
        );
        crate::theme::configure(
            &crate::settings::Preferences::default().theme_input(),
            false,
        );
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        cx.simulate_click(end, Modifiers::none());
        assert_eq!(lightness(cx), 30);
    }
}
