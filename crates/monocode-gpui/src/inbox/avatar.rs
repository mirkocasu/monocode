use crate::theme::content;
use gpui::{
    AnyElement, App, Image, ImageCacheError, ImageFormat, RenderImage, Window, div, img,
    prelude::*, px,
};
use monocode_core::inbox::{self as model, Provider};
use std::sync::Arc;

/// Avatars decode into the icon-sized image budget, not GPUI's permanent
/// asset cache, so people met long ago give their pixels back.
fn load(
    url: &str,
    window: &mut Window,
    cx: &mut App,
) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
    let url = url.to_owned();
    let view = window.current_view();
    let key = gpui::hash(&("avatar", &url));
    crate::image_memory::thumbnails(cx).update(cx, |cache, cx| {
        cache.request(
            key,
            view,
            move |cx| {
                let renderer = cx.svg_renderer();
                async move {
                    let png =
                        model::avatar_png(&url).map_err(|e| ImageCacheError::Asset(e.into()))?;
                    Image::from_bytes(ImageFormat::Png, png)
                        .to_image_data(renderer)
                        .map_err(|e| ImageCacheError::Asset(e.to_string().into()))
                }
            },
            cx,
        )
    })
}

pub(crate) fn image(
    provider: Provider,
    name: &str,
    url: &str,
    side: f32,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let url = if url.trim().is_empty() && provider == Provider::GitHub && !name.trim().is_empty() {
        format!("https://github.com/{}.png?size=64", name.trim())
    } else {
        url.trim().to_string()
    };
    let image = (!url.is_empty())
        .then(|| load(&url, window, cx))
        .flatten()
        .and_then(Result::ok);
    let initial = name
        .trim()
        .chars()
        .next()
        .unwrap_or('?')
        .to_uppercase()
        .to_string();
    if let Some(image) = image {
        img(image)
            .size(px(side))
            .rounded_full()
            .object_fit(gpui::ObjectFit::Cover)
            .into_any_element()
    } else {
        div()
            .size(px(side))
            .rounded_full()
            .bg(content(0.12))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px((side * 0.45).max(9.)))
            .text_color(content(0.55))
            .child(initial)
            .into_any_element()
    }
}

pub(super) fn person(
    provider: Provider,
    name: &str,
    url: &str,
    side: f32,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let avatar = image(provider, name, url, side, window, cx);
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(avatar)
        .child(div().min_w_0().truncate().child(name.to_string()))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Context, Render, TestAppContext};

    struct Surface;
    impl Render for Surface {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            // Not a web URL, so nothing is fetched and the load fails at once.
            image(
                Provider::GitHub,
                "octocat",
                "ftp://avatars.invalid/1.png",
                24.,
                window,
                cx,
            )
        }
    }

    #[gpui::test]
    fn an_avatar_loads_into_the_bounded_cache_and_shows_its_initial_until_then(
        cx: &mut TestAppContext,
    ) {
        cx.update(crate::image_memory::init);
        let window = cx.add_window(|_, _| Surface);
        cx.run_until_parked();
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(crate::image_memory::thumbnails(cx).read(cx).len(), 1);
        });
    }
}
