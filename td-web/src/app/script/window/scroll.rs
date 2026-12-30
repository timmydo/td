use super::App;
use std::borrow::Cow;
use td_js_web::ScrollRequest;

impl App {
    pub(super) fn request_scroll(&mut self, request: ScrollRequest) {
        let pane = self.pane();
        let Some((laid, view)) = self.current.shown_view() else {
            return;
        };
        let px = |css: f64| (css * pane.density()).round() as i64;
        let (dx, dy) = match request {
            ScrollRequest::Element(node, left, top) => {
                let Some(laid) = self.current.inner.shown.as_mut() else {
                    return;
                };
                let Some((position, range)) = laid.element_scroll(node) else {
                    return;
                };
                if laid.scroll_box(
                    range.geometry,
                    left.delta(position.x),
                    top.delta(position.y),
                ) {
                    self.refresh_hover();
                    self.redraw = true;
                }
                return;
            }
            ScrollRequest::To(x, y) => (
                x.map_or(0, |x| px(x).saturating_sub(view.x)),
                y.map_or(0, |y| px(y).saturating_sub(view.y)),
            ),
            ScrollRequest::By(x, y) => (px(x), px(y)),
            ScrollRequest::IntoView(id, top) => {
                let mut remaining = 16_384_u32;
                let Ok(target) = laid.scroll_target(id, view.fixed_scrolls, || {
                    remaining = remaining.checked_sub(1).ok_or(())?;
                    Ok::<_, ()>(())
                }) else {
                    self.message = Some(Cow::Borrowed("page scroll omitted: too many fragments"));
                    self.redraw = true;
                    return;
                };
                let Some(rect) = target else {
                    return;
                };
                let x = px(rect.x);
                let right = px(rect.x + rect.width);
                let dx = if x < view.x || right.saturating_sub(x) > pane.width() {
                    x.saturating_sub(view.x)
                } else {
                    right
                        .saturating_sub(pane.width())
                        .saturating_sub(view.x)
                        .max(0)
                };
                let y = if top {
                    px(rect.y)
                } else {
                    px(rect.y + rect.height).saturating_sub(pane.height())
                };
                (dx, y.saturating_sub(view.y))
            }
        };
        view.scroll(laid, &pane, dy, dx);
    }
}
