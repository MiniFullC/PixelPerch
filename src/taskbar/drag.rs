//! Dragging app buttons, and tray icons, along the dock to put them in
//! another order. The others make way as the pointer passes them. Pinned
//! apps and tray icons keep their new order for good; the rest, until they
//! close.

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetSystemMetrics, GetWindowRect, SM_CXDRAG};

use super::Host;
use super::bar::BarHit;
use super::tray::order_key;
use crate::layout::RectF;

/// A button held down, and dragged once the pointer has moved enough.
pub(super) struct Press {
    /// The dock (index), the app's group key, and where it was pressed (px).
    bar: usize,
    key: String,
    at: (i32, i32),
    /// Current pointer coordinate along the dock axis (DIPs).
    pos: f32,
    dragging: bool,
    /// A tray icon, `key` its order key.
    tray: bool,
}

/// The button a pointer at `pos` (along the dock) is on, the ends reaching
/// to infinity.
pub fn slot_at(cells: &[RectF], pos: f32, vertical: bool) -> Option<usize> {
    let end = |r: &RectF| if vertical { r.y + r.h } else { r.x + r.w };
    let last = cells.len().checked_sub(1)?;
    Some(cells.iter().position(|r| pos < end(r)).unwrap_or(last))
}

/// The tray order after icon `from` is dragged to `to`, on the dock or (`in_more`)
/// in the "^" flyout: the dock's icons, then the flyout's, then those of apps
/// not running now, as `before` had them.
pub fn tray_order_after(dock: &[String], more: &[String], before: &[String], in_more: bool, from: usize, to: usize) -> Vec<String> {
    let (dock, more) = if in_more { (dock.to_vec(), moved(more, from, to)) } else { (moved(dock, from, to), more.to_vec()) };
    let mut all = [dock, more].concat();
    let away: Vec<String> = before.iter().filter(|k| !all.contains(k)).cloned().collect();
    all.extend(away);
    all
}

/// A press on an icon in the "^" flyout: which, where (px), and whether it
/// is being dragged.
pub(super) struct FlyoutPress {
    bar: usize,
    icon: usize,
    key: String,
    at: (i32, i32),
    /// Pointer coordinate along the dock axis while previewing over the dock (DIPs).
    bar_pos: Option<f32>,
    dragging: bool,
}

/// `list` with the item at `from` moved to `to`.
pub fn moved<T: Clone>(list: &[T], from: usize, to: usize) -> Vec<T> {
    let mut v = list.to_vec();
    if from < v.len() && to < v.len() {
        let item = v.remove(from);
        v.insert(to, item);
    }
    v
}

fn screen_cursor() -> Option<(i32, i32)> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p) }.is_ok().then_some((p.x, p.y))
}

fn window_rect(hwnd: windows::Win32::Foundation::HWND) -> Option<crate::layout::RectI> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r) }
        .is_ok()
        .then_some(crate::layout::RectI { left: r.left, top: r.top, right: r.right, bottom: r.bottom })
}

impl Host {
    /// The button went down on the "^" flyout's icon `icon`, at `at` (px).
    pub(super) fn flyout_press(&mut self, bar: usize, icon: Option<usize>, at: (i32, i32)) {
        self.flyout_press = icon.and_then(|icon| {
            let key = self.flyout.as_ref()?.tray.get(icon).map(order_key)?;
            Some(FlyoutPress { bar, icon, key, at, bar_pos: None, dragging: false })
        });
    }

    /// Live drag visual for dock `bar`, if an app button or tray icon is being dragged on it.
    pub(super) fn drag_visual(&self, bar: usize) -> Option<super::bar::DragVisual> {
        if let Some(p) = self.press.as_ref().filter(|p| p.dragging && p.bar == bar) {
            if p.tray {
                if self.tray_view.preview.as_ref().is_some_and(|pv| !pv.promoted && pv.key == p.key) {
                    return None;
                }
                let idx = self.tray_view.shown.iter().position(|ic| order_key(ic) == p.key)?;
                return Some(super::bar::DragVisual { hit: BarHit::Tray(idx), pos: p.pos });
            }
            let idx = self.bar_groups(bar).iter().position(|g| g.key == p.key)?;
            return Some(super::bar::DragVisual { hit: BarHit::Task(idx), pos: p.pos });
        }
        if let Some(fp) = self.flyout_press.as_ref().filter(|p| p.dragging && p.bar == bar)
            && let Some(pos) = fp.bar_pos
            && self.tray_view.preview.as_ref().is_some_and(|pv| pv.promoted && pv.key == fp.key)
        {
            let idx = self.tray_view.shown.iter().position(|ic| order_key(ic) == fp.key)?;
            return Some(super::bar::DragVisual { hit: BarHit::Tray(idx), pos });
        }
        None
    }

