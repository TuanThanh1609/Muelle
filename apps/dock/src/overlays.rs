//! The overlay icons apps put on their taskbar buttons (issue #65), shown on
//! their dock icons: the red dot or unread count of Slack, Zoom or Teams.
//! Also the progress bars they put there: a download in a browser, a copy in
//! Explorer, an installer.
//!
//! A hidden window of ours takes the calls apps make to the taskbar (see
//! `muelle_shell::taskband`). Each overlay is copied as it arrives, as the
//! app may destroy its icon once the call returns, and kept here, outside
//! the app state: calls from other apps arrive whenever this thread pumps
//! messages, also while that state is in use. The dock is told with a
//! posted message and reads the overlays and progress when it draws its
//! badges.
//!
//! An overlay stays while its window lives, also hidden: Zalo or Lark,
//! closed to the notification area, keep counting unread messages on their
//! hidden window, and the dock shows the count on their pinned icon, as
//! macOS does for an app without windows.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use muelle_shell::{
    icons::{self, IconImage},
    taskband::{self, Progress},
    tracker,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowThreadProcessId, HICON,
        PostMessageW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WNDCLASSW,
    },
};

/// Posted to the dock's window when an overlay or a progress bar changed.
pub const OVERLAYS_CHANGED: u32 = WM_APP + 12;

#[derive(Default)]
struct State {
    /// Our window, while it holds the taskbar's calls.
    window: Option<HWND>,
    /// The dock's window, told of changes.
    notify: Option<HWND>,
    /// Each window's overlay, by window handle.
    images: HashMap<isize, Rc<IconImage>>,
    /// The process of each window with an overlay, when it arrived: a
    /// handle Windows reuses for another process's window is not the same
    /// window.
    owners: HashMap<isize, u32>,
    /// The app of each window with an overlay that the dock does not list
    /// (hidden), looked up once when the dock draws its badges.
    apps: HashMap<isize, String>,
    /// Each window's progress bar, by window handle.
    progress: HashMap<isize, Progress>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Starts taking the taskbar's calls; `notify` hears of every change.
/// Does nothing if they are taken already. `true` when this took them from
/// Explorer's own band: apps that already called the taskbar still send
/// there (see `taskband::restart_explorer`).
pub fn start(notify: HWND) -> bool {
    if STATE.with_borrow(|state| state.window.is_some()) {
        return false;
    }
    let Some(window) = create_window() else {
        return false;
    };
    let from_explorer = taskband::held_by_explorer();
    if !taskband::claim(window) {
        // SAFETY: Our own window, created above.
        unsafe {
            let _ = DestroyWindow(window);
        }
        return false;
    }
    STATE.with_borrow_mut(|state| {
        state.window = Some(window);
        state.notify = Some(notify);
    });
    from_explorer
}

/// Takes the calls again after Explorer restarted: its new taskbar points
/// the property at its own task band.
pub fn reclaim() {
    if let Some(window) = STATE.with_borrow(|state| state.window) {
        taskband::claim(window);
    }
}

/// Gives the taskbar's calls back to Explorer and forgets every overlay and
/// progress bar.
pub fn stop() {
    let window = STATE.with_borrow_mut(|state| {
        state.images.clear();
        state.owners.clear();
        state.apps.clear();
        state.progress.clear();
        state.window.take()
    });
    if let Some(window) = window {
        taskband::release(window);
        // SAFETY: Our own window.
        unsafe {
            let _ = DestroyWindow(window);
        }
    }
}

/// The overlay of the first of `windows` that has one.
pub fn image_for(mut windows: impl Iterator<Item = isize>) -> Option<Rc<IconImage>> {
    STATE.with_borrow(|state| windows.find_map(|hwnd| state.images.get(&hwnd).cloned()))
}

/// The progress bar of the first of `windows` that has one.
pub fn progress_for(mut windows: impl Iterator<Item = isize>) -> Option<Progress> {
    STATE.with_borrow(|state| windows.find_map(|hwnd| state.progress.get(&hwnd).copied()))
}

/// The overlay of a window of the app `id` that `listed` (the dock's
/// windows) leaves out: one hidden in the notification area.
pub fn image_for_hidden(id: &str, listed: impl Fn(isize) -> bool) -> Option<Rc<IconImage>> {
    // Looked up without the state borrowed: finding a window's app asks
    // the shell, and a call from another app may arrive meanwhile.
    let unknown: Vec<isize> = STATE.with_borrow(|state| {
        state
            .images
            .keys()
            .copied()
            .filter(|hwnd| !listed(*hwnd) && !state.apps.contains_key(hwnd))
            .collect()
    });
    let found: Vec<(isize, String)> = unknown
        .into_iter()
        .filter_map(|hwnd| Some((hwnd, tracker::window_app_id(hwnd)?)))
        .collect();
    STATE.with_borrow_mut(|state| {
        state.apps.extend(found);
        state.images.iter().find_map(|(hwnd, image)| {
            (!listed(*hwnd) && state.apps.get(hwnd).is_some_and(|app| app == id))
                .then(|| image.clone())
        })
    })
}

/// Drops the overlays of windows that are gone (handles are reused) and the
/// progress bars of windows the dock no longer lists; `listed` says which
/// it lists. A hidden window keeps its overlay.
pub fn retain(listed: impl Fn(isize) -> bool) {
    STATE.with_borrow_mut(|state| {
        let State {
            images,
            owners,
            apps,
            progress,
            ..
        } = state;
        images.retain(|&hwnd, _| {
            listed(hwnd)
                || owners
                    .get(&hwnd)
                    .is_some_and(|&pid| pid != 0 && process_of(hwnd) == pid)
        });
        owners.retain(|hwnd, _| images.contains_key(hwnd));
        apps.retain(|hwnd, _| images.contains_key(hwnd) && !listed(*hwnd));
        progress.retain(|&hwnd, _| listed(hwnd));
    });
}

/// The process of `hwnd`; 0 once it is gone.
fn process_of(hwnd: isize) -> u32 {
    let mut pid = 0u32;
    // SAFETY: Read-only query, sends no message; a stale handle gives 0.
    unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid)) };
    pid
}

