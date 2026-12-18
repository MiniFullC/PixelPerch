//! Tray icons on the dock: the ones the person keeps there, the "^"
//! flyout with the rest, clicks passed to their apps, and the tips that
//! name what the pointer rests on.

use std::collections::{HashMap, HashSet};

use windows::Win32::Foundation::{LPARAM, POINT, RECT};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow, GetWindowRect, KillTimer, SetTimer, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP};

use super::bar::{BarHit, TRAY_ICON, centred};
use super::buttons::OpenFlyout;
use super::flyout::{self, Flyout, FlyoutKind, RowHit};
use super::tray::click::{TrayClick, post_click};
use super::tray::host::Icon;
use super::tray::parse::TrayId;
use super::tray::settings::{self, IconSetting};
use super::tray::{in_order, is_mic_sign, order_key, sign_page, split_icons};
use super::tuck::{menu_against, rect_of};
use super::{Host, TIMER_TRAY_MENU, clock, icons};
use crate::config::BarMonitors;
use crate::layout::RectI;
use crate::log;
use crate::render::image::icon_bitmap;
use crate::i18n::tr;

/// What the dock knows of the tray between redraws.
#[derive(Default)]
pub(super) struct TrayView {
    /// On the dock, and under "^", in the order apps added them.
    pub shown: Vec<Icon>,
    pub more: Vec<Icon>,
    /// An app is using the microphone: what Windows says about it.
    pub mic_use: Option<String>,
    /// Windows' choices, read again when the set of icons changes.
    settings: Vec<IconSetting>,
    ids: Vec<TrayId>,
    /// Pictures by icon, picture and size (a failed one is remembered).
    bitmaps: HashMap<(TrayId, isize, i32), Option<ID2D1Bitmap1>>,
    /// The left button's next release ends a double click already sent.
    swallow_up: bool,
    /// Last tray icon sent `WM_MOUSEMOVE` on hover, and when (ms since boot).
    hover_sent: Option<(TrayId, u64)>,
    /// Session fallback for icons whose Windows registry key doesn't exist yet.
    promoted_overrides: HashMap<String, bool>,
    /// Live cross-container drag preview (moving between "^" flyout and dock).
    pub(super) preview: Option<TrayPreview>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TrayPreview {
    pub key: String,
    pub promoted: bool,
    pub slot: Option<usize>,
}

fn guid_of(id: TrayId) -> Option<u128> {
    match id {
        TrayId::Guid(g) => Some(g),
        TrayId::Window(..) => None,
    }
}

fn cursor() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

fn point(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32)
}

impl Host {
    /// Tray icon `from`, on the dock or (`in_more`) in the "^" flyout,
    /// dragged to where icon `to` is.
    pub(super) fn move_tray_icon(&mut self, in_more: bool, from: usize, to: usize) {
        let keys = |v: &[Icon]| v.iter().map(order_key).collect::<Vec<String>>();
        let (dock, more) = (keys(&self.tray_view.shown), keys(&self.tray_view.more));
        let len = if in_more { more.len() } else { dock.len() };
        if from == to || from >= len || to >= len {
            return;
        }
        self.cfg.tray_order = super::drag::tray_order_after(&dock, &more, &self.cfg.tray_order, in_more, from, to);
        self.refresh_tray();
        self.refresh_overflow();
    }

