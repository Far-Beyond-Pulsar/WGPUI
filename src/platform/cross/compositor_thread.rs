//! The threaded compositor driver (`.agents/UI_COMPOSITOR_DESIGN.md`, step 3).
//!
//! One thread, "UI compositor", owns every window's [`CompositorTarget`]
//! (renderer and swapchain). The UI thread posts finished frames and reads
//! feedback through a shared inbox; it never acquires, submits, presents or
//! configures a swapchain, and it never waits on this thread except for a
//! bounded time at window close ([`CLOSE_WAIT`]), renderer queries, a resize
//! step on Windows ([`ThreadedCompositor::release_and_wait`]) and shutdown
//! ([`SHUTDOWN_WAIT`]).
//!
//! A pass of the loop: wait until a window has work (a new packet, a new
//! external-surface frame, a new window size), a command, or a capture to
//! poll; run the commands (add, remove); for each window with work, apply
//! the newest size, **acquire first**, then take the newest packet (late
//! latch), draw it, or the packet drawn last when only a surface frame is
//! new; post feedback and wake the event loop when the UI must act.
//!
//! # Locks, in the order they may be taken
//!
//! 1. `Shared::inbox` (`parking_lot::Mutex`). Held only to move values in and
//!    out: never across a wgpu call, a wait, a renderer or registry call, or
//!    an event-loop send. The only lock taken while holding it is (2).
//! 2. A window's scene pool (`frame_packet::ScenePool`), taken when a
//!    superseded packet gives its scene back. A leaf: nothing is taken under it.
//!
//! Taken by the compositor with **no** lock of this module held, by the
//! renderer: the atlas lock, the surface registry lock (whose consumed waker
//! may call a producer that posts a surface frame here, i.e. registry ->
//! inbox, which is allowed because the inbox is never held when the registry
//! is taken), the context's buffer locks, and the submit gate
//! (`WgpuContext::gpu_submit_lock`: read around submit and present, write in
//! `Surface::configure`). The UI thread takes the submit gate's write side
//! never with this driver (swapchains are configured here), so a present
//! that waits for the window thread's message loop cannot deadlock against
//! it. The UI's waits (`remove`, `query`, `shutdown`) hold no lock.
//!
//! # Submit gate rules followed
//!
//! Acquire and configure happen outside any read section of the submit gate;
//! submit and present are inside one (the renderer's `render`); every
//! acquired image is presented; no `PollType::Wait` in steady state (pending
//! element captures are polled with `PollType::Poll`).

