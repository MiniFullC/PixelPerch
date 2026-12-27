//! Files dragged onto the dock: dropped on an app they open with it;
//! resting on a running app brings its window forward, to drop them there;
//! a program or shortcut dropped beside the apps is pinned; anything dropped
//! on the Recycle Bin goes into it.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{HWND, POINTL};
use windows::Win32::System::Com::{CLSCTX_LOCAL_SERVER, CoCreateInstance, DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, RegisterDragDrop, ReleaseStgMedium,
    RevokeDragDrop,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    ApplicationActivationManager, HDROP, IApplicationActivationManager, ILCreateFromPathW, ILFree, SEE_MASK_FLAG_NO_UI, SHCreateShellItemArrayFromIDLists,
    SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, Ref, Result, implement, w};

use super::bar::BarHit;
use super::buttons::now_ms;
use super::hide::Place;
use super::pins::{self, PinTarget};
use super::tasks::Group;
use super::{Deferred, Host, bin, enter, run};
use crate::clipboard::watch::files_in;
use crate::log;

/// How long a drag rests on a running app before its window comes (ms).
const SPRING_MS: u64 = 600;

/// What a drag over the dock is on, and since when.
#[derive(Default)]
pub(super) struct DragOver {
    key: String,
    since: u64,
    sprung: bool,
}

/// Takes drags over one dock's window.
#[implement(IDropTarget)]
struct Target {
    hwnd: isize,
    /// The drag carries files; some could be pinned; all could be recycled.
    has_files: AtomicBool,
    can_pin: AtomicBool,
    can_recycle: AtomicBool,
}

/// What a drag brings.
#[derive(Clone, Copy)]
struct Carried {
    files: bool,
    can_pin: bool,
    can_recycle: bool,
}

fn hdrop_format() -> FORMATETC {
    FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 }
}

pub fn dropped_files(data: &IDataObject) -> Vec<String> {
    unsafe {
        let Ok(mut m) = data.GetData(&hdrop_format()) else { return Vec::new() };
        let files = files_in(HDROP(m.u.hGlobal.0));
        ReleaseStgMedium(&mut m);
        files
    }
}

impl Target {
    fn over(&self, pt: &POINTL) -> DROPEFFECT {
        let hwnd = HWND(self.hwnd as *mut _);
        let carried = Carried {
            files: self.has_files.load(Ordering::Relaxed),
            can_pin: self.can_pin.load(Ordering::Relaxed),
            can_recycle: self.can_recycle.load(Ordering::Relaxed),
        };
        enter(|slot| slot.as_mut().map(|h| h.drag_over(hwnd, pt.x, pt.y, carried))).flatten().unwrap_or(DROPEFFECT_NONE)
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let files = data.as_ref().map(dropped_files).unwrap_or_default();
        self.has_files.store(!files.is_empty(), Ordering::Relaxed);
        self.can_pin.store(pinnable(&files).next().is_some(), Ordering::Relaxed);
        self.can_recycle.store(bin::takes(&files), Ordering::Relaxed);
        self.set(effect, pt);
        Ok(())
    }

    fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        self.set(effect, pt);
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        let hwnd = HWND(self.hwnd as *mut _);
        // While the dock is busy, remember to end the zoom later.
        run(Deferred::DragLeft(hwnd.0 as isize));
        Ok(())
    }

    fn Drop(&self, data: Ref<IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let agreed = self.set(effect, pt);
        let files = data.as_ref().map(dropped_files).unwrap_or_default();
        let hwnd = HWND(self.hwnd as *mut _);
        enter(|slot| {
            for h in slot.iter_mut() {
                h.dropped(hwnd, pt.x, pt.y, &files, agreed);
            }
        });
        run(Deferred::DragLeft(hwnd.0 as isize));
        // SAFETY: as in `set`.
        if let Some(e) = unsafe { effect.as_mut() } {
            *e = reported(agreed);
        }
        Ok(())
    }
}

impl Target_Impl {
    /// What a drop here would do, within what the source allows.
    fn set(&self, effect: *mut DROPEFFECT, pt: &POINTL) -> DROPEFFECT {
        let want = self.over(pt);
        // SAFETY: OLE passes a valid effect for the call (checked anyway).
        let Some(e) = (unsafe { effect.as_mut() }) else { return DROPEFFECT_NONE };
        *e = within(*e, want);
        *e
    }
}

