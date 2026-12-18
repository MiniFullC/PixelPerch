//! Settings' app pickers (#27): which assistants the AI tab shows (with drag
//! reordering), adding custom websites/programs via input fields with optional
//! custom icons, and the music player the island follows.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};

use super::widgets::{self, INSET, Look, Pointer, R_CONTROL, WHITE, faint, lit};
use crate::ai::{self, Entry, LINKS};
use crate::config::{AiApp, Config, Rgba};
use crate::i18n::tr;
use crate::layout::RectF;
use crate::log;
use crate::ui::painter::{Align, Painter, TextStyle};

const MAX_INPUT_CHARS: usize = 512;

/// Which input field in the "Add your own" card has focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftField {
    Url,
    Name,
}

/// Editable draft for adding a custom AI website or program.
#[derive(Clone, Debug, Default)]
pub struct AiDraft {
    pub url: String,
    pub name: String,
    pub icon: Option<String>,
    pub focus: Option<DraftField>,
    pub selected_all: bool,
}

impl AiDraft {
    pub fn active_text(&mut self) -> Option<&mut String> {
        match self.focus? {
            DraftField::Url => Some(&mut self.url),
            DraftField::Name => Some(&mut self.name),
        }
    }

    pub fn focus_field(&mut self, field: DraftField) {
        self.focus = Some(field);
        self.selected_all = false;
    }

    pub fn unfocus(&mut self) {
        self.focus = None;
        self.selected_all = false;
    }

    pub fn type_char(&mut self, c: char) -> bool {
        if self.focus.is_none() {
            return false;
        }
        if c == '\u{1}' {
            self.selected_all = self.active_text().is_some_and(|s| !s.is_empty());
            return true;
        }
        let was_selected = std::mem::take(&mut self.selected_all);
        let Some(text) = self.active_text() else { return false };
        match c {
            '\u{8}' => {
                if was_selected {
                    text.clear();
                } else {
                    text.pop();
                }
                true
            }
            '\u{1B}' => {
                self.unfocus();
                true
            }
            c if c.is_control() => false,
            c => {
                if was_selected {
                    text.clear();
                }
                if text.chars().count() < MAX_INPUT_CHARS {
                    text.push(c);
                }
                true
            }
        }
    }

    pub fn paste(&mut self, pasted: &str) -> bool {
        let clean: String = pasted.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return false;
        }
        let was_selected = std::mem::take(&mut self.selected_all);
        let Some(text) = self.active_text() else { return false };
        if was_selected {
            text.clear();
        }
        let left = MAX_INPUT_CHARS.saturating_sub(text.chars().count());
        text.extend(clean.chars().take(left));
        true
    }

    pub fn clear(&mut self) {
        self.url.clear();
        self.name.clear();
        self.icon = None;
        self.selected_all = false;
    }
}