    /// Moves a tray icon between the dock (`promoted = true`) and the "^" overflow
    /// flyout (`promoted = false`), syncing with Windows' `NotifyIconSettings`.
    pub(super) fn set_tray_promoted(&mut self, icon: &Icon, promoted: bool, insert_at: Option<usize>) -> bool {
        if !promoted && super::tray::windows_sign(icon.id) == Some(super::tray::Sign::Privacy) {
            return false;
        }
        self.tray_view.settings = settings::read_settings();
        let saved = settings::set_promoted(&mut self.tray_view.settings, guid_of(icon.id), icon.uid, &icon.exe, promoted);
        let key = order_key(icon);
        if saved {
            self.tray_view.promoted_overrides.remove(&key);
        } else {
            self.tray_view.promoted_overrides.insert(key.clone(), promoted);
        }
        let mut dock: Vec<String> = self.tray_view.shown.iter().map(order_key).filter(|k| k != &key).collect();
        let mut more: Vec<String> = self.tray_view.more.iter().map(order_key).filter(|k| k != &key).collect();
        if promoted {
            let at = insert_at.unwrap_or(dock.len()).min(dock.len());
            dock.insert(at, key);
        } else {
            more.insert(0, key);
        }
        let mut all = [dock, more].concat();
        let away: Vec<String> = self.cfg.tray_order.iter().filter(|k| !all.contains(k)).cloned().collect();
        all.extend(away);
        self.cfg.tray_order = all;
        self.refresh_tray();
        self.refresh_overflow();
        self.redraw_tray_bars();
        self.save_tray_order();
        true
    }

    /// Windows' choice of icons may have changed (the person was just in
    /// Settings): read it again, and redraw if the dock's icons change.
    pub(super) fn recheck_tray_settings(&mut self) {
        if self.tray.is_none() {
            return;
        }
        let before: Vec<TrayId> = self.tray_view.shown.iter().map(|i| i.id).collect();
        self.tray_view.ids.clear();
        self.refresh_tray();
        let after: Vec<TrayId> = self.tray_view.shown.iter().map(|i| i.id).collect();
        if before != after {
            self.refresh_overflow();
            self.redraw_tray_bars();
        }
    }

    /// Drops the icons of apps that are gone, and shows the rest.
    pub(super) fn sweep_tray(&mut self) {
        if self.tray.as_ref().is_some_and(|t| t.remove_dead()) {
            self.on_tray_changed();
        }
    }

    /// Reads the icons again from the receiver.
    pub(super) fn refresh_tray(&mut self) {
        let Some(t) = &self.tray else {
            self.tray_view = TrayView::default();
            return;
        };
        let all = t.snapshot();
        let view = &mut self.tray_view;
        let ids: Vec<TrayId> = all.iter().map(|i| i.id).collect();
        if ids != view.ids {
            view.settings = settings::read_settings();
            view.ids = ids;
        }
        let s = &view.settings;
        let overrides = &view.promoted_overrides;
        let preview = view.preview.as_ref();
        let (shown, more) = split_icons(&all, |i| {
            let key = order_key(i);
            if let Some(p) = preview
                && p.key == key
            {
                return p.promoted;
            }
            overrides
                .get(&key)
                .copied()
                .unwrap_or_else(|| settings::is_promoted(s, guid_of(i.id), i.uid, &i.exe))
        });
        let mut shown = in_order(shown, &self.cfg.tray_order);
        let mut more = in_order(more, &self.cfg.tray_order);
        if let Some(p) = preview {
            if p.promoted {
                if let Some(from) = shown.iter().position(|ic| order_key(ic) == p.key) {
                    let item = shown.remove(from);
                    let to = p.slot.unwrap_or(shown.len()).min(shown.len());
                    shown.insert(to, item);
                }
            } else if let Some(from) = more.iter().position(|ic| order_key(ic) == p.key) {
                let item = more.remove(from);
                more.insert(0, item);
            }
        }
        view.mic_use = shown.iter().find(|i| is_mic_sign(i.id)).map(|i| i.tip.clone());
        view.shown = shown;
        view.more = more;
        if hides_windows_mic(self.cfg.mic, self.mic_button().is_some()) {
            self.tray_view.shown.retain(|i| !is_mic_sign(i.id));
        }
        let view = &mut self.tray_view;
        // Pictures of icons that changed or went are forgotten.
        let live: HashSet<(TrayId, isize)> = all.iter().filter_map(|i| Some((i.id, i.icon.as_ref()?.handle().0 as isize))).collect();
        view.bitmaps.retain(|(id, h, _), _| live.contains(&(*id, *h)));
    }