fn set(hwnd: isize, image: Option<IconImage>) {
    let notify = STATE.with_borrow_mut(|state| {
        match image {
            Some(image) => {
                state.images.insert(hwnd, Rc::new(image));
                state.owners.insert(hwnd, process_of(hwnd));
            }
            None => {
                state.images.remove(&hwnd)?;
                state.owners.remove(&hwnd);
                state.apps.remove(&hwnd);
            }
        }
        state.notify
    });
    tell(notify);
}

/// Applies one progress call to `hwnd`'s bar; the dock hears only of
/// changes, as apps repeat the same value many times a second.
fn set_progress(hwnd: isize, next: impl FnOnce(Option<Progress>) -> Option<Progress>) {
    let notify = STATE.with_borrow_mut(|state| {
        let current = state.progress.get(&hwnd).copied();
        let progress = next(current);
        if progress == current {
            return None;
        }
        match progress {
            Some(progress) => state.progress.insert(hwnd, progress),
            None => state.progress.remove(&hwnd),
        };
        state.notify
    });
    tell(notify);
}

fn tell(notify: Option<HWND>) {
    if let Some(notify) = notify {
        // SAFETY: Only a payload-free notification to our own window.
        unsafe {
            let _ = PostMessageW(Some(notify), OVERLAYS_CHANGED, WPARAM(0), LPARAM(0));
        }
    }
}

fn create_window() -> Option<HWND> {
    static CLASS: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    // SAFETY: The class is registered once; the window is destroyed by
    // `stop`. Never shown: it only receives messages.
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        CLASS.get_or_init(|| {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(taskband_proc),
                hInstance: instance.into(),
                lpszClassName: taskband::WINDOW_CLASS,
                ..Default::default()
            });
        });
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            taskband::WINDOW_CLASS,
            None,
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .ok()
    }
}

