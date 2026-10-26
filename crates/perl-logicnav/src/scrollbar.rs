//! A vertical scrollbar for gpui scroll handles (gpui 0.2.2 draws none).
//!
//! The bar overlays the right edge of the scrolled container, so it reads
//! the container's bounds, content size and offset straight from the
//! [`ScrollHandle`] (a `uniform_list`'s `base_handle` works too). The
//! workspace keeps the active [`ScrollbarDrag`] and feeds it mouse moves
//! from the root element, so dragging keeps working when the pointer
//! leaves the bar.

use gpui::{Div, Hsla, Pixels, Point, ScrollHandle, div, point, prelude::*, px};

/// Width of the strip that catches the mouse; the thumb is narrower.
pub const TRACK_W: f32 = 12.;
const THUMB_W: f32 = 7.;
const MIN_THUMB_H: f32 = 20.;

struct Metrics {
    viewport: Pixels,
    max: Pixels,
    offset: Pixels,
    thumb_h: Pixels,
    thumb_y: Pixels,
}

fn metrics(handle: &ScrollHandle) -> Option<Metrics> {
    let viewport = handle.bounds().size.height;
    let max = handle.max_offset().height;
    if viewport <= px(0.) || max <= px(0.) {
        return None;
    }
    let offset = (-handle.offset().y).clamp(px(0.), max);
    let content = viewport + max;
    let mut thumb_h = viewport * (viewport / content);
    if thumb_h < px(MIN_THUMB_H) {
        thumb_h = px(MIN_THUMB_H);
    }
    if thumb_h > viewport {
        thumb_h = viewport;
    }
    let track = viewport - thumb_h;
    let thumb_y = track * (offset / max);
    Some(Metrics {
        viewport,
        max,
        offset,
        thumb_h,
        thumb_y,
    })
}

/// What the bar is drawn from; when it changes after layout, the view
/// needs one more frame to show the bar correctly.
pub fn snapshot(handle: &ScrollHandle) -> (Pixels, Pixels, Pixels) {
    (handle.bounds().size.height, handle.max_offset().height, handle.offset().y)
}

#[derive(Clone)]
pub struct ScrollbarDrag {
    handle: ScrollHandle,
    start_y: Pixels,
    start_offset: Pixels,
    /// Content pixels scrolled per pixel of thumb travel.
    ratio: f32,
}

impl ScrollbarDrag {
    /// Move the content to follow the pointer at window `y`.
    pub fn update(&self, y: Pixels) {
        let m = match metrics(&self.handle) {
            Some(m) => m,
            None => return,
        };
        let target = self.start_offset + (y - self.start_y) * self.ratio;
        let target = target.clamp(px(0.), m.max);
        let x = self.handle.offset().x;
        self.handle.set_offset(point(x, -target));
    }
}

/// A mouse-down on the track: start dragging the thumb, or jump so the
/// thumb centres on the pointer and drag from there.
pub fn begin(handle: &ScrollHandle, position: Point<Pixels>) -> Option<ScrollbarDrag> {
    let m = metrics(handle)?;
    let y = position.y - handle.bounds().origin.y;
    let track = m.viewport - m.thumb_h;
    let ratio = if track > px(0.) { m.max / track } else { 0. };
    let mut start_offset = m.offset;
    if y < m.thumb_y || y > m.thumb_y + m.thumb_h {
        // jump: centre the thumb on the pointer
        let thumb_top = (y - m.thumb_h * 0.5).clamp(px(0.), track);
        start_offset = if track > px(0.) {
            m.max * (thumb_top / track)
        } else {
            px(0.)
        };
        let x = handle.offset().x;
        handle.set_offset(point(x, -start_offset));
    }
    Some(ScrollbarDrag {
        handle: handle.clone(),
        start_y: position.y,
        start_offset,
        ratio,
    })
}

/// The track with its thumb, to be placed as the last child of a
/// `.relative()` container that wraps the scrolled element. `None` when
/// the content fits (no bar). The caller attaches the mouse handler.
pub fn render(handle: &ScrollHandle, color: Hsla, active: bool) -> Option<Div> {
    let m = metrics(handle)?;
    let thumb = div()
        .absolute()
        .top(m.thumb_y)
        .right(px((TRACK_W - THUMB_W) / 2.))
        .w(px(THUMB_W))
        .h(m.thumb_h)
        .rounded(px(THUMB_W / 2.))
        .bg(if active { color.opacity(0.9) } else { color });
    Some(
        div()
            .absolute()
            .top_0()
            .right_0()
            .bottom_0()
            .w(px(TRACK_W))
            .cursor_default()
            .hover(|d| d.bg(gpui::hsla(0., 0., 1., 0.05)))
            .child(thumb),
    )
}