/// What the dock wants to do with a drag, within what its source `offers`.
/// Opening and pinning leave the files where they are, so a copy does too;
/// the bin takes them away, and only from a source that lets them go.
fn within(offers: DROPEFFECT, want: DROPEFFECT) -> DROPEFFECT {
    let allowed = DROPEFFECT(offers.0 & want.0);
    if allowed.0 == 0 && want.0 != 0 && want != DROPEFFECT_MOVE { DROPEFFECT(offers.0 & DROPEFFECT_COPY.0) } else { allowed }
}

/// What the source hears was done. Never a move: it would then delete the
/// files itself, for good, while Windows is still putting them in the bin.
fn reported(done: DROPEFFECT) -> DROPEFFECT {
    if done == DROPEFFECT_MOVE { DROPEFFECT_NONE } else { done }
}

/// Lets `hwnd` take drags.
pub(super) fn accept(hwnd: HWND) {
    let target: IDropTarget = Target { hwnd: hwnd.0 as isize, has_files: AtomicBool::new(false), can_pin: AtomicBool::new(false), can_recycle: AtomicBool::new(false) }.into();
    if let Err(e) = unsafe { RegisterDragDrop(hwnd, &target) } {
        log::debug(&format!("taskbar: no drops: {e}"));
    }
}

pub(super) fn refuse(hwnd: HWND) {
    unsafe {
        let _ = RevokeDragDrop(hwnd);
    }
}

/// One command-line argument, quoted the way Windows programs read it.
fn quoted(path: &str) -> String {
    let slashes = path.len() - path.trim_end_matches('\\').len();
    format!("\"{path}{}\"", "\\".repeat(slashes))
}

/// Only whole paths go on a command line: never a switch, a quote or a
/// control character.
pub(super) fn sound(path: &str) -> bool {
    let whole = path.starts_with(r"\\") || path.as_bytes().get(1..3) == Some(&b":\\"[..]);
    whole && !path.chars().any(|c| c.is_control() || c == '"')
}

/// The programs and shortcuts among `files`, which can be pinned.
fn pinnable(files: &[String]) -> impl Iterator<Item = &String> {
    files.iter().filter(|f| {
        let f = f.to_lowercase();
        f.ends_with(".exe") || f.ends_with(".lnk")
    })
}

/// Opens `files` with a program (or a shortcut to one).
fn open_with_program(program: &str, files: &[String]) -> bool {
    let args: Vec<String> = files.iter().map(|f| quoted(f)).collect();
    let (file, args) = (HSTRING::from(program), HSTRING::from(args.join(" ")));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI,
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.is_ok()
}

/// Opens `files` with a packaged (Store) app.
fn open_with_app(id: &str, files: &[String]) -> Result<()> {
    unsafe {
        let lists: Vec<_> = files.iter().map(|f| ILCreateFromPathW(&HSTRING::from(f.as_str()))).collect();
        let real: Vec<*const ITEMIDLIST> = lists.iter().map(|p| *p as *const ITEMIDLIST).filter(|p| !p.is_null()).collect();
        let opened = SHCreateShellItemArrayFromIDLists(&real).and_then(|items| {
            let m: IApplicationActivationManager = CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)?;
            m.ActivateForFile(&HSTRING::from(id), &items, w!("open")).map(|_| ())
        });
        lists.into_iter().for_each(|p| ILFree(Some(p as *const _)));
        opened
    }
}

