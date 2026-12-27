//! The switch and host hooks for the UI compositor thread
//! (`.agents/UI_COMPOSITOR_DESIGN.md`, step 3).
//!
//! With the thread on, one thread ("UI compositor") owns every window's
//! swapchain and renderer: the UI thread hands it finished frames and never
//! waits on the GPU or on vsync, and a new frame of an external surface (the
//! 3D viewport) is composited without the UI thread. On by default on Windows,
//! the only platform that has it for now. Read once, when the platform starts.

use std::sync::{
    OnceLock,
    atomic::{AtomicBool, AtomicU8, Ordering},
};

/// 0: not set (read `WGPUI_COMPOSITOR_THREAD`), 1: off, 2: on.
static OVERRIDE: AtomicU8 = AtomicU8::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Turn the compositor thread on or off for platforms started after this
/// call (`None`: follow `WGPUI_COMPOSITOR_THREAD=0|1`). For a host setting.
pub fn set_enabled(enabled: Option<bool>) {
    OVERRIDE.store(
        match enabled {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Release,
    );
}

/// Whether a platform started now asks for the compositor thread.
pub fn enabled() -> bool {
    if cfg!(target_family = "wasm") {
        return false;
    }
    match OVERRIDE.load(Ordering::Acquire) {
        1 => false,
        2 => true,
        _ => std::env::var("WGPUI_COMPOSITOR_THREAD").map_or(cfg!(target_os = "windows"), |value| {
            matches!(value.trim(), "1" | "true" | "on")
        }),
    }
}

/// Whether a compositor thread is running in this process.
pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

pub(crate) fn set_active(active: bool) {
    ACTIVE.store(active, Ordering::Release);
}

/// What the host is told about the compositor thread, so it can list the
/// thread and watch it for stalls (Pulsar: `editor_task_queue::threads`).
pub struct ThreadHook {
    /// On the compositor thread, once, before its loop. Gets the thread's name.
    pub on_start: Box<dyn Fn(&'static str) + Send + Sync>,
    /// On the compositor thread, once per pass of its loop, and at least once
    /// a second while idle.
    pub on_beat: Box<dyn Fn() + Send + Sync>,
    /// On the compositor thread, when it ends.
    pub on_exit: Box<dyn Fn() + Send + Sync>,
}

static HOOK: OnceLock<ThreadHook> = OnceLock::new();

/// Install the host's hook. Once per process; `false` if one was installed.
pub fn install_thread_hook(hook: ThreadHook) -> bool {
    HOOK.set(hook).is_ok()
}

pub(crate) fn hook() -> Option<&'static ThreadHook> {
    HOOK.get()
}

/// What a panic on the compositor thread does (trade-off T5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanicPolicy {
    /// Default. The panic is raised again on the UI thread, which ends the
    /// process as a renderer panic on the UI thread always has.
    RaiseOnUiThread,
    /// `WGPUI_COMPOSITOR_PANIC=rebuild`: drop every renderer and keep going;
    /// each window makes a new renderer and draws everything again. Keeps
    /// unsaved work, and may hide the bug.
    Rebuild,
}

pub(crate) fn panic_policy() -> PanicPolicy {
    match std::env::var("WGPUI_COMPOSITOR_PANIC") {
        Ok(value) if value.trim() == "rebuild" => PanicPolicy::Rebuild,
        _ => PanicPolicy::RaiseOnUiThread,
    }
}