unsafe extern "system" fn taskband_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == taskband::SET_OVERLAY_ICON {
        // Copied now: the app may destroy its icon once this returns.
        let image = (l.0 != 0)
            .then(|| icons::icon_image(HICON(l.0 as *mut _)))
            .flatten();
        set(w.0 as isize, image);
        return LRESULT(0);
    }
    if msg == taskband::SET_PROGRESS_VALUE {
        set_progress(w.0 as isize, |current| {
            Some(Progress::with_value(current, l.0))
        });
        return LRESULT(0);
    }
    if msg == taskband::SET_PROGRESS_STATE {
        set_progress(w.0 as isize, |current| Progress::with_state(current, l.0));
        return LRESULT(0);
    }
    if taskband::CALLS.contains(&msg) {
        // Thumbnail buttons, tabs: nothing shows them while the
        // taskbar is hidden. Answered with success.
        return LRESULT(0);
    }
    // SAFETY: Default handling for our own window.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muelle_shell::taskband::ProgressState;
    use windows::Win32::{
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        },
        UI::{
            Shell::{ITaskbarList3, TBPF_NOPROGRESS, TBPF_PAUSED, TaskbarList},
            WindowsAndMessaging::{
                DispatchMessageW, IDI_INFORMATION, LoadIconW, MSG, PM_REMOVE, PeekMessageW,
                SW_SHOWNOACTIVATE, ShowWindow, WS_EX_APPWINDOW, WS_OVERLAPPEDWINDOW,
            },
        },
    };

    #[test]
    fn a_hidden_windows_overlay_stays_on_its_app_until_the_window_is_gone() -> anyhow::Result<()> {
        // SAFETY: A test-owned hidden window and a system icon.
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let hidden = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                windows::core::w!("STATIC"),
                windows::core::w!("Muelle hidden overlay test"),
                WINDOW_STYLE::default(),
                0,
                0,
                10,
                10,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            let hwnd = hidden.0 as isize;
            let image = icons::icon_image(LoadIconW(None, IDI_INFORMATION)?)
                .ok_or_else(|| anyhow::anyhow!("no icon"))?;
            set(hwnd, Some(image));
            let app = tracker::window_app_id(hwnd).ok_or_else(|| anyhow::anyhow!("no app"))?;
            // The dock lists none of the app's windows: it is closed to the
            // notification area.
            retain(|_| false);
            assert!(image_for_hidden(&app, |_| false).is_some());
            assert!(image_for_hidden(r"c:\other\app.exe", |_| false).is_none());
            // Listed again, it is found through its window, not as hidden.
            assert!(image_for_hidden(&app, |listed| listed == hwnd).is_none());
            assert!(image_for(std::iter::once(hwnd)).is_some());
            DestroyWindow(hidden)?;
            retain(|_| false);
            assert!(image_for(std::iter::once(hwnd)).is_none());
            assert!(image_for_hidden(&app, |_| false).is_none());
        }
        Ok(())
    }

    #[test]
    #[ignore = "Points the live taskbar's calls at the dock for a moment and back"]
    fn an_apps_overlay_icon_and_progress_reach_the_dock_and_go_back_to_explorer()
    -> anyhow::Result<()> {
        // SAFETY: Test-owned COM apartment, windows and taskbar calls.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let instance = GetModuleHandleW(None)?;
            // An app's window, with a taskbar button, far off screen.
            let app = CreateWindowExW(
                WS_EX_APPWINDOW,
                windows::core::w!("STATIC"),
                windows::core::w!("Muelle overlay test"),
                WS_OVERLAPPEDWINDOW,
                -4000,
                -4000,
                200,
                100,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            let _ = ShowWindow(app, SW_SHOWNOACTIVATE);
            let notify = create_window().ok_or_else(|| anyhow::anyhow!("no window"))?;
            start(notify);
            // As Slack does: a taskbar list made after the dock started.
            let list: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
            list.HrInit()?;
            let icon = LoadIconW(None, IDI_INFORMATION)?;
            list.SetOverlayIcon(app, icon, windows::core::w!("3 unread messages"))?;
            let pump = || {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            };
            pump();
            let seen = image_for(std::iter::once(app.0 as isize));
            list.SetOverlayIcon(app, HICON::default(), None)?;
            pump();
            let cleared = image_for(std::iter::once(app.0 as isize)).is_none();
            // A download's progress, as a browser reports it.
            list.SetProgressValue(app, 30, 100)?;
            pump();
            let progress = progress_for(std::iter::once(app.0 as isize));
            list.SetProgressState(app, TBPF_PAUSED)?;
            pump();
            let paused = progress_for(std::iter::once(app.0 as isize));
            list.SetProgressState(app, TBPF_NOPROGRESS)?;
            pump();
            let finished = progress_for(std::iter::once(app.0 as isize)).is_none();
            stop();
            let _ = DestroyWindow(notify);
            let _ = DestroyWindow(app);
            let image = seen.ok_or_else(|| anyhow::anyhow!("no overlay reached the dock"))?;
            assert!(image.width > 0 && image.height > 0);
            assert!(cleared, "a removed overlay stays");
            let progress =
                progress.ok_or_else(|| anyhow::anyhow!("no progress reached the dock"))?;
            assert_eq!(progress.state, ProgressState::Normal);
            assert!((progress.fraction - 0.3).abs() < 0.001);
            assert_eq!(paused.map(|p| p.state), Some(ProgressState::Paused));
            assert!(finished, "a removed progress bar stays");
        }
        Ok(())
    }
}
