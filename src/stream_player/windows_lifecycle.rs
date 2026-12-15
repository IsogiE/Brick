//! Failure cleanup for Wry's Windows child construction and WebView2 processes.
use super::provider_login;
use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::Cell,
    rc::Weak,
    sync::{Arc, Condvar, Mutex, PoisonError},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    Graphics::Gdi::{InvalidateRect, ValidateRect},
    System::Threading::GetCurrentThreadId,
    UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            DestroyWindow, EnumChildWindows, GetAncestor, GetClassNameW, GetParent,
            GetWindowThreadProcessId, PeekMessageW, PostThreadMessageW, ShowWindow, GA_ROOT, MSG,
            PM_REMOVE, SW_HIDE, WM_NCDESTROY, WM_PAINT, WM_QUIT,
        },
    },
};
use wry::{WebView, WebViewBuilder, WebViewExtWindows};

// Wry 0.57 creates WRY_WEBVIEW before creating the browser/controller. Its
// error path has no InnerWebView to drop, leaving a native child over egui.
// Only children created by this synchronous build, on this thread and under
// this exact owner are eligible for cleanup. Existing players are untouched.
struct Construction {
    owner: HWND,
    before: Vec<HWND>,
    armed: bool,
}

fn children(owner: HWND) -> Vec<HWND> {
    struct Found {
        owner: HWND,
        windows: Vec<HWND>,
    }
    unsafe extern "system" fn collect(window: HWND, data: LPARAM) -> i32 {
        // SAFETY: EnumChildWindows calls synchronously with this stack value.
        let found = unsafe { &mut *(data as *mut Found) };
        let mut class = [0u16; 64];
        unsafe {
            let len = GetClassNameW(window, class.as_mut_ptr(), class.len() as i32);
            if GetParent(window) == found.owner
                && GetWindowThreadProcessId(window, std::ptr::null_mut()) == GetCurrentThreadId()
                && len > 0
                && String::from_utf16_lossy(&class[..len as usize]) == "WRY_WEBVIEW"
            {
                found.windows.push(window);
            }
        }
        1
    }
    let mut found = Found {
        owner,
        windows: Vec::new(),
    };
    unsafe {
        EnumChildWindows(owner, Some(collect), &mut found as *mut Found as LPARAM);
    }
    found.windows
}

impl Construction {
    fn new(owner: HWND) -> Self {
        Self {
            owner,
            before: children(owner),
            armed: true,
        }
    }
}

impl Drop for Construction {
    fn drop(&mut self) {
        if self.armed {
            for child in children(self.owner) {
                if !self.before.contains(&child) {
                    // SAFETY: owned direct Wry child on its creating UI thread.
                    unsafe {
                        ShowWindow(child, SW_HIDE);
                        DestroyWindow(child);
                    }
                }
            }
        }
    }
}

/// How long one WebView2 construction may keep the UI thread.
const BUILD_LIMIT: Duration = Duration::from_secs(20);
const HOLD_ID: usize = 0x4252_4943;

thread_local! {
    static HOLDS: Cell<u32> = const { Cell::new(0) };
    static HELD_PAINTS: Cell<u32> = const { Cell::new(0) };
}

// Wry waits for WebView2 in its own message loop on the UI thread, inside an
// egui frame and with no time limit. Winit cannot deliver a paint during a
// frame, so it answers each WM_PAINT by requesting the next one: the loop then
// spins on one core and, because timers rank below paints, no WM_TIMER reaches
// this thread until the wait ends. WebView2 needs timers whenever it has to
// wait itself, for example for a browser process that is still closing, so the
// wait could last forever and freeze Brick. While a view is built, keep paints
// away from winit and end a wait that outlasts its limit.
pub(super) struct NestedWait {
    window: HWND,
    holds_paints: bool,
    watch: Arc<Watch>,
}

#[derive(Default)]
struct Watch {
    // Whether the wait has ended, and whether its limit asked it to end.
    state: Mutex<(bool, bool)>,
    ended: Condvar,
}