impl Host {
    fn drag_over(&mut self, hwnd: HWND, x: i32, y: i32, carried: Carried) -> DROPEFFECT {
        let Some(i) = self.bar_index(hwnd) else { return DROPEFFECT_NONE };
        if self.bars[i].hiding.place() != Place::Out {
            self.call_out(i);
            return DROPEFFECT_NONE;
        }
        // The icons grow under a drag as under the pointer; no mouse message
        // comes meanwhile.
        self.dragged_on = Some(hwnd.0 as isize);
        let along = if self.side.is_vertical() { y - self.bars[i].rect.top } else { x - self.bars[i].rect.left };
        self.move_lens(i, Some(along));
        let (x, y) = (x - self.bars[i].rect.left, y - self.bars[i].rect.top);
        let part = self.bars[i].hit(x, y);
        self.set_hover(i, part);
        let Some(BarHit::Task(g)) = part else {
            self.over = DragOver::default();
            if part == Some(BarHit::Bin) {
                return if carried.can_recycle { DROPEFFECT_MOVE } else { DROPEFFECT_NONE };
            }
            return if carried.can_pin { DROPEFFECT_LINK } else { DROPEFFECT_NONE };
        };
        let Some(group) = self.bar_groups(i).get(g).cloned() else { return DROPEFFECT_NONE };
        self.spring(i, &group);
        if carried.files { DROPEFFECT_COPY } else { DROPEFFECT_NONE }
    }

    /// A drag resting on a running app brings its window forward.
    fn spring(&mut self, bar: usize, g: &Group) {
        let now = now_ms();
        if self.over.key != g.key {
            self.over = DragOver { key: g.key.clone(), since: now, sprung: false };
        } else if !self.over.sprung && now.saturating_sub(self.over.since) >= SPRING_MS {
            self.over.sprung = true;
            if let Some(w) = g.windows.first() {
                self.bring(*w, bar);
            }
        }
    }

    pub(super) fn drag_left(&mut self, hwnd: HWND) {
        self.over = DragOver::default();
        self.dragged_on = None;
        if let Some(i) = self.bar_index(hwnd) {
            self.move_lens(i, None);
            self.set_hover(i, None);
        }
    }

    /// Files dropped at (`x`, `y`), with what their source `agreed` to.
    fn dropped(&mut self, hwnd: HWND, x: i32, y: i32, files: &[String], agreed: DROPEFFECT) {
        let Some(i) = self.bar_index(hwnd) else { return };
        let part = self.bars[i].hit(x - self.bars[i].rect.left, y - self.bars[i].rect.top);
        if part == Some(BarHit::Bin) || agreed == DROPEFFECT_MOVE {
            // Only where both say so: nothing else ever deletes a file.
            if part == Some(BarHit::Bin) && agreed == DROPEFFECT_MOVE {
                bin::recycle(files.to_vec());
            }
            return;
        }
        let files: Vec<String> = files.iter().filter(|f| sound(f)).cloned().collect();
        if files.is_empty() {
            return;
        }
        match part {
            Some(BarHit::Task(g)) => {
                if let Some(group) = self.bar_groups(i).get(g).cloned()
                    && !self.open_files(&group, &files)
                {
                    log::debug("taskbar: dropped files failed to open");
                }
            }
            _ => {
                let list = self.cfg.pinned.clone().unwrap_or_default();
                let new = pinnable(&files).fold(list.clone(), |l, f| pins::pinned_with(&l, f));
                if new != list {
                    self.set_pinned(new);
                }
            }
        }
    }

