use std::borrow::Cow;

use gpui::{
    App, Bounds, Context, Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
};
use gpui_platform::application;

struct Shell;

impl Render for Shell {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .bg(rgb(0x0a0a0b))
            .text_color(rgb(0xf3f2ef))
            .font_family("Spine Text")
            .p(px(20.))
            .child("invoice-2026-12 (1).pdf")
    }
}

fn main() {
    application().run(|cx: &mut App| {
        cx.text_system()
            .add_fonts(vec![
                Cow::Borrowed(include_bytes!("../assets/fonts/SpineText-Regular.ttf").as_slice()),
                Cow::Borrowed(include_bytes!("../assets/fonts/SpineText-Bold.ttf").as_slice()),
            ])
            .expect("bundled fonts load");
        let bounds = Bounds::centered(None, size(px(1440.), px(880.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(|_| Shell),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