    fn tray_bitmap(&mut self, icon: &Icon, scale: f32) -> Option<ID2D1Bitmap1> {
        let h = icon.icon.as_ref()?.handle();
        let px = icons::native_icon_px(TRAY_ICON, scale);
        let key = (icon.id, h.0 as isize, px);
        if let Some(b) = self.tray_view.bitmaps.get(&key) {
            return b.clone();
        }
        let b = icon_bitmap(&self.dev, h, px.max(1) as u32).map_err(|e| log::debug(&format!("tray icon picture failed: {e}"))).ok();
        self.tray_view.bitmaps.insert(key, b.clone());
        b
    }

    /// The main dock: the primary monitor's (or the first when none is marked).
    pub(super) fn main_bar(&self) -> Option<usize> {
        self.bars.iter().position(|b| b.monitor.primary).or((!self.bars.is_empty()).then_some(0))
    }

    /// Whether dock `i` shows the tray icons and "^" button.
    pub(super) fn bar_has_tray(&self, i: usize) -> bool {
        bar_shows_tray(self.cfg.tray, self.main_bar(), i)
    }

    /// Redraws every dock that shows the tray.
    pub(super) fn redraw_tray_bars(&mut self) {
        for i in 0..self.bars.len() {
            if self.bar_has_tray(i) {
                self.redraw(i);
            }
        }
    }

    /// What dock `i` shows of the tray: its icons' pictures, and the "^"
    /// button (whether its flyout is open on this dock) when some are kept off it.
    pub(super) fn tray_scene(&mut self, i: usize) -> (Vec<Option<ID2D1Bitmap1>>, Option<bool>) {
        if !self.bar_has_tray(i) {
            return (Vec::new(), None);
        }
        let scale = self.bars[i].monitor.scale;
        let shown = self.tray_view.shown.clone();
        let cells = shown.iter().map(|ic| self.tray_bitmap(ic, scale)).collect();
        let open = self.flyout.as_ref().is_some_and(|f| f.flyout.kind == FlyoutKind::TrayOverflow && f.bar == i);
        (cells, (!self.tray_view.more.is_empty()).then_some(open))
    }

    /// Tells the receiver where the shown icons are, for apps that ask.
    /// When `bar` is given (e.g. a click or hover on another screen), its
    /// rects are reported so apps open their popups on that screen.
    pub(super) fn publish_tray_rects_for(&self, bar: Option<usize>) {
        let Some(t) = &self.tray else { return };
        let mut rects = Vec::new();
        let target = bar.filter(|&i| i < self.bars.len() && self.bar_has_tray(i)).or_else(|| self.main_bar());
        let push_rect = |rects: &mut Vec<(TrayId, RectI)>, ic: &Icon, r: RectI| {
            rects.push((ic.id, r));
            if matches!(ic.id, TrayId::Guid(_)) {
                rects.push((TrayId::Window(ic.hwnd, ic.uid), r));
            }
        };
        if let Some(i) = target {
            for (k, ic) in self.tray_view.shown.iter().enumerate() {
                if let Some(r) = self.bars[i].part_on_screen(BarHit::Tray(k)) {
                    push_rect(&mut rects, ic, r);
                }
            }
        }
        if let Some(f) = self.flyout.as_ref().filter(|f| f.flyout.kind == FlyoutKind::TrayOverflow) {
            let mut win = RECT::default();
            if unsafe { GetWindowRect(f.flyout.hwnd, &mut win) }.is_ok() {
                let (s, px) = (f.flyout.scale(), |v: f32, s: f32| (v * s).round() as i32);
                for (c, ic) in flyout::overflow_cells(f.tray.len()).iter().zip(&f.tray) {
                    let r = RectI { left: win.left + px(c.x, s), top: win.top + px(c.y, s), right: win.left + px(c.x + c.w, s), bottom: win.top + px(c.y + c.h, s) };
                    push_rect(&mut rects, ic, r);
                }
            }
        }
        t.set_rects(rects);
    }

    /// A click on dock `i`'s tray icon `k`.
    pub(super) fn click_tray(&mut self, i: usize, k: usize, msg: u32) {
        if let Some(icon) = self.tray_view.shown.get(k).cloned() {
            self.tray_click(i, &icon, msg);
        }
    }