unsafe extern "system" fn hold_paint(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match message {
        WM_PAINT => {
            // Validating is all the default paint does for this window. The
            // frame that is being built is presented when the wait ends.
            unsafe { ValidateRect(window, std::ptr::null()) };
            HELD_PAINTS.with(|held| held.set(held.get().saturating_add(1)));
            0
        }
        WM_NCDESTROY => unsafe {
            RemoveWindowSubclass(window, Some(hold_paint), HOLD_ID);
            DefSubclassProc(window, message, wparam, lparam)
        },
        _ => unsafe { DefSubclassProc(window, message, wparam, lparam) },
    }
}

impl NestedWait {
    pub(super) fn begin(owner: HWND) -> Self {
        Self::with_limit(owner, BUILD_LIMIT)
    }

    fn with_limit(owner: HWND, limit: Duration) -> Self {
        let root = unsafe { GetAncestor(owner, GA_ROOT) };
        let window = if root.is_null() { owner } else { root };
        let first = HOLDS.with(|holds| {
            holds.set(holds.get() + 1);
            holds.get() == 1
        });
        // SAFETY: a window of this thread; the procedure is a plain function
        // and is removed when the wait ends or its window is destroyed.
        let holds_paints = first
            && !window.is_null()
            && unsafe { GetWindowThreadProcessId(window, std::ptr::null_mut()) }
                == unsafe { GetCurrentThreadId() }
            && unsafe { SetWindowSubclass(window, Some(hold_paint), HOLD_ID, 0) } != 0;
        let watch = Arc::new(Watch::default());
        let thread = unsafe { GetCurrentThreadId() };
        let watcher = Arc::clone(&watch);
        // Without this thread a slow WebView2 is only as bad as before.
        let _ = std::thread::Builder::new()
            .name("brick-player-build".into())
            .spawn(move || {
                let state = watcher.state.lock().unwrap_or_else(PoisonError::into_inner);
                let (mut state, _) = watcher
                    .ended
                    .wait_timeout_while(state, limit, |state| !state.0)
                    .unwrap_or_else(PoisonError::into_inner);
                if !state.0 {
                    // Wry's wait returns an error once it reads this message.
                    // The lock keeps the wait from ending unseen in between.
                    state.1 = unsafe { PostThreadMessageW(thread, WM_QUIT, 0, 0) } != 0;
                }
            });
        Self {
            window,
            holds_paints,
            watch,
        }
    }
}

impl Drop for NestedWait {
    fn drop(&mut self) {
        let stopped = {
            let mut state = self
                .watch
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.0 = true;
            state.1
        };
        self.watch.ended.notify_all();
        if stopped {
            // The wait may have ended by itself as its limit passed. Winit's own
            // loop must never read the request, which would close Brick.
            let mut message = MSG::default();
            while unsafe {
                PeekMessageW(
                    &mut message,
                    std::ptr::null_mut(),
                    WM_QUIT,
                    WM_QUIT,
                    PM_REMOVE,
                )
            } != 0
            {}
        }
        HOLDS.with(|holds| holds.set(holds.get().saturating_sub(1)));
        if self.holds_paints {
            unsafe {
                RemoveWindowSubclass(self.window, Some(hold_paint), HOLD_ID);
                // Paints held back during the wait are owed to the window.
                InvalidateRect(self.window, std::ptr::null(), 0);
            }
        }
    }
}

/// Run one synchronous WebView2 construction owned by `owner`.
pub(super) fn waiting<T>(owner: HWND, build: impl FnOnce() -> T) -> T {
    let _wait = NestedWait::begin(owner);
    build()
}

pub(super) fn build_child(
    builder: WebViewBuilder<'_>,
    parent: &impl HasWindowHandle,
) -> wry::Result<WebView> {
    let RawWindowHandle::Win32(handle) = parent.window_handle()?.as_raw() else {
        return Err(wry::Error::UnsupportedWindowHandle);
    };
    let owner = handle.hwnd.get() as HWND;
    let mut construction = Construction::new(owner);
    let view = waiting(owner, || builder.build_as_child(parent))?;
    construction.armed = false;
    Ok(view)
}