    /// Whether screen point `(sx, sy)` is over dock `bar` (with a forgiving margin) and outside the flyout.
    fn over_bar_from_flyout(&self, bar: usize, sx: i32, sy: i32) -> bool {
        let Some(b) = self.bars.get(bar) else { return false };
        let in_flyout = self.flyout.as_ref().and_then(|f| window_rect(f.flyout.hwnd)).is_some_and(|r| r.contains(sx, sy));
        if in_flyout {
            return false;
        }
        let pad = (12.0 * b.monitor.scale).round() as i32;
        sx >= b.rect.left - pad && sx <= b.rect.right + pad && sy >= b.rect.top - pad && sy <= b.rect.bottom + pad
    }

    /// Tray slot index on dock `bar` corresponding to screen point `(sx, sy)`.
    fn bar_tray_slot_at_screen(&self, bar: usize, sx: i32, sy: i32) -> Option<usize> {
        let b = self.bars.get(bar)?;
        let vertical = self.side.is_vertical();
        let pos = if vertical { sy - b.rect.top } else { sx - b.rect.left } as f32 / b.monitor.scale;
        slot_at(&b.parts.tray, pos, vertical)
    }

    /// Whether a dock tray icon dragged on `bar` should be tucked into "^" on release.
    fn tray_drop_into_overflow(&self, bar: usize) -> bool {
        let Some((sx, sy)) = screen_cursor() else { return false };
        let Some(b) = self.bars.get(bar) else { return false };
        if b.part_on_screen(BarHit::Chevron).is_some_and(|r| r.contains(sx, sy)) {
            return true;
        }
        if self
            .flyout
            .as_ref()
            .filter(|f| f.is_overflow())
            .and_then(|f| window_rect(f.flyout.hwnd))
            .is_some_and(|r| r.contains(sx, sy))
        {
            return true;
        }
        let away = (28.0 * b.monitor.scale).round() as i32;
        let slack = (60.0 * b.monitor.scale).round() as i32;
        if self.side.is_vertical() {
            let dx = if sx < b.rect.left { b.rect.left - sx } else if sx > b.rect.right { sx - b.rect.right } else { 0 };
            dx >= away && sy >= b.rect.top - slack && sy <= b.rect.bottom + slack
        } else {
            let dy = if sy < b.rect.top { b.rect.top - sy } else if sy > b.rect.bottom { sy - b.rect.bottom } else { 0 };
            dy >= away && sx >= b.rect.left - slack && sx <= b.rect.right + slack
        }
    }

    /// The pointer moved in the "^" flyout with the button down, over icon
    /// `over`; whether a drag is on.
    pub(super) fn flyout_drag(&mut self, hwnd: windows::Win32::Foundation::HWND, at: (i32, i32), over: Option<usize>) -> bool {
        let far = unsafe { GetSystemMetrics(SM_CXDRAG) }.max(4) * 2;
        let Some(mut p) = self.flyout_press.take() else { return false };
        if !p.dragging {
            if (at.0 - p.at.0).abs().max((at.1 - p.at.1).abs()) < far {
                self.flyout_press = Some(p);
                return false;
            }
            p.dragging = true;
            unsafe {
                SetCapture(hwnd);
            }
            self.tip.hide();
        }
        if let Some((sx, sy)) = screen_cursor()
            && self.over_bar_from_flyout(p.bar, sx, sy)
        {
            let vertical = self.side.is_vertical();
            let bar_pos = self.bars.get(p.bar).map(|b| if vertical { sy - b.rect.top } else { sx - b.rect.left } as f32 / b.monitor.scale);
            let insert_at = self.bar_tray_slot_at_screen(p.bar, sx, sy);
            let next_preview = super::traybar::TrayPreview { key: p.key.clone(), promoted: true, slot: insert_at };
            p.bar_pos = bar_pos;
            let preview_changed = self.tray_view.preview.as_ref() != Some(&next_preview);
            self.tray_view.preview = Some(next_preview);
            self.flyout_press = Some(p);
            if preview_changed {
                self.refresh_tray();
                self.refresh_overflow();
            }
            self.redraw_tray_bars();
            if let Some(fp) = self.flyout_press.as_ref()
                && fp.bar < self.bars.len()
            {
                let slot = self.tray_view.shown.iter().position(|ic| order_key(ic) == fp.key).map(BarHit::Tray).or(Some(BarHit::Chevron));
                self.bars[fp.bar].show_hover(slot, &self.theme);
            }
            return true;
        }
        p.bar_pos = None;
        let had_preview = self.tray_view.preview.take().is_some();
        if had_preview {
            self.refresh_tray();
            self.refresh_overflow();
            self.redraw_tray_bars();
            if let Some(idx) = self.flyout.as_ref().and_then(|f| f.tray.iter().position(|ic| order_key(ic) == p.key)) {
                p.icon = idx;
            }
        }
        if p.bar < self.bars.len() {
            self.bars[p.bar].show_hover(None, &self.theme);
        }
        if let Some(to) = over.filter(|to| *to != p.icon) {
            self.move_tray_icon(true, p.icon, to);
            p.icon = to;
        }
        self.flyout_press = Some(p);
        true
    }