    /// Passes a button message on an icon on dock `i` to its app as Windows does.
    fn tray_click(&mut self, i: usize, icon: &Icon, msg: u32) {
        let click = match msg {
            WM_LBUTTONDBLCLK => {
                self.tray_view.swallow_up = true;
                TrayClick::Double
            }
            WM_LBUTTONUP if std::mem::take(&mut self.tray_view.swallow_up) => return,
            WM_LBUTTONUP => TrayClick::Left,
            WM_RBUTTONUP => TrayClick::Right,
            _ => return,
        };
        self.tip.hide();
        if let Some(page) = sign_page(icon.id) {
            if click != TrayClick::Double {
                crate::controls::system::open(page);
            }
            return;
        }
        self.publish_tray_rects_for(Some(i));
        let silent = self.tray.as_ref().is_some_and(|t| t.is_silent(icon.id));
        if !post_click(icon, click, cursor()) {
            // Its app is gone without saying so.
            if let Some(t) = &self.tray {
                t.remove_window(icon.hwnd);
            }
            self.on_tray_changed();
        } else if silent {
            self.click_silent(i, icon, click);
        }
    }

    /// A click whose app hasn't said where clicks go: it is asked once more,
    /// and meanwhile its program can be opened.
    fn click_silent(&mut self, bar: usize, icon: &Icon, click: TrayClick) {
        if let Some(t) = &self.tray {
            t.ask_silent();
        }
        let Some(i) = (bar < self.bars.len()).then_some(bar).or_else(|| self.main_bar()) else { return };
        if click == TrayClick::Right {
            let on_dock = self.tray_view.shown.iter().position(|s| s.id == icon.id);
            let anchor = self.bars[i].part_on_screen(on_dock.map_or(BarHit::Chevron, BarHit::Tray));
            self.silent_menu(i, icon, anchor);
        } else if click == TrayClick::Left {
            crate::controls::system::open(&icon.exe);
        }
    }

    /// "^": opens the flyout with the icons kept off the dock, or closes it.
    pub(super) fn toggle_overflow(&mut self, i: usize) {
        let kind = FlyoutKind::TrayOverflow;
        if let Some(f) = self.flyout.as_ref().filter(|f| f.flyout.kind == kind) {
            let same = f.bar == i;
            self.close_flyout();
            if same {
                return;
            }
        }
        self.sweep_tray();
        let last = self.last_close.as_ref().filter(|(_, b, _)| *b == i).map(|(k, _, t)| (k, *t));
        if !flyout::should_reopen(last, &kind, super::buttons::now_ms()) || self.tray_view.more.is_empty() {
            return;
        }
        let Some(anchor) = self.bars[i].part_on_screen(BarHit::Chevron) else { return };
        self.tip.hide();
        let icons = self.tray_view.more.clone();
        let size = flyout::overflow_size(icons.len());
        match Flyout::open(&self.dev, &self.theme, kind, anchor, &self.bars[i].monitor, self.side, size) {
            Ok(f) => {
                let open = OpenFlyout::tray(f, i, anchor, icons);
                self.draw_overflow(&open);
                open.flyout.show();
                self.replace_flyout(open);
                self.redraw(i);
                self.publish_tray_rects_for(Some(i));
            }
            Err(e) => log::debug(&format!("taskbar tray flyout failed: {e}")),
        }
    }

    fn draw_overflow(&mut self, f: &OpenFlyout) {
        let scale = f.flyout.scale();
        let pictures: Vec<Option<ID2D1Bitmap1>> = f.tray.iter().map(|ic| self.tray_bitmap(ic, scale)).collect();
        let cells = flyout::overflow_cells(f.tray.len());
        let res = f.flyout.draw(&self.dev, &self.text, &self.theme, |p| {
            for (c, bmp) in cells.iter().zip(&pictures) {
                if let Some(bmp) = bmp {
                    p.crisp_image(bmp, centred(*c, TRAY_ICON));
                }
            }
        });
        if let Err(e) = res {
            log::debug(&format!("taskbar tray flyout draw failed: {e}"));
        }
    }

