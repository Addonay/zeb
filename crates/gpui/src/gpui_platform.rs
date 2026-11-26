//! Convenience crate that re-exports GPUI's platform traits and the
//! `current_platform` constructor so consumers don't need `#[cfg]` gating.

pub use crate::Platform;

use std::rc::Rc;

/// Returns a background executor for the current platform.
pub fn background_executor() -> crate::BackgroundExecutor {
    current_platform(true).background_executor()
}

pub fn application() -> crate::Application {
    crate::Application::with_platform(current_platform(false))
}

pub fn headless() -> crate::Application {
    crate::Application::with_platform(current_platform(true))
}

#[cfg(all(
    any(target_os = "linux", target_os = "freebsd"),
    not(target_env = "ohos")
))]
pub fn linux(allowed_modes: crate::WindowingModes) -> crate::Application {
    crate::Application::with_platform(crate::gpui_linux::linux_platform(allowed_modes))
}

/// Returns the default [`Platform`] for the current OS.
pub fn current_platform(headless: bool) -> Rc<dyn Platform> {
    crate::gpui_linux::current_platform(headless)
}

#[cfg(any(feature = "bench-support", feature = "test-support"))]
pub fn current_headless_renderer() -> anyhow::Result<Option<Box<dyn crate::PlatformHeadlessRenderer>>>
{
    crate::gpui_wgpu::WgpuHeadlessRenderer::new()
        .map(|renderer| Some(Box::new(renderer) as Box<dyn crate::PlatformHeadlessRenderer>))
}