    /// The button came up in the "^" flyout (or capture was lost); whether it
    /// ends a drag (and so isn't a click).
    pub(super) fn flyout_release(&mut self, commit: bool) -> bool {
        let Some(p) = self.flyout_press.take().filter(|p| p.dragging) else { return false };
        let preview = self.tray_view.preview.take();
        unsafe {
            let _ = ReleaseCapture();
        }
        if p.bar < self.bars.len() {
            self.bars[p.bar].show_hover(None, &self.theme);
        }
        if commit
            && (preview.as_ref().is_some_and(|pv| pv.promoted)
                || screen_cursor().is_some_and(|(sx, sy)| self.over_bar_from_flyout(p.bar, sx, sy)))
        {
            self.refresh_tray();
            if let Some(icon) = self
                .tray_view
                .more
                .iter()
                .chain(&self.tray_view.shown)
                .find(|ic| order_key(ic) == p.key)
                .cloned()
            {
                let insert_at = preview
                    .and_then(|pv| pv.slot)
                    .or_else(|| screen_cursor().and_then(|(sx, sy)| self.bar_tray_slot_at_screen(p.bar, sx, sy)));
                self.set_tray_promoted(&icon, true, insert_at);
                return true;
            }
        }
        if preview.is_some() {
            self.refresh_tray();
            self.refresh_overflow();
            self.redraw_tray_bars();
        }
        if commit {
            self.save_tray_order();
        }
        true
    }

    pub(super) fn save_tray_order(&self) {
        self.save("tray_order", &crate::settings::edit::toml_array(&self.cfg.tray_order));
    }

    pub(super) fn on_press(&mut self, i: usize, x: i32, y: i32) {
        let pos = if self.side.is_vertical() { y } else { x } as f32 / self.bars[i].monitor.scale;
        self.press = match self.bars[i].hit(x, y) {
            Some(BarHit::Task(g)) => self.bar_groups(i).get(g).map(|g| Press { bar: i, key: g.key.clone(), at: (x, y), pos, dragging: false, tray: false }),
            Some(BarHit::Tray(k)) => self.tray_view.shown.get(k).map(|ic| Press { bar: i, key: order_key(ic), at: (x, y), pos, dragging: false, tray: true }),
            _ => None,
        };
    }

    /// The pointer moved with the button down; whether a drag is on.
    pub(super) fn on_drag(&mut self, i: usize, x: i32, y: i32) -> bool {
        let far = unsafe { GetSystemMetrics(SM_CXDRAG) }.max(4) * 2;
        let Some(p) = self.press.as_mut().filter(|p| p.bar == i) else { return false };
        if !p.dragging {
            if (x - p.at.0).abs().max((y - p.at.1).abs()) < far {
                return false;
            }
            p.dragging = true;
            let hwnd = self.bars[i].hwnd;
            unsafe {
                SetCapture(hwnd);
            }
            self.tip.hide();
            self.close_peek();
        }
        self.drag_to(i, x, y);
        true
    }

    fn drag_to(&mut self, i: usize, x: i32, y: i32) {
        let vertical = self.side.is_vertical();
        let pos = if vertical { y } else { x } as f32 / self.bars[i].monitor.scale;
        let Some((key, tray)) = self.press.as_mut().map(|p| {
            p.pos = pos;
            (p.key.clone(), p.tray)
        }) else {
            return;
        };
        if tray {
            return self.drag_tray_to(i, &key, pos, vertical);
        }
        let groups = self.bar_groups(i);
        let Some(to) = slot_at(&self.bars[i].parts.tasks, pos, vertical) else {
            self.redraw(i);
            return;
        };
        let Some(from) = groups.iter().position(|g| g.key == key) else {
            self.redraw(i);
            return;
        };
        if let Some(target) = groups.get(to).filter(|_| to != from).cloned() {
            let moved_slot = match (groups[from].pin, target.pin) {
                (Some(a), Some(b)) => {
                    let list = self.cfg.pinned.clone().unwrap_or_default();
                    self.cfg.pinned = Some(moved(&list, a, b));
                    // Pins without an app of their own are told apart by place.
                    if groups.iter().any(|g| g.key.starts_with("pin:")) {
                        self.icons.clear();
                    }
                    self.load_pins();
                    true
                }
                (None, None) => {
                    self.tasks.move_group(&key, &target.key);
                    true
                }
                // Pinned apps stay in front of the rest.
                _ => false,
            };
            if moved_slot {
                self.redraw_all();
                self.set_hover(i, Some(BarHit::Task(to)));
                return;
            }
        }
        self.redraw(i);
    }

