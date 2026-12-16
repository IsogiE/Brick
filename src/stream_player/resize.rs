use wry::WebView;

pub(super) fn set_visible(view: &WebView, visible: bool, bounds: [i32; 4]) -> wry::Result<()> {
    view.set_visible(visible)?;
    // GTK restores the size remembered before the child was resized directly
    // by Wry. Reapply the current bounds after showing it, even when the app's
    // layout has not changed (for example, closing a comparison dropdown).
    #[cfg(target_os = "linux")]
    if visible {
        view.set_bounds(super::wry_bounds(bounds))?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = bounds;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use eframe::egui;
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        },
        time::{Duration, Instant},
    };

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "requires a native display"]
    fn native_player_viewport_shrinks_for_compare_and_grows_for_single_view() {
        run_native_resize();
    }

    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub(crate) fn run_native_resize() {
        struct App {
            view: Option<WebView>,
            loaded: Arc<AtomicBool>,
            started: Instant,
            phase: usize,
            measured: Arc<Mutex<Option<String>>>,
            waiting: bool,
            resizing: bool,
            outcome: Arc<Mutex<Result<bool, String>>>,
        }
        const SIZES: [(i32, i32); 8] = [
            (900, 500),
            (440, 500),
            (440, 500),
            (900, 500),
            (900, 500),
            (350, 300),
            (350, 300),
            (900, 500),
        ];
        impl eframe::App for App {
            fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
                super::super::pump_events();
                if self.phase == SIZES.len() {
                    return;
                }
                let ctx = ui.ctx();
                if self.started.elapsed() > Duration::from_secs(20) {
                    *self.outcome.lock().unwrap() =
                        Err(format!("Resize phase {} timed out", self.phase));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                let (width, height) = SIZES[self.phase];
                if self.view.is_none() {
                    #[cfg(target_os = "linux")]
                    super::super::initialize_gtk().unwrap();
                    let loaded = self.loaded.clone();
                    let page_ctx = ctx.clone();
                    let view=wry::WebViewBuilder::new()
                        .with_on_page_load_handler(move |event, _| {
                            loaded.store(matches!(event, wry::PageLoadEvent::Finished), Ordering::Release);
                            page_ctx.request_repaint();
                        })
                        .with_bounds(super::super::wry_bounds([20,40,width,height]))
                        .with_html("<!doctype html><style>html,body,iframe{margin:0;width:100%;height:100%;border:0;overflow:hidden}</style><iframe srcdoc=\"<style>html,body{margin:0;width:100%;height:100%}</style>Resize fixture\"></iframe>")
                        .build_as_child(frame).unwrap();
                    if let Ok(url) = std::env::var("BRICK_RESIZE_URL") {
                        assert!(url.starts_with("http://127.0.0.1:18083/v1/streams/player/"));
                        let mut headers = wry::http::HeaderMap::new();
                        headers.insert(
                            wry::http::header::AUTHORIZATION,
                            "Bearer local-test-101".parse().unwrap(),
                        );
                        view.load_url_with_headers(&url, headers).unwrap();
                    }
                    self.view = Some(view);
                }
                let view = self.view.as_ref().unwrap();
                if let Some(value) = self.measured.lock().unwrap().take() {
                    self.waiting = false;
                    let actual: Vec<f64> = serde_json::from_str(&value).unwrap();
                    let scale = actual[2];
                    let expected = [width as f64 / scale, height as f64 / scale];
                    eprintln!("phase {} expected={expected:?} DOM={actual:?}", self.phase);
                    let correct = actual.len() == 5
                        && (actual[0] - expected[0]).abs() <= 1.0
                        && (actual[1] - expected[1]).abs() <= 1.0
                        && (actual[3] - expected[0]).abs() <= 1.0
                        && (actual[4] - expected[1]).abs() <= 1.0;
                    if !correct {
                        *self.outcome.lock().unwrap() = Err(format!(
                            "Compare viewport cropped: expected {expected:?}, got {actual:?}"
                        ));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        return;
                    }
                    self.phase += 1;
                    if self.phase == SIZES.len() {
                        *self.outcome.lock().unwrap() = Ok(true);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        return;
                    }
                    super::set_visible(view, false, [20, 40, width, height]).unwrap();
                    self.resizing = true;
                    self.started = Instant::now();
                }
                if self.resizing && self.started.elapsed() > Duration::from_millis(300) {
                    super::set_visible(view, true, [20, 40, width, height]).unwrap();
                    let (w, h) = SIZES[self.phase];
                    if SIZES[self.phase] != SIZES[self.phase - 1] {
                        view.set_bounds(super::super::wry_bounds([20, 40, w, h]))
                            .unwrap();
                    }
                    self.resizing = false;
                }
                // Wry 0.55's Linux backend queues pre-commit scripts without
                // preserving their callback. A timer cannot establish readiness.
                if self.loaded.load(Ordering::Acquire)
                    && !self.waiting
                    && self.started.elapsed()
                        > Duration::from_secs(if std::env::var_os("BRICK_RESIZE_URL").is_some() {
                            8
                        } else {
                            1
                        })
                {
                    let measured = self.measured.clone();
                    view.evaluate_script_with_callback("[innerWidth,innerHeight,devicePixelRatio,document.querySelector('iframe').clientWidth,document.querySelector('iframe').clientHeight]",move |value| *measured.lock().unwrap()=Some(value)).unwrap();
                    self.waiting = true;
                }
                ctx.request_repaint_after(Duration::from_millis(30));
            }
        }
        let outcome = Arc::new(Mutex::new(Ok(false)));
        let result = outcome.clone();
        eframe::run_native(
            "Brick player resize test",
            eframe::NativeOptions {
                viewport: egui::ViewportBuilder::default().with_inner_size([980.0, 600.0]),
                event_loop_builder: Some(Box::new(|builder| {
                    #[cfg(target_os = "linux")]
                    {
                        use winit::platform::x11::EventLoopBuilderExtX11 as _;
                        builder.with_x11().with_any_thread(true);
                    }
                    #[cfg(target_os = "windows")]
                    {
                        use winit::platform::windows::EventLoopBuilderExtWindows as _;
                        builder.with_any_thread(true);
                    }
                })),
                ..Default::default()
            },
            Box::new(move |_| {
                Ok(Box::new(App {
                    view: None,
                    loaded: Arc::new(AtomicBool::new(false)),
                    started: Instant::now(),
                    phase: 0,
                    measured: Arc::new(Mutex::new(None)),
                    waiting: false,
                    resizing: false,
                    outcome,
                }))
            }),
        )
        .unwrap();
        assert_eq!(*result.lock().unwrap(), Ok(true));
    }

    /// A hidden browser view served at the pace a resting player gets
    /// (`StreamPlayer::resting`, `StreamsUi::repaint_after`): a state request
    /// every 500 ms, a frame for each request and each answer, the usual share
    /// of GTK events in each frame, and an earlier frame when events were left
    /// waiting. The page keeps a timer running and keeps reporting to the app,
    /// as a paused provider page does. This is a fixture under that pace, not
    /// Brick's player: it shows that a real view stays answered when it is
    /// served this seldom. Checked: under half the frames of 30 Hz, the state
    /// requests are answered, the reports still arrive, and a request made
    /// after the view is shown again is answered within a second.
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "requires a native display"]
    fn native_player_view_rests_while_hidden_and_answers_when_shown() {
        run_native_rest();
    }

    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub(crate) fn run_native_rest() {
        const REST: Duration = Duration::from_secs(8);
        struct App {
            view: Option<WebView>,
            loaded: Arc<AtomicBool>,
            reports: Arc<std::sync::atomic::AtomicUsize>,
            answers: Arc<std::sync::atomic::AtomicUsize>,
            asking: Arc<AtomicBool>,
            started: Instant,
            phase: usize,
            frames: usize,
            early: usize,
            last_poll: Option<Instant>,
            /// State requests answered while the view rested.
            rested: usize,
            reports_before: usize,
            shown: Option<Instant>,
            answered_in: Duration,
            outcome: Arc<Mutex<Result<bool, String>>>,
        }
        impl eframe::App for App {
            fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
                let waiting = super::super::pump_events();
                let ctx = ui.ctx();
                let relaxed = Ordering::Relaxed;
                if self.phase == 4 {
                    return;
                }
                if self.started.elapsed() > Duration::from_secs(40) {
                    *self.outcome.lock().unwrap() =
                        Err(format!("Rest phase {} timed out", self.phase));
                    self.phase = 4;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                if self.view.is_none() {
                    #[cfg(target_os = "linux")]
                    super::super::initialize_gtk().unwrap();
                    let (loaded, page_ctx) = (self.loaded.clone(), ctx.clone());
                    let reports = self.reports.clone();
                    let view = wry::WebViewBuilder::new()
                        .with_on_page_load_handler(move |event, _| {
                            loaded.store(
                                matches!(event, wry::PageLoadEvent::Finished),
                                Ordering::Release,
                            );
                            page_ctx.request_repaint();
                        })
                        .with_ipc_handler(move |_| {
                            reports.fetch_add(1, Ordering::Relaxed);
                        })
                        .with_bounds(super::super::wry_bounds([20, 40, 640, 360]))
                        .with_html(
                            "<!doctype html><body>Rest fixture<script>\
                             let n=0;setInterval(()=>{n++;window.ipc.postMessage('report')},50);\
                             window.restState=()=>JSON.stringify({n,hidden:document.hidden});\
                             </script>",
                        )
                        .build_as_child(frame)
                        .unwrap();
                    self.view = Some(view);
                }
                let view = self.view.as_ref().unwrap();
                let (answers, asking) = (self.answers.clone(), self.asking.clone());
                // The state request and its pacing, as `poll_playback` makes
                // it: one at a time, no sooner than the interval for a hidden
                // or a shown player, and a frame when the answer arrives.
                let poll = |view: &WebView, last: &mut Option<Instant>, visible: bool| {
                    use super::super::{
                        begin_state_poll, schedule_state_poll, state_poll_interval, StatePoll,
                    };
                    match begin_state_poll(last, &asking, Instant::now(), visible) {
                        StatePoll::Waiting(wait) => {
                            schedule_state_poll(ctx, wait);
                            return false;
                        }
                        StatePoll::Pending => {
                            schedule_state_poll(ctx, state_poll_interval(visible));
                            return false;
                        }
                        StatePoll::Started => (),
                    }
                    schedule_state_poll(ctx, state_poll_interval(visible));
                    let (answers, asking, ctx) = (answers.clone(), asking.clone(), ctx.clone());
                    view.evaluate_script_with_callback("window.restState()", move |_| {
                        answers.fetch_add(1, Ordering::Relaxed);
                        asking.store(false, Ordering::Relaxed);
                        ctx.request_repaint();
                    })
                    .unwrap();
                    true
                };
                match self.phase {
                    // Shown and served at the visible pace until the page reports.
                    0 => {
                        if self.loaded.load(Ordering::Acquire) && self.reports.load(relaxed) >= 20 {
                            super::set_visible(view, false, [20, 40, 640, 360]).unwrap();
                            self.phase = 1;
                            self.started = Instant::now();
                            self.reports_before = self.reports.load(relaxed);
                        }
                        ctx.request_repaint_after(Duration::from_millis(33));
                    }
                    // Hidden and resting.
                    1 => {
                        self.frames += 1;
                        if self.started.elapsed() >= REST {
                            super::set_visible(view, true, [20, 40, 640, 360]).unwrap();
                            self.phase = 2;
                            ctx.request_repaint();
                        } else {
                            poll(view, &mut self.last_poll, false);
                            if waiting {
                                self.early += 1;
                                ctx.request_repaint_after(Duration::from_millis(33));
                            }
                            // `StreamsUi::repaint_after` for a resting player.
                            ctx.request_repaint_after(Duration::from_millis(500));
                        }
                    }
                    // Shown again. A request left from resting is answered
                    // first, so the one timed here is made after showing.
                    2 => {
                        let answered = self.answers.load(relaxed);
                        match self.shown {
                            None if !self.asking.load(relaxed) => {
                                self.rested = answered;
                                self.last_poll = None;
                                assert!(poll(view, &mut self.last_poll, true));
                                self.shown = Some(Instant::now());
                            }
                            Some(shown) if answered > self.rested => {
                                self.answered_in = shown.elapsed();
                                self.phase = 3;
                            }
                            _ => (),
                        }
                        ctx.request_repaint_after(Duration::from_millis(33));
                    }
                    _ => {
                        let reports = self.reports.load(relaxed) - self.reports_before;
                        eprintln!(
                            "rest: {} frames in {:?} ({} early), {} requests answered, {} reports, answered {:?} after showing",
                            self.frames, REST, self.early, self.rested, reports, self.answered_in
                        );
                        let at_30hz = REST.as_millis() as usize / 33;
                        *self.outcome.lock().unwrap() = if self.frames * 2 > at_30hz {
                            Err(format!("{} frames while resting", self.frames))
                        } else if self.rested < 6 {
                            Err(format!("only {} state requests answered", self.rested))
                        } else if reports == 0 {
                            Err("the page's reports stopped arriving".into())
                        } else if self.answered_in > Duration::from_secs(1) {
                            Err(format!("answered {:?} after showing", self.answered_in))
                        } else {
                            Ok(true)
                        };
                        self.phase = 4;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }
        let outcome = Arc::new(Mutex::new(Ok(false)));
        let result = outcome.clone();
        eframe::run_native(
            "Brick player rest test",
            eframe::NativeOptions {
                viewport: egui::ViewportBuilder::default().with_inner_size([980.0, 600.0]),
                event_loop_builder: Some(Box::new(|builder| {
                    #[cfg(target_os = "linux")]
                    {
                        use winit::platform::x11::EventLoopBuilderExtX11 as _;
                        builder.with_x11().with_any_thread(true);
                    }
                    #[cfg(target_os = "windows")]
                    {
                        use winit::platform::windows::EventLoopBuilderExtWindows as _;
                        builder.with_any_thread(true);
                    }
                })),
                ..Default::default()
            },
            Box::new(move |_| {
                Ok(Box::new(App {
                    view: None,
                    loaded: Arc::new(AtomicBool::new(false)),
                    reports: Default::default(),
                    answers: Default::default(),
                    asking: Arc::new(AtomicBool::new(false)),
                    started: Instant::now(),
                    phase: 0,
                    frames: 0,
                    early: 0,
                    last_poll: None,
                    rested: 0,
                    reports_before: 0,
                    shown: None,
                    answered_in: Duration::ZERO,
                    outcome,
                }))
            }),
        )
        .unwrap();
        assert_eq!(*result.lock().unwrap(), Ok(true));
    }
}