    /// Keeps an open "^" flyout in step with the icons.
    pub(super) fn refresh_overflow(&mut self) {
        let Some(f) = self.flyout.as_ref().filter(|f| f.flyout.kind == FlyoutKind::TrayOverflow) else { return };
        // The same icons, in any order: drawn again in place (a drag in it
        // goes on).
        let ids = |v: &[Icon]| v.iter().map(|i| i.id).collect::<HashSet<_>>();
        if self.tray_view.more.is_empty() {
            self.close_flyout();
        } else if f.tray.len() == self.tray_view.more.len() && ids(&f.tray) == ids(&self.tray_view.more) {
            let mut open = self.flyout.take();
            if let Some(o) = open.as_mut() {
                o.tray = self.tray_view.more.clone();
                self.draw_overflow(o);
            }
            self.flyout = open;
        } else {
            // Icons came or went: the flyout takes its new size.
            let bar = f.bar;
            self.close_flyout();
            self.last_close = None;
            self.toggle_overflow(bar);
        }
    }

    /// The open flyout lost the focus, or Esc was pressed: it closes. The "^"
    /// flyout stays while the menu of an icon in it is open, as Windows'
    /// does, and the dock with it (#142).
    pub(super) fn on_flyout_left(&mut self) {
        let Some(f) = self.flyout.as_ref() else { return };
        let hwnd = f.flyout.hwnd;
        if self.tray_menu_open() && unsafe { SetTimer(Some(hwnd), TIMER_TRAY_MENU, TRAY_MENU_MS, None) } != 0 {
            return;
        }
        self.close_flyout();
    }

