//! A part of a window, kept as a GPU texture another renderer can sample.
//!
//! A [`TextureExport`] names a region of a window: whatever element it wraps
//! ([`TextureExport::wrap`]). After every frame the window draws, the renderer
//! copies that region out of the frame it composed into a texture of the
//! export's own, on the same device. The copy is of finished pixels, so it
//! holds everything on screen there (nested layers, cached views, text,
//! embedded surfaces, and a menu opened over it), and the element itself
//! renders exactly as it otherwise would: no second window, no second
//! renderer and no extra layout.
//!
//! It costs one texture-to-texture copy of the region per drawn frame, and
//! nothing while the window draws nothing. An element that is not on screen is
//! not exported ([`TextureExport::is_on_screen`]); its texture keeps what it
//! last showed.
//!
//! This is not the layer cache's texture retention (see [`crate::layer`]):
//! that holds one layer's own primitives and refuses a layer with layers
//! inside it, so it cannot hold a panel.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;

use crate::{
    Bounds, Div, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Styled as _, div,
};

/// The latest copy of an exported region.
#[derive(Clone)]
pub struct ExportedTexture {
    /// The copy, on the window's device. Replaced when the region's size
    /// changes.
    pub texture: wgpu::Texture,
    /// A view that samples as linear colour: the sRGB view of the frame's
    /// format, so a shader gets linear values whatever the window's format.
    pub view: wgpu::TextureView,
    /// Size in device pixels.
    pub width: u32,
    pub height: u32,
    /// Raised by every copy: a consumer that draws on demand redraws when it
    /// changes.
    pub version: u64,
}

/// Where an export's element was, as of one frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Region {
    /// The visible part of the element, in the window's logical pixels.
    bounds: Bounds<Pixels>,
    scale_factor: f32,
}

#[derive(Default)]
struct State {
    region: Option<Region>,
    latest: Option<ExportedTexture>,
    /// The device `latest` is on.
    device: Option<wgpu::Device>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    on_screen: AtomicBool,
}

/// A handle on one exported region. Clones share it; any thread may read it.
#[derive(Clone, Default)]
pub struct TextureExport(Arc<Shared>);

impl TextureExport {
    /// An export that holds nothing until an element wrapped in it is drawn.
    pub fn new() -> Self {
        Self::default()
    }

    /// `child` in a container whose area is exported. The container fills its
    /// parent; style it further to change that.
    pub fn wrap(&self, child: impl IntoElement) -> Div {
        let export = self.clone();
        div()
            .size_full()
            .on_frame(move |geometry, window, _| {
                export.0.state.lock().region = Some(Region {
                    bounds: geometry.bounds.intersect(&geometry.content_mask.bounds),
                    scale_factor: geometry.scale_factor,
                });
                window.export_texture(export.clone());
            })
            .child(child)
    }

    /// The latest copy, once a frame with the element on screen was drawn.
    pub fn latest(&self) -> Option<ExportedTexture> {
        self.0.state.lock().latest.clone()
    }

    /// Where the exported pixels are in the window, in logical pixels: what a
    /// pointer event on the texture is sent to. `None` while the element is
    /// not on screen.
    pub fn window_bounds(&self) -> Option<Bounds<Pixels>> {
        self.is_on_screen()
            .then(|| self.0.state.lock().region.map(|region| region.bounds))
            .flatten()
    }

    /// Whether the last frame the window drew had the element in it.
    pub fn is_on_screen(&self) -> bool {
        self.0.on_screen.load(Ordering::Acquire)
    }

    /// Whether two handles name the same export.
    pub fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// The region as the last paint left it. A frame packet keeps this, so
    /// the copy is taken from the place the export was in *that* frame even
    /// when a newer paint has moved it since.
    pub(crate) fn region_snapshot(&self) -> Option<ExportRegion> {
        self.0.state.lock().region
    }
}

/// [`Region`] as a frame packet carries it.
pub(crate) type ExportRegion = Region;

/// The renderer's side: which exports the last frame held, and where.
#[derive(Default)]
pub(crate) struct ExportCopies {
    wanted: Vec<(TextureExport, Option<Region>)>,
}

/// A copy recorded but not yet submitted.
pub(crate) struct PendingExport {
    export: TextureExport,
    device: wgpu::Device,
    image: ExportedTexture,
}