/// What a press does here.
#[derive(Clone, Debug, PartialEq)]
pub enum AppsHit {
    /// An assistant chip in the ordered grid: (order_key, optional built-in show toggle on click).
    Assistant(String, Option<(&'static str, bool)>),
    /// Takes the user's own assistant number `n` away.
    Remove(usize),
    /// Opens a file picker to override the icon of custom assistant `n`.
    PickExistingIcon(usize),
    /// Clears the custom icon override of custom assistant `n` back to default.
    ClearExistingIcon(usize),
    Add(AiApp),
    /// Focuses an input box in the custom add form.
    Focus(DraftField),
    /// Picks a custom icon file for the draft being added.
    PickDraftIcon,
    /// Clears the custom icon file from the draft.
    ClearDraftIcon,
    /// Submits the custom add form.
    SubmitAdd,
    /// The player to follow; "" = the one playing.
    Player(String),
}

/// From the row's top to the first chip; chips' least width, height and gap.
const TOP: f32 = 60.0;
const CHIP_W: f32 = 150.0;
const CHIP_H: f32 = 42.0;
const GAP: f32 = 10.0;
const LINE_H: f32 = 20.0;
const INPUT_H: f32 = 32.0;
const BUTTON_H: f32 = 30.0;
/// Under the last thing in a row.
const BOTTOM: f32 = 20.0;

fn in_row(w: f32) -> usize {
    ((w - 2.0 * INSET + GAP) / (CHIP_W + GAP)).max(1.0) as usize
}

/// Chip number `i`, the chips sharing the card's width.
fn chip_at(r: RectF, top: f32, i: usize) -> RectF {
    let n = in_row(r.w);
    let w = (r.w - 2.0 * INSET - (n - 1) as f32 * GAP) / n as f32;
    RectF { x: r.x + INSET + (i % n) as f32 * (w + GAP), y: top + (i / n) as f32 * (CHIP_H + GAP), w, h: CHIP_H }
}

fn grid_h(count: usize, w: f32) -> f32 {
    if count == 0 { 0.0 } else { count.div_ceil(in_row(w)) as f32 * (CHIP_H + GAP) - GAP }
}

fn note(p: &mut Painter, r: RectF, y: f32, words: &str) {
    let st = TextStyle { size: 12.0, color: faint(0x80), ..TextStyle::default() };
    p.text(words, RectF { x: r.x + INSET, y, w: r.w - 2.0 * INSET, h: LINE_H }, &st);
}

// --- Which assistants the AI tab shows ---------------------------------

pub fn assistants_height(cfg: &Config, w: f32) -> f32 {
    TOP + grid_h(LINKS.len() + cfg.ai.apps.len(), w) + BOTTOM
}

/// All assistants (built-in and user's own) in `cfg.ai.order`; drag any chip
/// to reorder, click built-in chips to show/hide, and edit icon / remove on custom ones.
pub fn draw_assistants(
    p: &mut Painter,
    ptr: &Pointer,
    r: RectF,
    cfg: &Config,
    dragging_key: Option<&str>,
    hits: &mut Vec<(RectF, AppsHit)>,
) {
    let top = r.y + TOP;
    let entries = ai::ordered_entries(&cfg.ai);
    let accent = p.theme.accent;
    for (i, entry) in entries.iter().enumerate() {
        let chip = chip_at(r, top, i);
        let key = entry.order_key();
        let is_dragged = dragging_key.is_some_and(|k| k.eq_ignore_ascii_case(&key));
        match entry {
            Entry::BuiltIn(l) => {
                let shown = !ai::is_hidden(&cfg.ai, l.id);
                widgets::chip(p, ptr, chip, l.name, None, shown);
                hits.push((chip, AppsHit::Assistant(key, Some((l.id, !shown)))));
            }
            Entry::Own(j, a) => {
                let has_custom_icon = a.icon.as_deref().is_some_and(|s| !s.trim().is_empty());
                let kind = if has_custom_icon {
                    tr("Custom icon")
                } else if ai::is_site(&a.target) {
                    tr("Website")
                } else {
                    tr("App")
                };
                widgets::own_chip(p, ptr, chip, &a.name, Some(kind));
                hits.push((chip, AppsHit::Assistant(key, None)));
                let x_btn = RectF { x: chip.x + chip.w - 26.0, w: 22.0, ..chip };
                widgets::cross(p, ptr, x_btn, 9.0);
                hits.push((x_btn, AppsHit::Remove(*j)));

                let icon_btn = RectF { x: x_btn.x - 24.0, w: 22.0, ..chip };
                let icon_col = if ptr.look(icon_btn) != Look::Idle { WHITE } else if has_custom_icon { accent } else { faint(0x90) };
                p.icon('\u{E91B}', icon_btn, 11.0, icon_col);
                hits.push((icon_btn, AppsHit::PickExistingIcon(*j)));

                if has_custom_icon {
                    let clear_btn = RectF { x: icon_btn.x - 20.0, w: 18.0, ..chip };
                    let clr_col = if ptr.look(clear_btn) != Look::Idle { WHITE } else { faint(0x78) };
                    p.icon('\u{E7A7}', clear_btn, 10.0, clr_col);
                    hits.push((clear_btn, AppsHit::ClearExistingIcon(*j)));
                }
            }
        }
        if is_dragged {
            p.round_rect(chip, R_CONTROL, Rgba(accent.0, accent.1, accent.2, 0x30));
            p.round_rect(RectF { x: chip.x + 1.0, y: chip.y + chip.h - 2.5, w: chip.w - 2.0, h: 2.5 }, 1.25, accent);
        }
    }
}

/// Reorders `ai.order` by moving `from_key` to the position of `to_key`.
pub fn order_after_move(cfg: &Config, from_key: &str, to_key: &str) -> Option<Vec<String>> {
    if from_key.eq_ignore_ascii_case(to_key) {
        return None;
    }
    let mut keys: Vec<String> = ai::ordered_entries(&cfg.ai).into_iter().map(|e| e.order_key()).collect();
    let from = keys.iter().position(|k| k.eq_ignore_ascii_case(from_key))?;
    let to = keys.iter().position(|k| k.eq_ignore_ascii_case(to_key))?;
    let item = keys.remove(from);
    keys.insert(to, item);
    Some(keys)
}

/// `ai.hidden` after showing or hiding `id`; the last tile shown stays.
pub fn hidden_after(cfg: &Config, id: &str, show: bool) -> Option<Vec<String>> {
    let list: Vec<String> = if show {
        cfg.ai.hidden.iter().filter(|h| *h != id).cloned().collect()
    } else {
        cfg.ai.hidden.iter().cloned().chain([id.to_string()]).collect()
    };
    let left = crate::config::AiCfg { hidden: list.clone(), order: cfg.ai.order.clone(), apps: cfg.ai.apps.clone() };
    (show || !ai::tiles(&left).is_empty()).then_some(list)
}

// --- Adding one's own ---------------------------------------------------

/// The apps Windows lists (name, AppUserModelID), once read.
static APPS: Mutex<Option<Vec<(String, String)>>> = Mutex::new(None);
static LOOKING: AtomicBool = AtomicBool::new(false);

/// Reads the apps on this PC again, on a thread of its own.
pub fn look_again() {
    if LOOKING.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Ok(mut a) = APPS.lock() {
        *a = None;
    }
    let spawned = std::thread::Builder::new().name("settings-apps".into()).spawn(|| {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let list = crate::search::shell::app_list();
        if let Ok(mut a) = APPS.lock() {
            *a = Some(list);
        }
        LOOKING.store(false, Ordering::SeqCst);
    });
    if let Err(e) = spawned {
        log::debug(&format!("settings apps: {e}"));
        LOOKING.store(false, Ordering::SeqCst);
    }
}

/// Whether the apps are still being read.
pub fn looking() -> bool {
    LOOKING.load(Ordering::SeqCst)
}

/// The assistants on this PC not added yet; None while still looking.
fn found(cfg: &Config) -> Option<Vec<AiApp>> {
    APPS.lock().ok()?.as_ref().map(|list| ai::found(list, &cfg.ai))
}

/// What shows in the found part: the apps, or a line saying why none.
enum Found {
    Apps(Vec<AiApp>),
    Words(&'static str),
}

fn found_part(cfg: &Config) -> Found {
    if !ai::has_room(&cfg.ai) {
        return Found::Words(k!("The AI tab is full: hide one to add another."));
    }
    match found(cfg) {
        None => Found::Words(k!("Looking for apps on this PC\u{2026}")),
        Some(list) if list.is_empty() => Found::Words(k!("No AI apps found on this PC.")),
        Some(list) => Found::Apps(list),
    }
}

pub fn add_height(cfg: &Config, w: f32) -> f32 {
    let part = match found_part(cfg) {
        Found::Apps(list) => grid_h(list.len(), w),
        Found::Words(_) => LINE_H,
    };
    TOP + part + GAP + LINE_H + 8.0 + INPUT_H + 10.0 + BUTTON_H + BOTTOM
}

fn draw_input(p: &mut Painter, ptr: &Pointer, r: RectF, text: &str, hint: &str, focused: bool, selected_all: bool) {
    let accent = p.theme.accent;
    let fill = if focused { lit(0x16, ptr.look(r)) } else { lit(0x0E, ptr.look(r)) };
    p.round_rect(r, R_CONTROL, fill);
    if focused {
        p.round_rect(RectF { x: r.x + 2.0, y: r.y + r.h - 2.0, w: (r.w - 4.0).max(0.0), h: 2.0 }, 1.0, accent);
    } else {
        p.round_rect(RectF { x: r.x + 2.0, y: r.y + r.h - 1.0, w: (r.w - 4.0).max(0.0), h: 1.0 }, 0.5, faint(0x28));
    }
    let inner = RectF { x: r.x + 10.0, y: r.y + 6.0, w: (r.w - 20.0).max(0.0), h: r.h - 12.0 };
    let hinting = text.is_empty() && !focused;
    let (shown, color) = if hinting { (hint, faint(0x70)) } else { (text, WHITE) };
    let st = TextStyle { size: 12.5, color, ..TextStyle::default() };
    let tw = p.text_width(shown, &st).ceil();
    let over = if focused { (tw + 3.0 - inner.w).max(0.0) } else { 0.0 };
    p.push_clip(inner);
    if focused && selected_all && !text.is_empty() {
        p.round_rect(
            RectF { x: inner.x - 1.0, y: inner.y + 1.0, w: (tw + 3.0).min(inner.w), h: inner.h - 2.0 },
            2.5,
            Rgba(accent.0, accent.1, accent.2, 0x60),
        );
    }
    if over > 0.0 {
        p.text(shown, RectF { x: inner.x - over, w: tw + 2.0, ..inner }, &st);
    } else {
        p.text(shown, inner, &st);
    }
    if focused {
        let cx = (inner.x + tw - over).min(inner.x + inner.w - 1.5);
        p.round_rect(RectF { x: cx, y: inner.y + 2.0, w: 1.5, h: (inner.h - 4.0).max(10.0) }, 0.75, WHITE);
    }
    p.pop_clip();
}

/// The assistants found on this PC, then custom URL/program input fields with
/// optional custom icon override and an Add button.
pub fn draw_add(
    p: &mut Painter,
    ptr: &Pointer,
    r: RectF,
    cfg: &Config,
    draft: &AiDraft,
    said: Option<&str>,
    hits: &mut Vec<(RectF, AppsHit)>,
) {
    let top = r.y + TOP;
    let mut y = top;
    match found_part(cfg) {
        Found::Apps(list) => {
            for (i, a) in list.iter().enumerate() {
                let chip = chip_at(r, top, i);
                widgets::chip(p, ptr, chip, &a.name, Some(tr("Click to add")), false);
                hits.push((chip, AppsHit::Add(a.clone())));
            }
            y += grid_h(list.len(), r.w);
        }
        Found::Words(w) => {
            note(p, r, y, tr(w));
            y += LINE_H;
        }
    }
    y += GAP;
    note(p, r, y, tr("Enter a website URL or program path, with an optional name and custom icon."));
    y += LINE_H + 8.0;
    if ai::has_room(&cfg.ai) {
        let avail = (r.w - 2.0 * INSET).max(120.0);
        let name_w = (avail * 0.30).clamp(110.0, 180.0);
        let url_w = (avail - name_w - GAP).max(120.0);
        let url_box = RectF { x: r.x + INSET, y, w: url_w, h: INPUT_H };
        let name_box = RectF { x: url_box.x + url_box.w + GAP, y, w: name_w, h: INPUT_H };
        draw_input(
            p,
            ptr,
            url_box,
            &draft.url,
            tr("https://example.com or program path"),
            draft.focus == Some(DraftField::Url),
            draft.selected_all,
        );
        hits.push((url_box, AppsHit::Focus(DraftField::Url)));
        draw_input(
            p,
            ptr,
            name_box,
            &draft.name,
            tr("Name (optional)"),
            draft.focus == Some(DraftField::Name),
            draft.selected_all,
        );
        hits.push((name_box, AppsHit::Focus(DraftField::Name)));

        y += INPUT_H + 10.0;
        let add_btn = widgets::button(p, ptr, r.x + INSET, y, tr("Add"));
        hits.push((add_btn, AppsHit::SubmitAdd));

        let icon_btn = widgets::button(p, ptr, add_btn.x + add_btn.w + GAP, y, tr("Custom icon"));
        hits.push((icon_btn, AppsHit::PickDraftIcon));

        let mut info_x = icon_btn.x + icon_btn.w + 10.0;
        if let Some(icon_path) = draft.icon.as_deref().filter(|s| !s.is_empty()) {
            let file_name = Path::new(icon_path).file_name().and_then(|n| n.to_str()).unwrap_or(icon_path);
            let clear_r = RectF { x: info_x, y: y + 4.0, w: 22.0, h: 22.0 };
            widgets::cross(p, ptr, clear_r, 9.0);
            hits.push((clear_r, AppsHit::ClearDraftIcon));
            info_x = clear_r.x + clear_r.w + 4.0;
            let rem_w = (r.x + r.w - INSET - info_x).max(0.0);
            if rem_w > 20.0 {
                let st = TextStyle { size: 12.0, color: p.theme.accent, ..TextStyle::default() };
                p.text(file_name, RectF { x: info_x, y: y + 5.0, w: rem_w, h: LINE_H }, &st);
            }
        } else {
            let msg = said.unwrap_or_else(|| tr("Defaults to cached website icon"));
            let rem_w = (r.x + r.w - INSET - info_x).max(0.0);
            if rem_w > 20.0 {
                let st = TextStyle { size: 12.0, color: if said.is_some() { faint(0xC8) } else { faint(0x78) }, align: Align::Left, ..TextStyle::default() };
                p.text(msg, RectF { x: info_x, y: y + 5.0, w: rem_w, h: LINE_H }, &st);
            }
        }
    }
}

/// `ai.apps` with `new` added at the end, unless it is there already or
/// the tab is full.
pub fn apps_after_adding(cfg: &Config, new: AiApp) -> Option<Vec<AiApp>> {
    let there = cfg.ai.apps.iter().any(|a| a.target.eq_ignore_ascii_case(&new.target));
    (!there && ai::has_room(&cfg.ai) && ai::opens(&new.target)).then(|| cfg.ai.apps.iter().cloned().chain([new]).collect())
}

// --- The music player to follow -----------------------------------------

/// The players to pick from: those seen with music, and the chosen one.
fn players(cfg: &Config) -> Vec<String> {
    let mut list = crate::music::session::players_seen();
    let chosen = &cfg.music.player;
    if !chosen.is_empty() && !list.iter().any(|p| p.eq_ignore_ascii_case(chosen)) {
        list.push(chosen.clone());
    }
    list
}

pub fn player_height(cfg: &Config, w: f32) -> f32 {
    let n = players(cfg).len();
    TOP + grid_h(n + 1, w) + if n == 0 { GAP + LINE_H } else { 0.0 } + BOTTOM
}

pub fn draw_player(p: &mut Painter, ptr: &Pointer, r: RectF, cfg: &Config, hits: &mut Vec<(RectF, AppsHit)>) {
    let top = r.y + TOP;
    let chosen = &cfg.music.player;
    let auto = chip_at(r, top, 0);
    widgets::chip(p, ptr, auto, tr("Automatic"), Some(tr("The one playing")), chosen.is_empty());
    hits.push((auto, AppsHit::Player(String::new())));
    let list = players(cfg);
    for (i, id) in list.iter().enumerate() {
        let chip = chip_at(r, top, i + 1);
        let name = crate::music::panel::app_name(id);
        widgets::chip(p, ptr, chip, &name, None, id.eq_ignore_ascii_case(chosen));
        hits.push((chip, AppsHit::Player(id.clone())));
    }
    if list.is_empty() {
        note(p, r, top + CHIP_H + GAP, tr("Apps show up here once they play something."));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hiding_and_showing_an_assistant_writes_the_list_once_each() {
        let mut cfg = Config::default();
        let hidden = hidden_after(&cfg, "poe", false).expect("hidden");
        assert_eq!(hidden, vec!["poe".to_string()]);
        cfg.ai.hidden = hidden;
        assert_eq!(hidden_after(&cfg, "poe", true), Some(vec![]));
    }

    #[test]
    fn the_last_assistant_shown_stays() {
        let mut cfg = Config::default();
        cfg.ai.hidden = LINKS.iter().skip(1).map(|l| l.id.to_string()).collect();
        assert_eq!(hidden_after(&cfg, LINKS[0].id, false), None);
    }

    #[test]
    fn an_assistant_is_added_once_and_only_while_there_is_room() {
        let mut cfg = Config::default();
        let jan = AiApp { name: "Jan".into(), target: r"shell:AppsFolder\Jan.ai!App".into(), icon: None };
        let list = apps_after_adding(&cfg, jan.clone()).expect("added");
        cfg.ai.apps = list;
        assert_eq!(apps_after_adding(&cfg, jan), None, "already there");
        cfg.ai.apps = (0..7).map(|i| AiApp { name: format!("S{i}"), target: format!("https://s{i}.example.com/"), icon: None }).collect();
        assert_eq!(apps_after_adding(&cfg, AiApp { name: "X".into(), target: "https://x.example.com/".into(), icon: None }), None, "full");
        assert_eq!(apps_after_adding(&Config::default(), AiApp { name: "X".into(), target: "cmd /c x".into(), icon: None }), None, "not openable");
    }

    #[test]
    fn dragging_an_assistant_moves_it_in_order() {
        let cfg = Config::default();
        let next = order_after_move(&cfg, "deepseek", "chatgpt").expect("reordered");
        assert_eq!(next[0], "deepseek");
        assert_eq!(next[1], "chatgpt");
    }

    #[test]
    fn chips_stay_inside_the_card_and_heights_grow_with_them() {
        let r = RectF { x: 0.0, y: 0.0, w: 600.0, h: 400.0 };
        for i in 0..20 {
            let c = chip_at(r, TOP, i);
            assert!(c.x >= INSET - 0.01 && c.x + c.w <= r.w - INSET + 0.01);
        }
        let mut cfg = Config::default();
        let before = assistants_height(&cfg, r.w);
        cfg.ai.apps = (0..4).map(|i| AiApp { name: format!("S{i}"), target: format!("https://s{i}.example.com/"), icon: None }).collect();
        assert!(assistants_height(&cfg, r.w) > before);
    }
}