    /// Looks whether that menu has gone.
    pub(super) fn on_tray_menu_timer(&mut self) {
        let Some(hwnd) = self.flyout.as_ref().map(|f| f.flyout.hwnd) else { return };
        // Clicked again, it has the focus and closes by losing it.
        let focused = unsafe { GetForegroundWindow() } == hwnd;
        if !focused && self.tray_menu_open() {
            return;
        }
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_TRAY_MENU);
        }
        if !focused {
            self.close_flyout();
        }
    }

    fn tray_menu_open(&self) -> bool {
        let Some(f) = self.flyout.as_ref().filter(|f| f.is_overflow()) else { return false };
        let (Some(at), Some(b), Some(r)) = (self.tray_menu, self.bars.get(f.bar), rect_of(f.flyout.hwnd)) else { return false };
        waits_for_menu(super::buttons::now_ms().saturating_sub(at), || menu_against(r, b.monitor.rect))
    }

    /// A button message in the "^" flyout (client px).
    pub(super) fn overflow_click(&mut self, msg: u32, lp: windows::Win32::Foundation::LPARAM) {
        let Some(f) = self.flyout.as_ref() else { return };
        let bar = f.bar;
        let (px, py) = point(lp);
        let (x, y) = f.flyout.to_dip(px, py);
        let cells = flyout::overflow_cells(f.tray.len());
        if let Some(icon) = flyout::menu_hit(&cells, x, y).and_then(|k| f.tray.get(k).cloned()) {
            self.tray_menu = (msg == WM_RBUTTONUP).then(super::buttons::now_ms);
            self.tray_click(bar, &icon, msg);
        }
    }

    /// The volume changed: a tip up over the speaker says the new level at
    /// once, not only when the pointer comes back (#60).
    pub(super) fn update_sound_tip(&mut self, volume: Option<(f32, bool)>) {
        let Some((key, BarHit::Sound)) = self.hover else { return };
        if !self.tip.is_shown() {
            return;
        }
        let Some(i) = self.bars.iter().position(|b| b.hwnd.0 as isize == key) else { return };
        let Some(anchor) = self.bars[i].part_on_screen(BarHit::Sound) else { return };
        let mon = self.bars[i].monitor.clone();
        let words = if volume.is_some() { sound_words(volume) } else { sound_tip() };
        self.tip.update(&self.dev, &self.text, &self.theme, &words, anchor, &mon, self.side);
    }

    /// Forwards pointer motion on dock `i`'s tray icon `k` immediately so apps
    /// show their hover popups without waiting for `WM_MOUSEHOVER`.
    pub(super) fn hover_tray_move(&mut self, i: usize, k: usize) {
        if self.flyout.is_some() || self.press.is_some() {
            return;
        }
        let Some(ic) = self.tray_view.shown.get(k).cloned() else { return };
        let now = super::buttons::now_ms();
        if self.tray_view.hover_sent.is_some_and(|(id, at)| id == ic.id && now.saturating_sub(at) < TRAY_MOVE_MS) {
            return;
        }
        self.tray_view.hover_sent = Some((ic.id, now));
        self.publish_tray_rects_for(Some(i));
        post_click(&ic, TrayClick::Hover, cursor());
    }

    /// Tells a tray icon that the pointer left it (`NIN_POPUPCLOSE` for v4 icons).
    pub(super) fn leave_tray_hover(&mut self, prev: Option<(isize, BarHit)>, next: Option<(isize, BarHit)>) {
        if prev == next {
            return;
        }
        if let Some((_, BarHit::Tray(k))) = prev {
            self.tray_view.hover_sent = None;
            if let Some(ic) = self.tray_view.shown.get(k).cloned() {
                post_click(&ic, TrayClick::PopupClose, cursor());
            }
        }
    }

    /// Forwards pointer motion/leave for icons inside the "^" overflow flyout.
    pub(super) fn overflow_hover(&mut self, bar: usize, prev: Option<RowHit>, next: Option<RowHit>) {
        if prev != next
            && let Some(RowHit::Open(k)) = prev
        {
            self.tray_view.hover_sent = None;
            if let Some(ic) = self.flyout.as_ref().and_then(|f| f.tray.get(k)).cloned() {
                post_click(&ic, TrayClick::PopupClose, cursor());
            }
        }
        let Some(RowHit::Open(k)) = next else { return };
        let Some(ic) = self.flyout.as_ref().and_then(|f| f.tray.get(k)).cloned() else { return };
        let now = super::buttons::now_ms();
        if self.tray_view.hover_sent.is_some_and(|(id, at)| id == ic.id && now.saturating_sub(at) < TRAY_MOVE_MS) {
            return;
        }
        self.tray_view.hover_sent = Some((ic.id, now));
        self.publish_tray_rects_for(Some(bar));
        post_click(&ic, TrayClick::Hover, cursor());
    }

    /// The pointer has rested on a part of dock `i`: its tip (and, on a tray
    /// icon, the hover its app may want).
    pub(super) fn on_bar_hover(&mut self, i: usize) {
        let key = self.bars[i].hwnd.0 as isize;
        let Some(part) = self.hover.filter(|(h, _)| *h == key).map(|(_, p)| p) else { return };
        if self.flyout.is_some() || self.press.is_some() {
            return;
        }
        if let BarHit::Task(g) = part
            && self.show_peek(i, g)
        {
            return;
        }
        let text = match part {
            BarHit::Tray(k) => match self.tray_view.shown.get(k).cloned() {
                Some(ic) => {
                    self.publish_tray_rects_for(Some(i));
                    post_click(&ic, TrayClick::Hover, cursor());
                    post_click(&ic, TrayClick::PopupOpen, cursor());
                    ic.tip
                }
                None => String::new(),
            },
            BarHit::Task(g) => self.task_tip(i, g),
            BarHit::Clock => clock::long_date(),
            BarHit::Start => tr("Start").into(),
            BarHit::Search => tr("Search").into(),
            BarHit::Chevron => tr("Show hidden icons").into(),
            BarHit::More => tr("More apps").into(),
            BarHit::Mic => match (&self.tray_view.mic_use, self.mic) {
                (_, Some(true)) => tr("Microphone is muted").into(),
                (Some(who), _) if !who.is_empty() => who.clone(),
                (Some(_), _) => tr("Microphone in use").into(),
                _ => tr("Microphone").into(),
            },
            BarHit::Lang => tr("Keyboard language").into(),
            BarHit::Battery => String::new(),
            // While its speed shows, that is the tip.
            BarHit::Net if self.speed.is_some() => return,
            BarHit::Net => self.speed_tip(None),
            BarHit::Sound => sound_tip(),
            BarHit::Quick => tr("Quick settings").into(),
            BarHit::Desktop => tr("Show desktop").into(),
        };
        let Some(anchor) = self.bars[i].part_on_screen(part) else { return };
        let mon = self.bars[i].monitor.clone();
        self.tip.show(&self.dev, &self.text, &self.theme, &text, anchor, &mon, self.side);
    }
}