    fn open_files(&self, g: &Group, files: &[String]) -> bool {
        let running = self.first_window(g).map(|w| w.exe.clone()).filter(|e| !e.is_empty());
        match self.launch_entry(g).map(|e| pins::pin_target(&e)) {
            Some(PinTarget::App(id)) if id.contains('!') => pins::valid_app_id(&id) && open_with_app(&id, files).is_ok(),
            Some(PinTarget::Path(p)) => open_with_program(&p, files),
            // A desktop app known by its id: the program behind it.
            Some(PinTarget::App(id)) => {
                let program = running.or_else(|| pins::keys_for(&format!("shell:AppsFolder\\{id}")).exe).or_else(|| pins::program_of_app(&id));
                program.is_some_and(|p| open_with_program(&p, files))
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_stays_one_argument() {
        assert_eq!(quoted(r"C:\my files\a.txt"), r#""C:\my files\a.txt""#);
        // A trailing backslash would swallow the closing quote.
        assert_eq!(quoted(r"D:\"), r#""D:\\""#);
    }

    #[test]
    fn only_whole_paths_are_passed_to_programs() {
        assert!(sound(r"C:\a.txt") && sound(r"\\server\share\a.txt"));
        assert!(!sound("-switch") && !sound(r"a.txt") && !sound("C:\\a\" /evil") && !sound("C:\\a\nb"));
    }

    #[test]
    fn the_bin_takes_files_only_from_a_source_that_lets_them_go() {
        let all = DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0 | DROPEFFECT_LINK.0);
        assert_eq!(within(all, DROPEFFECT_MOVE), DROPEFFECT_MOVE);
        let copies = DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_LINK.0);
        assert_eq!(within(copies, DROPEFFECT_MOVE), DROPEFFECT_NONE, "a browser's download stays");
        // Pinning and opening take a copy where a link isn't offered.
        assert_eq!(within(DROPEFFECT_COPY, DROPEFFECT_LINK), DROPEFFECT_COPY);
        assert_eq!(within(all, DROPEFFECT_LINK), DROPEFFECT_LINK);
        assert_eq!(within(all, DROPEFFECT_NONE), DROPEFFECT_NONE);
    }

    /// Files held over the bin of a preview dock: it grows and stays grown
    /// until they leave. Nothing is dropped.
    /// Run: cargo test live_the_bin_grows_under_a_drag -- --ignored
    #[test]
    #[ignore = "shows a dock on screen for a moment"]
    fn live_the_bin_grows_under_a_drag() {
        use super::super::{HOST, WM_MOUSELEAVE, shutdown, sync};
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SendMessageW};
        let pump = |ms| {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            let mut m = MSG::default();
            while std::time::Instant::now() < until {
                while unsafe { PeekMessageW(&mut m, None, 0, 0, PM_REMOVE) }.as_bool() {
                    unsafe { DispatchMessageW(&m) };
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let _queue = crate::ui_thread().unwrap();
        let dev = crate::render::device::RenderDevice::new().unwrap();
        let (tx, _rx) = crate::events::EventSender::new(HWND::default());
        let mut cfg = crate::config::Config::default();
        (cfg.taskbar.preview, cfg.taskbar.recycle_bin, cfg.taskbar.autohide) = (true, true, false);
        sync(&cfg, &dev, &tx);
        pump(400);
        let look = || {
            HOST.with_borrow(|h| {
                let b = &h.as_ref().unwrap().bars[0];
                let r = b.part_on_screen(BarHit::Bin).unwrap();
                (b.hwnd, b.lens.strength, ((r.left + r.right) / 2, (r.top + r.bottom) / 2))
            })
        };
        let (hwnd, before, (x, y)) = look();
        let carried = |can_recycle| Carried { files: true, can_pin: false, can_recycle };
        let over = |c| enter(|slot| slot.as_mut().map(|h| h.drag_over(hwnd, x, y, c))).flatten().unwrap();
        let wants = (over(carried(true)), over(carried(false)));
        pump(300);
        // Windows says the pointer left as soon as a drag comes.
        unsafe { SendMessageW(hwnd, WM_MOUSELEAVE, Some(WPARAM(0)), Some(LPARAM(0))) };
        over(carried(true));
        pump(300);
        let (_, during, _) = look();
        run(Deferred::DragLeft(hwnd.0 as isize));
        pump(400);
        let (_, after, _) = look();
        shutdown();
        assert_eq!((before, during, after), (0.0, 1.0, 0.0));
        assert_eq!(wants, (DROPEFFECT_MOVE, DROPEFFECT_NONE));
    }

    #[test]
    fn a_source_never_hears_of_a_move_and_deletes_nothing_itself() {
        assert_eq!(reported(DROPEFFECT_MOVE), DROPEFFECT_NONE);
        assert_eq!(reported(DROPEFFECT_COPY), DROPEFFECT_COPY);
        assert_eq!(reported(DROPEFFECT_LINK), DROPEFFECT_LINK);
    }

    #[test]
    fn only_programs_and_shortcuts_can_be_pinned() {
        let files = [r"C:\a.EXE".to_string(), r"C:\b.txt".into(), r"C:\c.lnk".into()];
        assert_eq!(pinnable(&files).collect::<Vec<_>>(), [&files[0], &files[2]]);
    }
}