pub(super) fn watch_failures(
    view: &WebView,
    failure: Arc<Mutex<Option<String>>>,
    context: Weak<provider_login::Context>,
    ctx: &egui::Context,
) -> Result<(), String> {
    use webview2_com::{Microsoft::Web::WebView2::Win32::*, ProcessFailedEventHandler};
    let ctx = ctx.clone();
    let handler = ProcessFailedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            unsafe {
                args.ProcessFailedKind(&mut kind)?;
            }
            if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
                if let Some(context) = context.upgrade() {
                    context.browser_failed();
                }
            }
            if matches!(
                kind,
                COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                    | COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                    | COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED
                    | COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE
            ) {
                if let Ok(mut failure) = failure.lock() {
                    *failure =
                        Some("The stream player stopped unexpectedly. Please try again.".into());
                }
                ctx.request_repaint();
            }
            // WebView2 recovers GPU/utility processes itself.
        }
        Ok(())
    }));
    let mut registration = 0;
    unsafe {
        view.webview()
            .add_ProcessFailed(&handler, &mut registration)
    }
    .map_err(|_| "The stream player could not monitor its browser.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::{
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, IsWindow, RegisterClassW, UnregisterClassW, WNDCLASSW,
            WS_CHILD,
        },
    };

    #[test]
    fn a_wait_past_its_limit_is_ended_and_leaves_no_quit_request() {
        use std::time::Instant;
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetMessageW, PM_NOREMOVE};
        unsafe {
            let mut message = MSG::default();
            // A thread owns a message queue from its first read.
            PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);

            // Wry's wait reads messages until its answer arrives or the queue
            // ends. No answer ever arrives here.
            let started = Instant::now();
            let wait = NestedWait::with_limit(std::ptr::null_mut(), Duration::from_millis(50));
            assert_eq!(GetMessageW(&mut message, std::ptr::null_mut(), 0, 0), 0);
            assert!(started.elapsed() < Duration::from_secs(10));
            drop(wait);
            assert_eq!(
                PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE),
                0
            );

            // The wait ends by itself just as its limit passes: the request
            // must not stay behind for the application's own loop.
            let wait = NestedWait::with_limit(std::ptr::null_mut(), Duration::from_millis(50));
            std::thread::sleep(Duration::from_millis(400));
            drop(wait);
            assert_eq!(
                PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE),
                0
            );

            // A wait that ends in time is never asked to stop.
            drop(NestedWait::with_limit(
                std::ptr::null_mut(),
                Duration::from_secs(30),
            ));
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(
                PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE),
                0
            );
        }
    }

    thread_local! {
        static TICKS: Cell<u32> = const { Cell::new(0) };
    }

    unsafe extern "system" fn tick(_: HWND, _: u32, _: usize, _: u32) {
        TICKS.with(|ticks| ticks.set(ticks.get() + 1));
    }

    // Wry's wait, run for a fixed time inside a frame: how many 10 ms timers
    // reach this thread meanwhile?
    fn timers_during_a_wait(window: HWND, hold: bool) -> (u32, u32) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, KillTimer, SetTimer, TranslateMessage, WM_APP,
        };
        const DONE: u32 = WM_APP + 0x42;
        TICKS.with(|ticks| ticks.set(0));
        HELD_PAINTS.with(|held| held.set(0));
        let wait = hold.then(|| NestedWait::with_limit(window, Duration::from_secs(60)));
        unsafe {
            // Destroying the previous player's window leaves a paint owed.
            InvalidateRect(window, std::ptr::null(), 0);
            let timer = SetTimer(std::ptr::null_mut(), 0, 10, Some(tick));
            assert_ne!(timer, 0);
            let thread = GetCurrentThreadId();
            let answer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(500));
                assert_ne!(PostThreadMessageW(thread, DONE, 0, 0), 0);
            });
            let mut message = MSG::default();
            loop {
                assert!(GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0);
                if message.hwnd.is_null() && message.message == DONE {
                    break;
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            KillTimer(std::ptr::null_mut(), timer);
            answer.join().unwrap();
        }
        drop(wait);
        (
            TICKS.with(Cell::get),
            HELD_PAINTS.with(|held| held.replace(0)),
        )
    }

    #[test]
    fn timers_reach_a_wait_inside_a_frame_only_while_paints_are_held() {
        use winit::{
            application::ApplicationHandler,
            event::WindowEvent,
            event_loop::{ActiveEventLoop, EventLoop},
            platform::windows::EventLoopBuilderExtWindows,
            window::{Window, WindowId},
        };
        #[derive(Default)]
        struct Frame {
            window: Option<Window>,
            // Timers delivered, and paints held, without and with the hold.
            seen: Option<[(u32, u32); 2]>,
        }
        impl ApplicationHandler for Frame {
            fn resumed(&mut self, event_loop: &ActiveEventLoop) {
                let window = event_loop
                    .create_window(Window::default_attributes().with_title("Brick wait check"))
                    .unwrap();
                window.request_redraw();
                self.window = Some(window);
            }
            fn window_event(
                &mut self,
                event_loop: &ActiveEventLoop,
                _: WindowId,
                event: WindowEvent,
            ) {
                if !matches!(event, WindowEvent::RedrawRequested) || self.seen.is_some() {
                    return;
                }
                let RawWindowHandle::Win32(handle) = self
                    .window
                    .as_ref()
                    .unwrap()
                    .window_handle()
                    .unwrap()
                    .as_raw()
                else {
                    panic!("Not a Windows window");
                };
                let window = handle.hwnd.get() as HWND;
                self.seen = Some([
                    timers_during_a_wait(window, false),
                    timers_during_a_wait(window, true),
                ]);
                event_loop.exit();
            }
        }
        let event_loop = EventLoop::builder().with_any_thread(true).build().unwrap();
        let mut frame = Frame::default();
        event_loop.run_app(&mut frame).unwrap();
        let [(starved, unheld), (timers, held)] = frame.seen.expect("No frame was drawn");
        // This is the freeze: winit 0.30.13 requests a new paint for every one
        // it cannot deliver during a frame, and timers rank below paints. If
        // this ever fails, winit has changed and the hold may no longer be
        // needed; the limit on the wait still is.
        assert_eq!(
            (starved, unheld),
            (0, 0),
            "timers were expected to starve without the hold"
        );
        assert!(timers >= 5, "only {timers} timers arrived during the wait");
        assert!(held >= 1, "no paint was held during the wait");
    }

    #[test]
    fn failed_construction_removes_only_new_wry_children() {
        unsafe {
            let class: Vec<u16> = "WRY_WEBVIEW\0".encode_utf16().collect();
            let static_class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let instance = GetModuleHandleW(std::ptr::null());
            let registered = RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..Default::default()
            });
            let make = |name: *const u16, owner: HWND| {
                CreateWindowExW(
                    0,
                    name,
                    std::ptr::null(),
                    if owner.is_null() { 0 } else { WS_CHILD },
                    0,
                    0,
                    32,
                    32,
                    owner,
                    std::ptr::null_mut(),
                    instance,
                    std::ptr::null(),
                )
            };
            let owner = make(static_class.as_ptr(), std::ptr::null_mut());
            assert!(!owner.is_null());
            let existing = make(class.as_ptr(), owner);
            for _ in 0..32 {
                let guard = Construction::new(owner);
                let orphan = make(class.as_ptr(), owner);
                let unrelated = make(static_class.as_ptr(), owner);
                assert!(!orphan.is_null());
                drop(guard);
                assert_eq!(IsWindow(orphan), 0);
                assert_ne!(IsWindow(existing), 0);
                assert_ne!(IsWindow(unrelated), 0);
                DestroyWindow(unrelated);
            }
            let mut success = Construction::new(owner);
            let retained = make(class.as_ptr(), owner);
            success.armed = false;
            drop(success);
            assert_ne!(IsWindow(retained), 0);
            DestroyWindow(owner);
            if registered != 0 {
                UnregisterClassW(class.as_ptr(), instance);
            }
        }
    }
}