/// "Volume 45%", or "Muted".
fn sound_tip() -> String {
    sound_words(crate::controls::audio::Audio::new().ok().and_then(|a| a.volume()))
}

/// The speaker tip's words for a level and mute.
fn sound_words(volume: Option<(f32, bool)>) -> String {
    match volume {
        Some((_, true)) => tr("Muted").into(),
        Some((level, false)) => format!("{} {}%", tr("Volume"), (level * 100.0).round() as u8),
        None => tr("Sound").into(),
    }
}

/// Minimum interval between repeated `WM_MOUSEMOVE` forwards to the same tray icon.
const TRAY_MOVE_MS: u64 = 32;
/// How often an icon's open menu is looked for.
const TRAY_MENU_MS: u32 = 150;
/// How long an app may take to put up its menu.
const MENU_COMES_MS: u64 = 700;

/// Whether the "^" flyout stays, `since` ms after a right click in it.
fn waits_for_menu(since: u64, open: impl FnOnce() -> bool) -> bool {
    since < MENU_COMES_MS || open()
}

/// Whether dock `i` shows the tray icons and "^" button.
pub(super) fn bar_shows_tray(mode: BarMonitors, main: Option<usize>, i: usize) -> bool {
    match mode {
        BarMonitors::All => true,
        BarMonitors::Primary => main == Some(i),
    }
}

/// Whether Windows' own "microphone in use" icon leaves the dock's tray:
/// when the dock's mic is off in Settings (no mic shows at all), or when
/// the dock's own mic button already says it.
fn hides_windows_mic(dock_mic: bool, own_button: bool) -> bool {
    !dock_mic || own_button
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_speaker_tip_says_the_level_or_muted() {
        assert_eq!(sound_words(Some((0.45, false))), "Volume 45%");
        assert_eq!(sound_words(Some((0.45, true))), "Muted");
        assert_eq!(sound_words(None), "Sound");
    }

    #[test]
    fn windows_mic_icon_is_hidden_when_the_dock_mic_is_off() {
        // Off in Settings: no mic of any kind on the dock.
        assert!(hides_windows_mic(false, false));
        // On, with its own button: that button says it.
        assert!(hides_windows_mic(true, true));
        // On, but this PC has no mic button: Windows' sign stays.
        assert!(!hides_windows_mic(true, false));
    }

    #[test]
    fn the_flyout_stays_while_an_icons_menu_comes_and_is_open() {
        assert!(waits_for_menu(50, || false), "the menu is on its way");
        assert!(waits_for_menu(60_000, || true), "as long as it is open");
        assert!(!waits_for_menu(MENU_COMES_MS, || false), "none came, or it has gone");
    }

    #[test]
    fn tray_shows_only_on_main_screen_or_on_every_screen() {
        assert!(bar_shows_tray(BarMonitors::Primary, Some(0), 0));
        assert!(!bar_shows_tray(BarMonitors::Primary, Some(0), 1));
        assert!(bar_shows_tray(BarMonitors::Primary, Some(1), 1));
        assert!(!bar_shows_tray(BarMonitors::Primary, Some(1), 0));
        assert!(!bar_shows_tray(BarMonitors::Primary, None, 0));
        assert!(bar_shows_tray(BarMonitors::All, Some(0), 0));
        assert!(bar_shows_tray(BarMonitors::All, Some(0), 1));
        assert!(bar_shows_tray(BarMonitors::All, Some(1), 0));
    }
}
