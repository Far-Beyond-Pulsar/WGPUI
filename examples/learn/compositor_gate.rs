//! The compositor gate, measured (`.agents/UI_COMPOSITOR_DESIGN.md`, 10.1).
//!
//! A render thread fills an external surface as fast as the GPU draws its
//! frames (at most two of them queued), the way the editor's viewport does
//! with no frame rate limit. The UI only composites it: every published frame
//! is a display-only re-present (`refresh_buffers`).
//!
//! Run it twice and compare:
//!
//! ```sh
//! cargo run --example compositor_gate                                  # unstalled
//! WGPUI_DEBUG_UI_STALL_MS=50 cargo run --example compositor_gate       # 50 ms every 500 ms
//! ```
//!
//! `GATE_SECONDS` (default 8) sets the length. At the end it prints, in
//! milliseconds: the spacing of presents that showed a new viewport frame,
//! the producer's frame spacing, its `queue.submit` time, the present call's
//! time, and then exits. With one thread presenting everything
//! (`WGPUI_COMPOSITOR_THREAD=0`) a 50 ms stall shows up as gaps near 50 ms;
//! the gate passes when it does not.

use gpui::{
    App, Application, Context, Render, WgpuSurfaceHandle, Window, WindowOptions, div, prelude::*,
    px, rgb, wgpu_surface,
};
use parking_lot::Mutex;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

/// Frames of the producer the GPU may still be working on when it starts the
/// next, as the editor's `rendering.frames_in_flight`.
const FRAMES_IN_FLIGHT: usize = 2;

#[derive(Default)]
struct ProducerLog {
    publish_intervals_ms: Vec<f64>,
    submit_ms: Vec<f64>,
}

struct Gate {
    surface: WgpuSurfaceHandle,
    published: Arc<AtomicU64>,
    seen: u64,
}

impl Render for Gate {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .bg(rgb(0x101018))
            .child(wgpu_surface(self.surface.clone()).absolute().inset_0())
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .left(px(8.))
                    .p(px(6.))
                    .bg(rgb(0x000000))
                    .text_color(rgb(0xddddee))
                    .child("compositor gate: the viewport under a UI overlay"),
            )
    }
}

/// Each frame, composite a newly published viewport frame without
/// re-rendering any view: what the editor's frame pump does.
fn pump(view: gpui::Entity<Gate>, window: &mut Window, cx: &mut App) {
    let published = view.read(cx).published.load(Ordering::Acquire);
    if published != view.read(cx).seen {
        view.update(cx, |gate, _| gate.seen = published);
        window.refresh_buffers();
    }
    window.on_next_frame(move |window, cx| pump(view, window, cx));
}

fn produce(
    surface: WgpuSurfaceHandle,
    published: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    log: Arc<Mutex<ProducerLog>>,
) {
    let in_flight = Arc::new(AtomicUsize::new(0));
    let device = surface.device().clone();
    let queue = surface.queue().clone();
    let mut last_publish: Option<Instant> = None;
    let mut frame = 0u64;
    while !stop.load(Ordering::Acquire) {
        if in_flight.load(Ordering::Acquire) >= FRAMES_IN_FLIGHT {
            if let Err(error) = device.poll(wgpu::PollType::Poll) {
                log::error!("polling the device: {error}");
            }
            if in_flight.load(Ordering::Acquire) >= FRAMES_IN_FLIGHT {
                std::thread::yield_now();
            }
            continue;
        }
        let Some(view) = surface.back_buffer_view() else {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };
        frame += 1;
        let t = (frame % 120) as f64 / 120.0;
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("gate producer"),
        });
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("gate producer clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: t,
                        g: 0.3,
                        b: 1.0 - t,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        let commands = encoder.finish();
        drop(view);
        let submit_started = Instant::now();
        let index = {
            let _queue = surface.submit_guard();
            queue.submit(Some(commands))
        };
        in_flight.fetch_add(1, Ordering::AcqRel);
        queue.on_submitted_work_done({
            let in_flight = in_flight.clone();
            move || {
                in_flight.fetch_sub(1, Ordering::AcqRel);
            }
        });
        let submit = submit_started.elapsed();
        surface.present_synced_silent(index);
        published.fetch_add(1, Ordering::AcqRel);
        surface.request_frame();
        let now = Instant::now();
        let mut log = log.lock();
        log.submit_ms.push(submit.as_secs_f64() * 1000.0);
        if let Some(last) = last_publish {
            log.publish_intervals_ms
                .push(now.duration_since(last).as_secs_f64() * 1000.0);
        }
        last_publish = Some(now);
    }
}

fn main() {
    env_logger::init();
    let seconds: u64 = std::env::var("GATE_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8);
    gpui::present_timing::set_enabled(true);
    Application::new().run(move |cx: &mut App| {
        let stop = Arc::new(AtomicBool::new(false));
        let log = Arc::new(Mutex::new(ProducerLog::default()));
        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::centered(
                        None,
                        gpui::size(px(800.), px(600.)),
                        cx,
                    ))),
                    ..Default::default()
                },
                |window, cx| {
                    let surface = window
                        .create_wgpu_surface(800, 600, wgpu::TextureFormat::Rgba8UnormSrgb)
                        .expect("WgpuSurface not supported on this platform");
                    let published = Arc::new(AtomicU64::new(0));
                    std::thread::Builder::new()
                        .name("gate producer".into())
                        .spawn({
                            let (surface, published, stop, log) =
                                (surface.clone(), published.clone(), stop.clone(), log.clone());
                            move || produce(surface, published, stop, log)
                        })
                        .expect("producer thread");
                    let view = cx.new(|_| Gate {
                        surface,
                        published,
                        seen: 0,
                    });
                    let pumped = view.clone();
                    window.on_next_frame(move |window, cx| pump(pumped, window, cx));
                    view
                },
            )
            .expect("window");
        let _ = window;
        // Let the first frames and pipeline creation pass before measuring.
        cx.spawn(async move |cx| {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            gpui::present_timing::reset();
            log.lock().publish_intervals_ms.clear();
            log.lock().submit_ms.clear();
            cx.background_executor()
                .timer(Duration::from_secs(seconds))
                .await;
            stop.store(true, Ordering::Release);
            let summary = gpui::present_timing::summary();
            let log = log.lock();
            let stall = gpui::debug_ui_stall::current();
            println!(
                "GATE stall={}",
                stall.map_or("none".to_string(), |stall| format!(
                    "{}ms every {}ms",
                    stall.stall.as_millis(),
                    stall.every.as_millis()
                ))
            );
            println!("GATE viewport presents (new surface frame): {}", summary.surface_interval);
            println!("GATE all presents:                          {}", summary.present_interval);
            println!("GATE present call:                          {}", summary.present_call);
            println!(
                "GATE producer frame spacing:                {}",
                gpui::present_timing::Percentiles::of(log.publish_intervals_ms.clone())
            );
            println!(
                "GATE producer queue.submit:                 {}",
                gpui::present_timing::Percentiles::of(log.submit_ms.clone())
            );
            let gaps = |limit: f64| {
                log.publish_intervals_ms
                    .iter()
                    .filter(|interval| **interval >= limit)
                    .count()
            };
            println!(
                "GATE producer gaps >= 40 ms: {}, >= 90 ms: {}",
                gaps(40.),
                gaps(90.)
            );
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}
