//! Our own window frame: the options that ask for it, the resize edges and the
//! three window buttons.

use gpui::{
    App, Bounds, CursorStyle, Decorations, DispatchPhase, HitboxBehavior, MouseButton,
    MouseDownEvent, MouseMoveEvent, PathBuilder, Pixels, Point, ResizeEdge, Size, Tiling, Window,
    WindowBounds, WindowDecorations, WindowOptions, canvas, div, point, prelude::*, px, rgb,
};

/// Height of the top row, which holds the tabs and the window buttons.
pub const HEIGHT: f32 = 38.0;
/// Width of one window button.
const BUTTON: f32 = 46.0;
/// Width of the three window buttons together.
pub const BUTTONS: f32 = 3.0 * BUTTON;
/// Empty space the tabs always leave, to drag the window by.
pub const GRIP: f32 = 48.0;
/// Width of the zone along each side that resizes the window.
const EDGE: f32 = 6.0;
const HOVER: u32 = 0x2b2b2f;
const INK: u32 = 0xf3f2ef;

pub fn window_options(bounds: Bounds<Pixels>) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_decorations: Some(WindowDecorations::Client),
        app_id: Some("spine".into()),
        ..Default::default()
    }
}

/// The edge or corner a press at `at` resizes, in a window of `size`.
pub fn resize_edge(at: Point<Pixels>, size: Size<Pixels>) -> Option<ResizeEdge> {
    let (x, y) = (f32::from(at.x), f32::from(at.y));
    let (left, top) = (x < EDGE, y < EDGE);
    let right = x >= f32::from(size.width) - EDGE;
    let bottom = y >= f32::from(size.height) - EDGE;
    Some(match (top, bottom, left, right) {
        (true, _, true, _) => ResizeEdge::TopLeft,
        (true, _, _, true) => ResizeEdge::TopRight,
        (_, true, true, _) => ResizeEdge::BottomLeft,
        (_, true, _, true) => ResizeEdge::BottomRight,
        (true, ..) => ResizeEdge::Top,
        (_, true, ..) => ResizeEdge::Bottom,
        (_, _, true, _) => ResizeEdge::Left,
        (_, _, _, true) => ResizeEdge::Right,
        _ => return None,
    })
}

/// Whether the window has resize edges of its own: not with a server frame,
/// nor when maximized, full screen or tiled.
pub fn resizable(decorations: Decorations, filling: bool) -> bool {
    !filling && matches!(decorations, Decorations::Client { tiling } if tiling == Tiling::default())
}

fn cursor(edge: ResizeEdge) -> CursorStyle {
    match edge {
        ResizeEdge::Top | ResizeEdge::Bottom => CursorStyle::ResizeUpDown,
        ResizeEdge::Left | ResizeEdge::Right => CursorStyle::ResizeLeftRight,
        ResizeEdge::TopLeft | ResizeEdge::BottomRight => CursorStyle::ResizeUpLeftDownRight,
        ResizeEdge::TopRight | ResizeEdge::BottomLeft => CursorStyle::ResizeUpRightDownLeft,
    }
}

/// Lies over the whole window: shows the resize cursor along the edges and
/// takes a press there before anything under it does.
pub fn resize_zone() -> impl IntoElement {
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        |_, hitbox, window, _| {
            let size = window.viewport_size();
            let edge = resize_edge(window.mouse_position(), size);
            if let Some(edge) = edge {
                window.set_cursor_style(cursor(edge), &hitbox);
            }
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, _| {
                // Draw again for the new cursor.
                if phase == DispatchPhase::Capture && resize_edge(event.position, size) != edge {
                    window.refresh();
                }
            });
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture
                    && event.button == MouseButton::Left
                    && let Some(edge) = resize_edge(event.position, size)
                {
                    window.start_window_resize(edge);
                    cx.stop_propagation();
                }
            });
        },
    )
    .absolute()
    .inset_0()
}

#[derive(Clone, Copy)]
enum Button {
    Minimize,
    Maximize,
    Close,
}

/// The lines of a button's sign, inside a 10 px square.
fn sign(button: Button) -> &'static [&'static [(f32, f32)]] {
    match button {
        Button::Minimize => &[&[(0.0, 5.5), (10.0, 5.5)]],
        Button::Maximize => &[&[(0.5, 0.5), (9.5, 0.5), (9.5, 9.5), (0.5, 9.5), (0.5, 0.5)]],
        Button::Close => &[&[(0.0, 0.0), (10.0, 10.0)], &[(10.0, 0.0), (0.0, 10.0)]],
    }
}

fn paint_sign(button: Button, bounds: Bounds<Pixels>, window: &mut Window) {
    let origin = bounds.center() - point(px(5.), px(5.));
    for line in sign(button) {
        let mut path = PathBuilder::stroke(px(1.));
        for (ix, &(x, y)) in line.iter().enumerate() {
            let to = origin + point(px(x), px(y));
            if ix == 0 {
                path.move_to(to);
            } else {
                path.line_to(to);
            }
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, rgb(INK));
        }
    }
}

/// Minimize, maximize and close.
pub fn buttons(close: impl Fn(&mut Window, &mut App) + Clone + 'static) -> impl IntoElement {
    div().h_full().flex().flex_shrink_0().children(
        [Button::Minimize, Button::Maximize, Button::Close].map(move |button| {
            let close = close.clone();
            div()
                .id(("window-button", button as usize))
                .w(px(BUTTON))
                .h_full()
                .hover(|d| d.bg(rgb(HOVER)))
                // A press on a button must not drag the window.
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| match button {
                    Button::Minimize => window.minimize_window(),
                    Button::Maximize => window.zoom_window(),
                    Button::Close => close(window, cx),
                })
                .child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, (), window, _| paint_sign(button, bounds, window),
                    )
                    .size_full(),
                )
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;

    #[test]
    fn every_side_corner_and_the_middle() {
        use ResizeEdge::*;
        for (x, y, edge) in [
            (500.0, 3.0, Some(Top)),
            (500.0, 797.0, Some(Bottom)),
            (3.0, 400.0, Some(Left)),
            (997.0, 400.0, Some(Right)),
            (3.0, 3.0, Some(TopLeft)),
            (997.0, 3.0, Some(TopRight)),
            (3.0, 797.0, Some(BottomLeft)),
            (997.0, 797.0, Some(BottomRight)),
            (500.0, 400.0, None),
            // The zone is 6 px wide.
            (5.9, 400.0, Some(Left)),
            (6.0, 400.0, None),
            (994.0, 400.0, Some(Right)),
            (993.9, 400.0, None),
        ] {
            let got = resize_edge(point(px(x), px(y)), size(px(1000.), px(800.)));
            assert_eq!(got, edge, "({x}, {y})");
        }
    }

    #[test]
    fn no_edges_when_filling_tiled_or_framed_by_the_server() {
        let client = |tiling| Decorations::Client { tiling };
        let free = client(Tiling::default());
        assert!(resizable(free, false));
        assert!(!resizable(free, true));
        assert!(!resizable(Decorations::Server, false));
        let left = Tiling {
            left: true,
            ..Default::default()
        };
        assert!(!resizable(client(left), false));
    }
}