use std::{
    collections::VecDeque,
    panic::AssertUnwindSafe,
    sync::{
        Arc, mpsc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use collections::FxHashMap;
use parking_lot::{Condvar, Mutex};
use winit::event_loop::EventLoopProxy;

use super::{
    compositor::{CompositorService, CompositorTarget, WindowKey},
    dispatcher::CrossEvent,
    renderer::WgpuRenderer,
};
use crate::compositor_thread::{PanicPolicy, hook, panic_policy, set_active};
use crate::frame_packet::{FramePacket, RendererRequests};

/// How long closing a window waits for the compositor to drop its swapchain.
pub(crate) const CLOSE_WAIT: Duration = Duration::from_millis(500);
/// How long a renderer query (memory snapshot, frame snapshot) waits.
pub(crate) const QUERY_WAIT: Duration = Duration::from_millis(250);
/// How long shutdown waits for the thread to end.
pub(crate) const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);
/// Retry delay for a window that got no swapchain image, after the quick
/// retries: a minimized or occluded window is parked, never spun on.
const PARK: Duration = Duration::from_millis(50);
const QUICK_RETRY: Duration = Duration::from_millis(1);
const QUICK_RETRIES: u32 = 2;
/// How long a resize step waits for its frame to be presented.
const RESIZE_WAIT: Duration = Duration::from_millis(100);
/// Poll interval while element captures wait for their readback.
const CAPTURE_POLL: Duration = Duration::from_millis(4);
/// The host's heartbeat while idle.
const IDLE_BEAT: Duration = Duration::from_secs(1);
const THREAD_NAME: &str = "UI compositor";

type Job = Box<dyn FnOnce(Option<&mut CompositorTarget>) + Send>;

enum Command {
    /// Install (replacing) a window's renderer; its swapchain is configured here.
    Add(WindowKey, Box<WgpuRenderer>),
    /// Drop a window's renderer and swapchain, then acknowledge.
    Remove(WindowKey, mpsc::SyncSender<()>),
    /// Change a window's composite alpha mode before this pass's drawing.
    #[cfg(target_os = "windows")]
    SetTransparent(WindowKey, bool),
    /// Run after this pass's drawing (queries, test flushes).
    Run(WindowKey, Job),
}

/// One window's side of the inbox.
#[derive(Default)]
struct Slot {
    // UI -> compositor. Latest wins.
    pending: Option<FramePacket>,
    size: Option<(u32, u32)>,
    /// An external surface has a new frame (or a redraw is owed).
    surface_frame: bool,
    // Both ways.
    /// A renderer is installed or on its way (set by the UI's add, cleared by
    /// its remove and by the compositor when it drops one).
    has_target: bool,
    // Compositor -> UI.
    feedback: RendererRequests,
    /// The UI skipped a frame for want of credit: wake it when it returns.
    wants_credit: bool,
    redraw: bool,
    need_renderer: bool,
    /// The UI is handling a resize: draw nothing until it has posted the
    /// frame for the new size.
    held: bool,
    /// The compositor is drawing this window.
    busy: bool,
}

impl Slot {
    fn has_work(&self) -> bool {
        !self.held && (self.pending.is_some() || self.surface_frame || self.size.is_some())
    }
}

#[derive(Default)]
struct Inbox {
    slots: FxHashMap<WindowKey, Slot>,
    commands: VecDeque<Command>,
    /// Windows whose renderer was dropped here, to be dropped on the UI thread.
    released: Vec<Arc<winit::window::Window>>,
    shutdown: bool,
    stopped: bool,
    panicked: Option<String>,
}

struct Shared {
    inbox: Mutex<Inbox>,
    /// The compositor sleeps on it.
    work: Condvar,
    /// Signalled when the thread has stopped.
    stopped: Condvar,
    /// Signalled when a window has been drawn.
    drawn: Condvar,
    proxy: Option<Mutex<EventLoopProxy<CrossEvent>>>,
    /// A `CrossEvent::Compositor` is on its way and not handled yet.
    ui_wake_sent: AtomicBool,
    /// Something in the inbox is for the UI (redraw, new renderer, released
    /// window, panic).
    attention: AtomicBool,
}

impl Shared {
    /// Wake the event loop. Never called with the inbox held.
    fn wake_ui(&self) {
        self.attention.store(true, Ordering::Release);
        let Some(proxy) = &self.proxy else { return };
        if !self.ui_wake_sent.swap(true, Ordering::AcqRel) {
            let _ = proxy.lock().send_event(CrossEvent::Compositor);
        }
    }

    fn surface_frame(&self, key: WindowKey) {
        let mut inbox = self.inbox.lock();
        if let Some(slot) = inbox.slots.get_mut(&key)
            && slot.has_target
        {
            slot.surface_frame = true;
            drop(inbox);
            self.work.notify_one();
        }
    }
}

/// The UI thread's handle on the compositor thread.
pub(crate) struct ThreadedCompositor {
    shared: Arc<Shared>,
    next_key: AtomicU64,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl ThreadedCompositor {
    /// Start the thread. `proxy` wakes the event loop; `None` in tests, which
    /// call [`Self::service`] themselves.
    pub(crate) fn start(proxy: Option<EventLoopProxy<CrossEvent>>) -> std::io::Result<Arc<Self>> {
        let shared = Arc::new(Shared {
            inbox: Mutex::new(Inbox::default()),
            work: Condvar::new(),
            stopped: Condvar::new(),
            drawn: Condvar::new(),
            proxy: proxy.map(Mutex::new),
            ui_wake_sent: AtomicBool::new(false),
            attention: AtomicBool::new(false),
        });
        let thread = thread::Builder::new().name(THREAD_NAME.into()).spawn({
            let shared = shared.clone();
            move || run(shared)
        })?;
        Ok(Arc::new(Self {
            shared,
            next_key: AtomicU64::new(0),
            thread: Mutex::new(Some(thread)),
        }))
    }

    pub(crate) fn new_key(&self) -> WindowKey {
        self.next_key.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(crate) fn add(&self, key: WindowKey, renderer: WgpuRenderer) {
        let mut inbox = self.shared.inbox.lock();
        if inbox.stopped {
            drop(inbox);
            // Dropped here, on the UI thread, with its window.
            drop(renderer);
            return;
        }
        let slot = inbox.slots.entry(key).or_default();
        slot.has_target = true;
        slot.need_renderer = false;
        inbox.commands.push_back(Command::Add(key, Box::new(renderer)));
        drop(inbox);
        self.shared.work.notify_one();
    }

    /// Drop `key`'s renderer, waiting up to [`CLOSE_WAIT`] for it. Past
    /// that the window is handed back later through [`Self::service`].
    pub(crate) fn remove(&self, key: WindowKey) {
        let (acknowledge, acknowledged) = mpsc::sync_channel(1);
        let (stale, sent) = {
            let mut inbox = self.shared.inbox.lock();
            let stale = inbox.slots.remove(&key).and_then(|slot| slot.pending);
            let sent = !inbox.stopped;
            if sent {
                inbox.commands.push_back(Command::Remove(key, acknowledge));
            }
            (stale, sent)
        };
        if let Some(stale) = stale {
            stale.retire();
        }
        if sent {
            self.shared.work.notify_one();
            if let Err(mpsc::RecvTimeoutError::Timeout) = acknowledged.recv_timeout(CLOSE_WAIT) {
                log::warn!(
                    "UI compositor: window {key} not released within {CLOSE_WAIT:?}; \
                     its window is dropped when it is"
                );
                crate::render_stats::count("compositor: close wait timed out");
            }
        }
        self.drop_released();
    }

    pub(crate) fn has_target(&self, key: WindowKey) -> bool {
        self.shared
            .inbox
            .lock()
            .slots
            .get(&key)
            .is_some_and(|slot| slot.has_target)
    }

    pub(crate) fn query<R: Send + 'static>(
        &self,
        key: WindowKey,
        wait: Duration,
        f: impl FnOnce(&mut CompositorTarget) -> R + Send + 'static,
    ) -> Option<R> {
        let (reply, answer) = mpsc::sync_channel(1);
        {
            let mut inbox = self.shared.inbox.lock();
            if inbox.stopped {
                return None;
            }
            inbox.commands.push_back(Command::Run(
                key,
                Box::new(move |target| {
                    let _ = reply.send(target.map(f));
                }),
            ));
        }
        self.shared.work.notify_one();
        answer.recv_timeout(wait).ok().flatten()
    }

    pub(crate) fn post(&self, key: WindowKey, mut packet: FramePacket) {
        let mut inbox = self.shared.inbox.lock();
        let live = !inbox.stopped;
        match inbox.slots.get_mut(&key) {
            Some(slot) if live && slot.has_target => {
                if let Some(older) = slot.pending.take() {
                    crate::render_stats::count("compositor: packet superseded before drawing");
                    // Lock order: inbox, then the scene pool (a leaf).
                    packet.supersede(older);
                }
                slot.pending = Some(packet);
                drop(inbox);
                self.shared.work.notify_one();
            }
            _ => {
                drop(inbox);
                packet.retire();
            }
        }
    }

    pub(crate) fn frame_credit(&self, key: WindowKey) -> bool {
        let mut inbox = self.shared.inbox.lock();
        match inbox.slots.get_mut(&key) {
            Some(slot) if slot.has_target && slot.pending.is_some() => {
                slot.wants_credit = true;
                false
            }
            _ => true,
        }
    }

    pub(crate) fn resize(&self, key: WindowKey, size: (u32, u32)) -> bool {
        let mut inbox = self.shared.inbox.lock();
        match inbox.slots.get_mut(&key) {
            Some(slot) if slot.has_target => {
                slot.size = Some(size);
                drop(inbox);
                self.shared.work.notify_one();
                true
            }
            _ => false,
        }
    }

    /// Stop drawing `key` until [`Self::release_and_wait`], so a new size is
    /// never shown with the frame laid out for the old one.
    pub(crate) fn hold(&self, key: WindowKey) {
        if let Some(slot) = self.shared.inbox.lock().slots.get_mut(&key) {
            slot.held = true;
        }
    }

    /// Draw `key` again and wait until its new size and frame are presented.
    /// Only for a resize: Windows shows the new window size as soon as the
    /// message returns. `false` past [`RESIZE_WAIT`].
    pub(crate) fn release_and_wait(&self, key: WindowKey) -> bool {
        let deadline = Instant::now() + RESIZE_WAIT;
        let mut inbox = self.shared.inbox.lock();
        if let Some(slot) = inbox.slots.get_mut(&key) {
            slot.held = false;
        }
        self.shared.work.notify_one();
        loop {
            let done = inbox.stopped
                || inbox.slots.get(&key).is_none_or(|slot| {
                    !slot.has_target
                        || (!slot.busy && slot.size.is_none() && slot.pending.is_none())
                });
            if done {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            self.shared
                .drawn
                .wait_for(&mut inbox, Duration::from_millis(1));
            // Configuring or presenting a swapchain may send this thread a
            // window message and wait for the answer.
            #[cfg(target_os = "windows")]
            parking_lot::MutexGuard::unlocked(&mut inbox, dispatch_sent_messages);
        }
    }

    pub(crate) fn take_requests(&self, key: WindowKey) -> RendererRequests {
        let mut inbox = self.shared.inbox.lock();
        inbox
            .slots
            .get_mut(&key)
            .map(|slot| std::mem::take(&mut slot.feedback))
            .unwrap_or_default()
    }

    pub(crate) fn surface_frame(&self, key: WindowKey) {
        self.shared.surface_frame(key);
    }

    /// [`WgpuRenderer::set_transparent`] on the compositor thread, which then
    /// draws the frame it holds again.
    #[cfg(target_os = "windows")]
    pub(crate) fn set_transparent(&self, key: WindowKey, transparent: bool) {
        let mut inbox = self.shared.inbox.lock();
        if let Some(slot) = inbox.slots.get_mut(&key)
            && slot.has_target
        {
            slot.surface_frame = true;
            inbox
                .commands
                .push_back(Command::SetTransparent(key, transparent));
            drop(inbox);
            self.shared.work.notify_one();
        }
    }

    /// Wakes the compositor for a new frame of an external surface of `key`'s
    /// window. Holds only the shared inbox, not this handle, so a surface
    /// outliving the platform does not keep the thread alive.
    pub(crate) fn surface_waker(&self, key: WindowKey) -> Arc<dyn Fn() + Send + Sync> {
        let shared = Arc::downgrade(&self.shared);
        Arc::new(move || {
            if let Some(shared) = shared.upgrade() {
                shared.surface_frame(key);
            }
        })
    }

    pub(crate) fn service(&self) -> CompositorService {
        self.shared.ui_wake_sent.store(false, Ordering::Release);
        if !self.shared.attention.swap(false, Ordering::AcqRel) {
            return CompositorService::default();
        }
        let mut service = CompositorService::default();
        let (released, panicked) = {
            let mut inbox = self.shared.inbox.lock();
            for (key, slot) in inbox.slots.iter_mut() {
                if std::mem::take(&mut slot.redraw) {
                    service.redraw.push(*key);
                }
                if std::mem::take(&mut slot.need_renderer) {
                    service.need_renderer.push(*key);
                }
            }
            (std::mem::take(&mut inbox.released), inbox.panicked.clone())
        };
        drop(released);
        if let Some(message) = panicked {
            panic!("UI compositor thread panicked: {message}");
        }
        service
    }

    /// Drop windows the compositor handed back, here on the UI thread.
    fn drop_released(&self) {
        let released = std::mem::take(&mut self.shared.inbox.lock().released);
        drop(released);
    }

    pub(crate) fn shutdown(&self) {
        let Some(thread) = self.thread.lock().take() else {
            return;
        };
        let stopped = {
            let mut inbox = self.shared.inbox.lock();
            inbox.shutdown = true;
            self.shared.work.notify_one();
            let deadline = Instant::now() + SHUTDOWN_WAIT;
            while !inbox.stopped {
                if self.shared.stopped.wait_until(&mut inbox, deadline).timed_out() {
                    break;
                }
            }
            inbox.stopped
        };
        if stopped {
            let _ = thread.join();
        } else {
            log::error!("UI compositor thread did not stop within {SHUTDOWN_WAIT:?}; left running");
        }
        self.drop_released();
    }

    /// Tests: whether the thread has stopped.
    #[cfg(test)]
    pub(crate) fn stopped(&self) -> bool {
        self.shared.inbox.lock().stopped
    }
}

impl Drop for ThreadedCompositor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Handle messages other threads sent to this thread's windows, and no
/// posted or input message.
#[cfg(target_os = "windows")]
fn dispatch_sent_messages() {
    use windows::Win32::UI::WindowsAndMessaging::{
        MSG, PM_NOREMOVE, PM_QS_SENDMESSAGE, PeekMessageW,
    };
    let mut message = MSG::default();
    // SAFETY: `message` is a valid out pointer for the length of the call.
    unsafe {
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
    }
}

/// A target and its retry state, owned by the compositor thread.
struct Target {
    inner: CompositorTarget,
    retry_at: Option<Instant>,
    failures: u32,
    captures_pending: bool,
}

#[derive(Default)]
struct Work {
    commands: Vec<Command>,
    dirty: Vec<WindowKey>,
}

struct Worker {
    shared: Arc<Shared>,
    targets: FxHashMap<WindowKey, Target>,
}

fn run(shared: Arc<Shared>) {
    if let Some(hook) = hook() {
        (hook.on_start)(THREAD_NAME);
    }
    set_active(true);
    let policy = panic_policy();
    let mut worker = Worker {
        shared: shared.clone(),
        targets: FxHashMap::default(),
    };
    while let Some(work) = worker.wait_for_work() {
        if let Some(hook) = hook() {
            (hook.on_beat)();
        }
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| worker.do_work(work)));
        let Err(payload) = outcome else { continue };
        let message = panic_message(&*payload);
        log::error!("UI compositor thread panicked: {message}");
        match policy {
            PanicPolicy::Rebuild => worker.drop_all_for_rebuild(),
            PanicPolicy::RaiseOnUiThread => {
                shared.inbox.lock().panicked = Some(message);
                break;
            }
        }
    }
    worker.release_all();
    let stale: Vec<FramePacket> = {
        let mut inbox = shared.inbox.lock();
        inbox.stopped = true;
        inbox.commands.clear();
        inbox
            .slots
            .values_mut()
            .filter_map(|slot| slot.pending.take())
            .collect()
    };
    drop(stale);
    shared.stopped.notify_all();
    shared.wake_ui();
    set_active(false);
    if let Some(hook) = hook() {
        (hook.on_exit)();
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| message.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".to_string())
}

impl Worker {
    /// Sleep until there is something to do. `None` on shutdown.
    fn wait_for_work(&mut self) -> Option<Work> {
        let started = Instant::now();
        let mut inbox = self.shared.inbox.lock();
        loop {
            if inbox.shutdown {
                return None;
            }
            let now = Instant::now();
            let mut next_retry: Option<Instant> = None;
            let mut dirty = Vec::new();
            for (key, slot) in &inbox.slots {
                if !slot.has_work() {
                    continue;
                }
                match self.targets.get(key).and_then(|target| target.retry_at) {
                    Some(at) if at > now => {
                        next_retry = Some(next_retry.map_or(at, |next| next.min(at)));
                    }
                    _ => dirty.push(*key),
                }
            }
            if !inbox.commands.is_empty() || !dirty.is_empty() {
                return Some(Work {
                    commands: inbox.commands.drain(..).collect(),
                    dirty,
                });
            }
            let polling = self.targets.values().any(|target| target.captures_pending);
            let beat_at = started + IDLE_BEAT;
            let mut deadline = beat_at;
            if let Some(retry) = next_retry {
                deadline = deadline.min(retry);
            }
            if polling {
                deadline = deadline.min(now + CAPTURE_POLL);
            }
            let timed_out = self.shared.work.wait_until(&mut inbox, deadline).timed_out();
            if timed_out && (polling || Instant::now() >= beat_at) {
                return Some(Work::default());
            }
        }
    }

    fn do_work(&mut self, work: Work) {
        let mut runs = Vec::new();
        for command in work.commands {
            match command {
                Command::Add(key, renderer) => self.add(key, *renderer),
                Command::Remove(key, acknowledge) => {
                    if let Some(target) = self.targets.remove(&key) {
                        self.release(target);
                    }
                    let _ = acknowledge.send(());
                }
                #[cfg(target_os = "windows")]
                Command::SetTransparent(key, transparent) => {
                    if let Some(target) = self.targets.get_mut(&key) {
                        target.inner.renderer_mut().set_transparent(transparent);
                    }
                }
                Command::Run(key, job) => runs.push((key, job)),
            }
        }
        for key in work.dirty {
            self.draw_window(key);
            if let Some(slot) = self.shared.inbox.lock().slots.get_mut(&key) {
                slot.busy = false;
            }
            self.shared.drawn.notify_all();
        }
        for (key, job) in runs {
            job(self.targets.get_mut(&key).map(|target| &mut target.inner));
        }
        for target in self.targets.values_mut() {
            target.captures_pending = target.inner.poll_captures();
        }
    }

    fn add(&mut self, key: WindowKey, mut renderer: WgpuRenderer) {
        if let Some(old) = self.targets.remove(&key) {
            self.release(old);
        }
        renderer.set_recreates_lost_surface(false);
        // A failure (a busy GPU) is logged by the renderer, which tries again
        // when it next acquires, as inline.
        renderer.configure_surface();
        self.targets.insert(
            key,
            Target {
                inner: CompositorTarget::new(renderer).keeping_last(),
                retry_at: None,
                failures: 0,
                captures_pending: false,
            },
        );
    }

    /// Hand the target's window back to the UI thread and drop the rest here.
    fn release(&self, target: Target) {
        if let Some(window) = target.inner.release() {
            self.shared.inbox.lock().released.push(window);
            self.shared.wake_ui();
        }
    }

    fn release_all(&mut self) {
        for (_, target) in std::mem::take(&mut self.targets) {
            if std::panic::catch_unwind(AssertUnwindSafe(|| self.release(target))).is_err() {
                log::error!("UI compositor: a renderer panicked while being dropped");
            }
        }
    }

    /// After a panic under [`PanicPolicy::Rebuild`]: drop every renderer and
    /// ask the UI for new ones.
    fn drop_all_for_rebuild(&mut self) {
        let keys: Vec<WindowKey> = self.targets.keys().copied().collect();
        self.release_all();
        let stale: Vec<FramePacket> = {
            let mut inbox = self.shared.inbox.lock();
            keys.iter()
                .filter_map(|key| {
                    let slot = inbox.slots.get_mut(key)?;
                    slot.has_target = false;
                    slot.need_renderer = true;
                    slot.surface_frame = false;
                    slot.size = None;
                    slot.pending.take()
                })
                .collect()
        };
        drop(stale);
        self.shared.wake_ui();
    }

    /// Clear a window's work that no target can do (removed, device lost).
    fn drop_work(&self, key: WindowKey) {
        let stale = {
            let mut inbox = self.shared.inbox.lock();
            inbox.slots.get_mut(&key).and_then(|slot| {
                slot.size = None;
                slot.surface_frame = false;
                slot.pending.take()
            })
        };
        if let Some(stale) = stale {
            stale.retire();
        }
    }

    fn draw_window(&mut self, key: WindowKey) {
        let Some(target) = self.targets.get_mut(&key) else {
            self.drop_work(key);
            return;
        };
        if target.inner.renderer().is_device_lost() {
            // The UI replaces the device and every renderer
            // (`AppState::recover_lost_device`).
            self.drop_work(key);
            return;
        }
        let now = Instant::now();
        if !target.inner.renderer().has_drawable_area() {
            // Minimized: keep everything pending, look again later.
            target.retry_at = Some(now + PARK);
            return;
        }
        let (size, surface_frame, has_pending) = {
            let mut inbox = self.shared.inbox.lock();
            let Some(slot) = inbox.slots.get_mut(&key) else {
                return;
            };
            if slot.held {
                return;
            }
            slot.busy = true;
            (
                slot.size.take(),
                std::mem::take(&mut slot.surface_frame),
                slot.pending.is_some(),
            )
        };
        if let Some((width, height)) = size
            && target.inner.renderer().frame_size() != (width, height)
        {
            target.inner.renderer_mut().update_drawable_size(crate::Size {
                width: crate::DevicePixels(width as i32),
                height: crate::DevicePixels(height as i32),
            });
        }
        if !has_pending && !target.inner.has_last() {
            return;
        }
        let Some(acquired) = target.inner.renderer_mut().acquire() else {
            if target.inner.renderer().surface_missing() {
                // Lost swapchain: a new one is made on the window's thread.
                let target = self.targets.remove(&key).expect("target present");
                self.release(target);
                let stale = {
                    let mut inbox = self.shared.inbox.lock();
                    inbox.slots.get_mut(&key).and_then(|slot| {
                        slot.has_target = false;
                        slot.need_renderer = true;
                        slot.surface_frame = false;
                        slot.pending.take()
                    })
                };
                if let Some(stale) = stale {
                    stale.retire();
                }
                self.shared.wake_ui();
                return;
            }
            target.failures += 1;
            target.retry_at = Some(
                now + if target.failures <= QUICK_RETRIES {
                    QUICK_RETRY
                } else {
                    PARK
                },
            );
            crate::render_stats::count("compositor: no swapchain image, retrying");
            // The frame is still owed: a packet stays pending by itself.
            if surface_frame || size.is_some() {
                if let Some(slot) = self.shared.inbox.lock().slots.get_mut(&key) {
                    slot.surface_frame = true;
                }
            }
            return;
        };
        target.retry_at = None;
        target.failures = 0;
        // Late latch: the newest packet, taken only now that an image is ours.
        // So is a surface frame announced since: the renderer promotes the
        // newest one while drawing, and answering it again would show the
        // same picture twice.
        let (packet, credit_returned) = {
            let mut inbox = self.shared.inbox.lock();
            match inbox.slots.get_mut(&key) {
                Some(slot) => {
                    slot.surface_frame = false;
                    let packet = slot.pending.take();
                    let woken = packet.is_some() && std::mem::take(&mut slot.wants_credit);
                    (packet, woken)
                }
                None => (None, false),
            }
        };
        target.inner.draw_acquired(acquired, packet);
        let requests = target.inner.take_requests();
        if credit_returned || !requests.is_empty() {
            if let Some(slot) = self.shared.inbox.lock().slots.get_mut(&key) {
                slot.feedback.append(requests);
                slot.redraw = true;
            }
            self.shared.wake_ui();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_packet::FrameScene;
    use crate::platform::cross::{
        atlas::WgpuAtlas,
        render_context::{WgpuContext, WgpuOptions},
        surface_registry::SurfaceId,
    };
    use crate::scene::{PaintSurface, SurfaceContent};
    use crate::{Bounds, ContentMask, ScaledPixels, point, size};
    use std::sync::Barrier;

    const SIDE: u32 = 32;
    const LONG: Duration = Duration::from_secs(10);

    fn gpu() -> Option<Arc<WgpuContext>> {
        match WgpuContext::new(&WgpuOptions::default()) {
            Ok(context) => Some(Arc::new(context)),
            Err(_) => {
                eprintln!("no wgpu adapter; skipping");
                None
            }
        }
    }

    fn full() -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(ScaledPixels(SIDE as f32), ScaledPixels(SIDE as f32)),
        }
    }

    /// A frame showing the external surface `id` over the whole target.
    fn frame_with_surface(id: SurfaceId) -> FrameScene {
        let mut scene = FrameScene::default();
        scene.insert_primitive(PaintSurface {
            order: 0,
            bounds: full(),
            content_mask: ContentMask { bounds: full() },
            content: SurfaceContent::Wgpu(id),
        });
        scene.finish();
        scene
    }

    fn headless(context: &Arc<WgpuContext>) -> WgpuRenderer {
        let atlas = Arc::new(WgpuAtlas::new(context.clone()));
        WgpuRenderer::new_headless(context.clone(), atlas, SIDE, SIDE)
    }

    /// Wait until everything posted so far was drawn.
    fn flush(compositor: &ThreadedCompositor, key: WindowKey) {
        compositor.query(key, LONG, |_| ()).expect("compositor answers");
    }

    /// The gate's CI form (design 10.1): the UI posts one frame and then
    /// blocks; a producer publishes frames into an external surface, each
    /// after the last was consumed. Every one is consumed while the UI is
    /// still blocked: the viewport no longer waits for the UI thread.
    #[test]
    fn surface_frames_reach_the_screen_while_the_ui_thread_is_blocked() {
        let Some(context) = gpu() else { return };
        let compositor = ThreadedCompositor::start(None).unwrap();
        let key = compositor.new_key();
        compositor.add(key, headless(&context));
        let registry = context.surface_registry.clone();
        let surface = registry.create_with_color_conversion(
            &context.device,
            SIDE,
            SIDE,
            wgpu::TextureFormat::Rgba8Unorm,
            crate::SurfaceColorConversion::None,
        );
        let frame = frame_with_surface(surface);
        compositor.post(key, FramePacket::new(&frame, &[], Vec::new()));
        flush(&compositor, key);

        const FRAMES: u64 = 30;
        let ui_blocked = Arc::new(Barrier::new(2));
        let producer = thread::spawn({
            let (context, registry, ui_blocked) =
                (context.clone(), registry.clone(), ui_blocked.clone());
            let waker = compositor.surface_waker(key);
            move || {
                for _ in 0..FRAMES {
                    let started = Instant::now();
                    while registry.has_unconsumed_frame(surface) {
                        assert!(started.elapsed() < LONG, "a frame was never consumed");
                        thread::sleep(Duration::from_micros(200));
                    }
                    let view = registry.back_view(surface).expect("surface");
                    let mut encoder = context
                        .device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::GREEN),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    let index = {
                        let _gate = context.gpu_submit_lock.read();
                        context.queue.submit(Some(encoder.finish()))
                    };
                    registry.swap_rendering_ready(surface, index);
                    waker();
                }
                while registry.has_unconsumed_frame(surface) {
                    thread::sleep(Duration::from_micros(200));
                }
                // Only now may the UI thread move again.
                ui_blocked.wait();
            }
        });
        // The UI thread: blocked until the producer is done.
        ui_blocked.wait();
        producer.join().expect("producer");
        assert!(!registry.has_unconsumed_frame(surface));
        assert_eq!(registry.frame_generation(surface), Some(FRAMES));
        registry.remove(surface);
        compositor.remove(key);
        compositor.shutdown();
        assert!(compositor.stopped());
    }

    /// Credit pacing (design 5.6): with a packet not taken yet, the UI gets
    /// no credit and the compositor wakes it once it takes the packet.
    #[test]
    fn the_ui_builds_one_frame_ahead_and_is_woken_when_it_is_taken() {
        let Some(context) = gpu() else { return };
        let compositor = ThreadedCompositor::start(None).unwrap();
        let key = compositor.new_key();
        // Hold the compositor in a query so the packet cannot be taken yet.
        let (hold, release) = mpsc::sync_channel::<()>(0);
        compositor.add(key, headless(&context));
        flush(&compositor, key);
        {
            let mut inbox = compositor.shared.inbox.lock();
            inbox.commands.push_back(Command::Run(
                key,
                Box::new(move |_| {
                    let _ = release.recv();
                }),
            ));
        }
        compositor.shared.work.notify_one();
        thread::sleep(Duration::from_millis(20));
        let frame = {
            let mut scene = FrameScene::default();
            scene.finish();
            scene
        };
        assert!(compositor.frame_credit(key));
        compositor.post(key, FramePacket::new(&frame, &[], Vec::new()));
        assert!(!compositor.frame_credit(key), "a second frame before the first is taken");
        drop(hold);
        flush(&compositor, key);
        assert!(compositor.frame_credit(key));
        let service = compositor.service();
        assert_eq!(service.redraw, vec![key], "the waiting UI is woken");
        compositor.shutdown();
    }

    /// A held window draws nothing; releasing it presents the new size and
    /// the frame posted for it before returning.
    #[test]
    fn a_resize_is_presented_before_the_wait_returns() {
        let Some(context) = gpu() else { return };
        let compositor = ThreadedCompositor::start(None).unwrap();
        let key = compositor.new_key();
        compositor.add(key, headless(&context));
        flush(&compositor, key);
        let frame = {
            let mut scene = FrameScene::default();
            scene.finish();
            scene
        };
        compositor.hold(key);
        assert!(compositor.resize(key, (SIDE * 2, SIDE * 2)));
        compositor.post(key, FramePacket::new(&frame, &[], Vec::new()));
        flush(&compositor, key);
        assert!(!compositor.frame_credit(key), "drawn while held");
        assert!(compositor.release_and_wait(key));
        assert!(compositor.frame_credit(key));
        let size = compositor
            .query(key, LONG, |target| target.renderer().frame_size())
            .expect("answers");
        assert_eq!(size, (SIDE * 2, SIDE * 2));
        compositor.shutdown();
    }

    /// Closing waits for the swapchain to go, and the window it presented to
    /// comes back to be dropped on the UI thread; a removed window's packets
    /// are dropped, never drawn.
    #[test]
    fn remove_is_bounded_and_drops_everything_of_the_window() {
        let Some(context) = gpu() else { return };
        let compositor = ThreadedCompositor::start(None).unwrap();
        for _ in 0..20 {
            let key = compositor.new_key();
            compositor.add(key, headless(&context));
            let frame = {
                let mut scene = FrameScene::default();
                scene.finish();
                scene
            };
            compositor.post(key, FramePacket::new(&frame, &[], Vec::new()));
            let started = Instant::now();
            compositor.remove(key);
            assert!(started.elapsed() < CLOSE_WAIT + Duration::from_millis(100));
            assert!(!compositor.has_target(key));
            compositor.post(key, FramePacket::new(&frame, &[], Vec::new()));
            assert!(compositor.frame_credit(key), "no credit is held for a closed window");
        }
        compositor.shutdown();
        // Calls after shutdown return at once.
        let started = Instant::now();
        compositor.remove(1);
        assert!(compositor.query(1, LONG, |_| ()).is_none());
        assert!(started.elapsed() < Duration::from_millis(50));
    }

    /// Device loss (design 6.6): the compositor stops drawing on a lost
    /// device by itself, removing the window does not hang, and a renderer
    /// on a new device draws.
    #[test]
    fn a_lost_device_stops_drawing_and_a_new_one_takes_over() {
        let Some(context) = gpu() else { return };
        let compositor = ThreadedCompositor::start(None).unwrap();
        let key = compositor.new_key();
        compositor.add(key, headless(&context));
        let frame = {
            let mut scene = FrameScene::default();
            scene.finish();
            scene
        };
        compositor.post(key, FramePacket::new(&frame, &[], Vec::new()));
        flush(&compositor, key);
        context.device.destroy();
        let _ = context.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(5)),
        });
        assert!(context.is_lost());
        // Frames for the lost device are dropped, not drawn.
        compositor.post(key, FramePacket::new(&frame, &[], Vec::new()));
        flush(&compositor, key);
        assert!(compositor.frame_credit(key));
        let started = Instant::now();
        compositor.remove(key);
        assert!(started.elapsed() < CLOSE_WAIT);

        let Some(replacement) = gpu() else { return };
        compositor.add(key, headless(&replacement));
        let tile_frame = {
            let mut scene = FrameScene::default();
            scene.insert_primitive(crate::scene::Quad {
                bounds: full(),
                content_mask: ContentMask { bounds: full() },
                background: crate::green().into(),
                ..Default::default()
            });
            scene.finish();
            scene
        };
        compositor.post(key, FramePacket::new(&tile_frame, &[], Vec::new()));
        let pixel = compositor
            .query(key, LONG, |target| {
                let pixels = target.renderer().read_back_frame();
                let index = ((SIDE / 2 * SIDE + SIDE / 2) * 4) as usize;
                <[u8; 4]>::try_from(&pixels[index..index + 4]).unwrap()
            })
            .expect("drawn");
        assert!(pixel[1] > 100 && pixel[0] < 30 && pixel[2] < 30, "{pixel:?}");
        compositor.shutdown();
    }

    /// A panic on the compositor thread reaches the UI thread (trade-off T5,
    /// default): the next `service` raises it.
    #[test]
    fn a_compositor_panic_is_raised_on_the_ui_thread() {
        let compositor = ThreadedCompositor::start(None).unwrap();
        {
            let mut inbox = compositor.shared.inbox.lock();
            inbox
                .commands
                .push_back(Command::Run(1, Box::new(|_| panic!("on purpose"))));
        }
        compositor.shared.work.notify_one();
        let started = Instant::now();
        while !compositor.stopped() {
            assert!(started.elapsed() < LONG);
            thread::sleep(Duration::from_millis(1));
        }
        let raised = std::panic::catch_unwind(AssertUnwindSafe(|| compositor.service()));
        let message = panic_message(&*raised.err().expect("raised"));
        assert!(message.contains("on purpose"), "{message}");
    }
}