impl ExportCopies {
    /// The exports of the frame about to be drawn.
    pub(crate) fn set_wanted(&mut self, exports: Vec<(TextureExport, Option<Region>)>) {
        for (old, _) in &self.wanted {
            if !exports.iter().any(|(export, _)| export.same_as(old)) {
                old.0.on_screen.store(false, Ordering::Release);
            }
        }
        self.wanted = exports;
    }

    /// Record the copy of each wanted region out of `frame`, the composed
    /// frame. Hand the result to [`publish`](Self::publish) once `encoder` is
    /// submitted.
    pub(crate) fn record(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        frame: &wgpu::Texture,
    ) -> Vec<PendingExport> {
        self.wanted
            .iter()
            .filter_map(|(export, region)| record_one(export, *region, device, encoder, frame))
            .collect()
    }

    /// Make the submitted copies the latest. Not before submission: a
    /// consumer must never see a texture whose copy is not on the queue.
    pub(crate) fn publish(pending: Vec<PendingExport>) {
        for PendingExport {
            export,
            device,
            image,
        } in pending
        {
            {
                let mut state = export.0.state.lock();
                state.latest = Some(image);
                state.device = Some(device);
            }
            export.0.on_screen.store(true, Ordering::Release);
        }
    }
}

/// The device pixels `region` covers of a `width` by `height` frame, as
/// `(x, y, width, height)`.
fn device_rect(region: Region, width: u32, height: u32) -> Option<(u32, u32, u32, u32)> {
    let scale = region.scale_factor;
    let edge = |value: f32, limit: u32| (value * scale).round().clamp(0.0, limit as f32) as u32;
    let left = edge(region.bounds.left().0, width);
    let top = edge(region.bounds.top().0, height);
    let right = edge(region.bounds.right().0, width);
    let bottom = edge(region.bounds.bottom().0, height);
    (right > left && bottom > top).then(|| (left, top, right - left, bottom - top))
}

fn record_one(
    export: &TextureExport,
    region: Option<Region>,
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    frame: &wgpu::Texture,
) -> Option<PendingExport> {
    let region = region?;
    let latest = {
        let mut state = export.0.state.lock();
        // A window that moved to another device (its own was lost) cannot use
        // the old copy, and neither can who samples it.
        if state.device.as_ref().is_some_and(|on| on != device) {
            state.device = None;
            state.latest = None;
        }
        state.latest.clone()
    };
    let Some((x, y, width, height)) = device_rect(region, frame.width(), frame.height()) else {
        export.0.on_screen.store(false, Ordering::Release);
        return None;
    };
    let format = frame.format();
    let version = latest.as_ref().map_or(0, |image| image.version) + 1;
    let reusable = latest.filter(|image| {
        // A texture of another size or format is remade.
        image.width == width && image.height == height && image.texture.format() == format
    });
    let mut image = reusable.unwrap_or_else(|| {
        let linear = format.add_srgb_suffix();
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("texture_export"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: if linear == format {
                &[]
            } else {
                std::slice::from_ref(&linear)
            },
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(linear),
            ..Default::default()
        });
        ExportedTexture {
            texture,
            view,
            width,
            height,
            version,
        }
    });
    image.version = version;
    encoder.copy_texture_to_texture(
        wgpu::TexelCopyTextureInfo {
            texture: frame,
            mip_level: 0,
            origin: wgpu::Origin3d { x, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        },
        image.texture.as_image_copy(),
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    Some(PendingExport {
        export: export.clone(),
        device: device.clone(),
        image,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{point, px, size};

    fn region(x: f32, y: f32, width: f32, height: f32, scale_factor: f32) -> Region {
        Region {
            bounds: Bounds::new(point(px(x), px(y)), size(px(width), px(height))),
            scale_factor,
        }
    }

    #[test]
    fn a_region_scales_to_device_pixels_and_stays_inside_the_frame() {
        assert_eq!(
            device_rect(region(10.0, 20.0, 100.0, 50.0, 1.5), 800, 600),
            Some((15, 30, 150, 75))
        );
        assert_eq!(
            device_rect(region(-10.0, 580.0, 900.0, 50.0, 1.0), 800, 600),
            Some((0, 580, 800, 20))
        );
        assert_eq!(device_rect(region(900.0, 0.0, 10.0, 10.0, 1.0), 800, 600), None);
        assert_eq!(device_rect(region(0.0, 0.0, 0.0, 10.0, 1.0), 800, 600), None);
    }
}
