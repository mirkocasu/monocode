//! The escape key's action, handled by whichever menu, picker or overlay is
//! open, so none of them has to import the shell that binds it.
use gpui::actions;

actions!(workspace, [DismissMenu]);

#[cfg(test)]
pub(crate) mod testing {
    use super::DismissMenu;
    use gpui::{
        AnyView, App, Context, Entity, KeyBinding, TestAppContext, Window, WindowHandle, div,
        prelude::*,
    };

    /// A view hosted as the shell hosts it: inside the `Workspace` key
    /// context, whose Escape binding closes the whole view.
    pub(crate) struct UnderWorkspace {
        view: AnyView,
        pub(crate) dismissed: bool,
    }

    impl Render for UnderWorkspace {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .key_context("Workspace")
                .size_full()
                .on_action(cx.listener(|this, _: &DismissMenu, _, _| this.dismissed = true))
                .child(self.view.clone())
        }
    }

    pub(crate) fn open_under_workspace<V: Render>(
        cx: &mut TestAppContext,
        build: impl FnOnce(&mut Window, &mut App) -> Entity<V>,
    ) -> (WindowHandle<UnderWorkspace>, Entity<V>) {
        let mut built = None;
        let window = cx.update(|cx| {
            cx.bind_keys([KeyBinding::new("escape", DismissMenu, Some("Workspace"))]);
            cx.open_window(Default::default(), |window, cx| {
                let view = build(window, cx);
                built = Some(view.clone());
                cx.new(|_| UnderWorkspace {
                    view: view.into(),
                    dismissed: false,
                })
            })
            .unwrap()
        });
        cx.run_until_parked();
        (window, built.unwrap())
    }
}