    fn drag_tray_to(&mut self, i: usize, key: &str, pos: f32, vertical: bool) {
        if self.tray_drop_into_overflow(i) {
            let next_preview = super::traybar::TrayPreview { key: key.to_string(), promoted: false, slot: None };
            if self.tray_view.preview.as_ref() != Some(&next_preview) {
                self.tray_view.preview = Some(next_preview);
                self.refresh_tray();
                self.refresh_overflow();
                self.redraw_tray_bars();
            }
            let mark = self.bars[i].parts.chevron.is_some().then_some(BarHit::Chevron);
            self.set_hover(i, mark);
            return;
        }
        if self.tray_view.preview.take().is_some() {
            self.refresh_tray();
            self.refresh_overflow();
            self.redraw_tray_bars();
        }
        let Some(to) = slot_at(&self.bars[i].parts.tray, pos, vertical) else {
            self.redraw(i);
            return;
        };
        let Some(from) = self.tray_view.shown.iter().position(|ic| order_key(ic) == key) else {
            self.redraw(i);
            return;
        };
        if from != to {
            self.move_tray_icon(false, from, to);
            self.redraw_tray_bars();
            self.set_hover(i, Some(BarHit::Tray(to)));
            return;
        }
        self.redraw(i);
    }

    /// The button came up, or the drag was broken off. Whether it ends a
    /// drag (and so isn't a click).
    pub(super) fn end_press(&mut self, commit: bool) -> bool {
        let Some(p) = self.press.take().filter(|p| p.dragging) else { return false };
        let preview = self.tray_view.preview.take();
        unsafe {
            let _ = ReleaseCapture();
        }
        if p.tray {
            let drop_overflow = commit && (preview.as_ref().is_some_and(|pv| !pv.promoted) || self.tray_drop_into_overflow(p.bar));
            if preview.is_some() {
                self.refresh_tray();
                self.refresh_overflow();
            }
            if drop_overflow
                && let Some(icon) = self
                    .tray_view
                    .shown
                    .iter()
                    .chain(&self.tray_view.more)
                    .find(|ic| order_key(ic) == p.key)
                    .cloned()
            {
                self.set_tray_promoted(&icon, false, None);
                return true;
            }
            self.redraw_tray_bars();
            if commit {
                self.save_tray_order();
            }
            return true;
        }
        self.redraw(p.bar);
        if commit
            && self.tasks.groups().iter().any(|g| g.key == p.key && g.pin.is_some())
            && let Some(list) = self.cfg.pinned.clone()
        {
            self.save("pinned", &crate::settings::edit::toml_array(&list));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pointer_is_always_over_some_button() {
        let cells: Vec<RectF> = (0..3).map(|i| RectF { x: 0.0, y: 50.0 + 36.0 * i as f32, w: 36.0, h: 36.0 }).collect();
        assert_eq!(slot_at(&cells, 0.0, true), Some(0));
        assert_eq!(slot_at(&cells, 100.0, true), Some(1));
        assert_eq!(slot_at(&cells, 900.0, true), Some(2));
        assert_eq!(slot_at(&[], 10.0, true), None);
    }

    #[test]
    fn a_tray_drag_keeps_the_order_of_the_other_place_and_of_apps_not_running() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let (dock, more, before) = (v(&["a", "b"]), v(&["c", "d", "e"]), v(&["gone", "a", "b", "c", "d", "e"]));
        // In the "^" flyout: e goes first there.
        assert_eq!(tray_order_after(&dock, &more, &before, true, 2, 0), v(&["a", "b", "e", "c", "d", "gone"]));
        // On the dock.
        assert_eq!(tray_order_after(&dock, &more, &before, false, 0, 1), v(&["b", "a", "c", "d", "e", "gone"]));
    }

    #[test]
    fn the_others_make_way() {
        assert_eq!(moved(&["a", "b", "c", "d"], 0, 2), ["b", "c", "a", "d"]);
        assert_eq!(moved(&["a", "b", "c", "d"], 3, 1), ["a", "d", "b", "c"]);
        assert_eq!(moved(&["a"], 0, 4), ["a"]);
    }
}
