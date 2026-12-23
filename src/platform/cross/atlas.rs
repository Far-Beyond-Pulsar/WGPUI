use std::sync::Arc;

use collections::FxHashMap;
use etagere::BucketedAtlasAllocator;
use parking_lot::Mutex;

use crate::{
    AtlasKey, AtlasTextureId, AtlasTextureKind, AtlasTile, Bounds, DevicePixels, PlatformAtlas,
    Point, Size,
    platform::{AtlasTextureList, cross::render_context::WgpuContext},
};

pub(crate) struct WgpuAtlas(Mutex<WgpuAtlasState>);

impl WgpuAtlas {
    pub(crate) fn new(context: Arc<WgpuContext>) -> Self {
        WgpuAtlas(Mutex::new(WgpuAtlasState {
            atlas_target: None,
            atlas_target_view: None,
            context,
            storage: WgpuAtlasStorage::default(),
            tiles_by_key: FxHashMap::default(),
            
            uploads: Vec::new(),
            destroyed_pages: Vec::new(),
            retired: Vec::new(),
        }))
    }

    /// Start over on `context`'s device after the old one was lost: every
    /// page is gone, so every tile is forgotten and rasterized again on first
    /// use. The pages are reported destroyed (see
    /// [`Self::drain_destroyed_pages`]) so retained sprites on them are drawn
    /// again rather than sampled from a new page that reuses their id. The
    /// atlas keeps its identity: views and the text system hold it.
    pub(crate) fn reset(&self, context: Arc<WgpuContext>) {
        let mut state = self.0.lock();
        let storage = std::mem::take(&mut state.storage);
        for list in [storage.monochrome_textures, storage.polychrome_textures] {
            let pages = list.textures.into_iter().flatten();
            state
                .destroyed_pages
                .extend(pages.map(|texture| texture.id));
        }
        state.tiles_by_key.clear();
        state.uploads.clear();
        state.retired.clear();
        state.atlas_target = None;
        state.atlas_target_view = None;
        state.context = context;
    }

    /// The context the atlas makes its pages on.
    #[cfg(test)]
    pub(crate) fn context(&self) -> Arc<WgpuContext> {
        self.0.lock().context.clone()
    }

    pub fn before_frame(&self, encoder: &mut wgpu::CommandEncoder) {
        self.0.lock().flush(encoder);
    }

    /// Drain every page whose contents changed under existing tile handles:
    /// fully-destroyed textures and tiles freed out of still-live pages alike.
    ///
    /// Layer-slab residency keys off these: any sprite run referencing an
    /// evicted page must not reach the GPU with stale texel ids, so the
    /// renderer poisons those layers and requests a re-record (see
    /// `slab_gpu`). Draining is destructive — each event is reported once.
    pub(crate) fn drain_destroyed_pages(&self) -> Vec<crate::AtlasTextureId> {
        std::mem::take(&mut self.0.lock().destroyed_pages)
    }

    /// The page's view, or `None` once the page has been destroyed. Retained
    /// content (slab spans, replayed layers and cached views) can still name a
    /// destroyed page for the frame in which the renderer discovers it, so
    /// draw paths must skip rather than index.
    pub(crate) fn try_texture_info(&self, texture_id: AtlasTextureId) -> Option<WgpuTextureInfo> {
        let state = self.0.lock();
        let textures = match texture_id.kind {
            crate::AtlasTextureKind::Monochrome => &state.storage.monochrome_textures,
            crate::AtlasTextureKind::Polychrome => &state.storage.polychrome_textures,
        };
        let texture = textures.textures.get(texture_id.index as usize)?.as_ref()?;
        Some(WgpuTextureInfo {
            raw_view: texture.raw_view.clone(),
        })
    }

    pub(crate) fn get_texture_info(&self, texture_id: AtlasTextureId) -> WgpuTextureInfo {
        let state = self.0.lock();
        let texture = &state.storage[texture_id];

        WgpuTextureInfo {
            raw_view: texture.raw_view.clone(),
        }
    }

    /// Sum of every live atlas texture's backing memory, monochrome and
    /// polychrome combined (Phase 3 of the profiling epic, issue #59).
    #[cfg(feature = "flamegraph")]
    pub(crate) fn memory_usage(&self) -> u64 {
        let state = self.0.lock();
        atlas_texture_list_memory_usage(&state.storage.monochrome_textures)
            + atlas_texture_list_memory_usage(&state.storage.polychrome_textures)
    }

    /// One atlas texture page's identity/metadata needed to read its pixel
    /// contents back for a triggered GPU deep capture (Phase 4b of the
    /// profiling epic, issue #72). Distinct from `get_texture_info`, which
    /// only exposes a `TextureView` -- enough to bind a sprite pipeline, but
    /// `copy_texture_to_buffer` needs the underlying `wgpu::Texture`
    /// directly, plus the pixel dimensions and texel size a caller needs to
    /// compute `wgpu::COPY_BYTES_PER_ROW_ALIGNMENT` row padding. Returns
    /// `None` if `texture_id` no longer refers to a live page (e.g. it was
    /// evicted between the draw call that touched it and this lookup --
    /// shouldn't happen within one frame's own command stream, but reported
    /// rather than panicking since there's no way to distinguish that from
    /// a genuinely stale id).
    #[cfg(feature = "flamegraph")]
    pub(crate) fn texture_snapshot(&self, texture_id: AtlasTextureId) -> Option<WgpuAtlasTextureSnapshot> {
        let state = self.0.lock();
        let texture = state.storage[texture_id.kind]
            .textures
            .get(texture_id.index as usize)?
            .as_ref()?;
        Some(WgpuAtlasTextureSnapshot {
            texture: texture.raw.clone(),
            width: texture.raw.width(),
            height: texture.raw.height(),
            // `texel_size` (not `WgpuAtlasTexture::bytes_per_pixel`, which
            // panics on any format outside the two this atlas currently
            // creates) so this stays correct rather than crashing if the
            // atlas ever grows a third texture kind.
            bytes_per_pixel: super::render_context::texel_size(texture.format) as u32,
        })
    }
}

/// See [`WgpuAtlas::texture_snapshot`].
#[cfg(feature = "flamegraph")]
pub(crate) struct WgpuAtlasTextureSnapshot {
    pub(crate) texture: wgpu::Texture,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bytes_per_pixel: u32,
}

#[cfg(feature = "flamegraph")]
fn atlas_texture_list_memory_usage(textures: &AtlasTextureList<WgpuAtlasTexture>) -> u64 {
    textures
        .textures
        .iter()
        .flatten()
        .map(|texture| super::render_context::texture_memory_bytes(&texture.raw))
        .sum()
}

impl PlatformAtlas for WgpuAtlas {
    fn get_or_insert_with<'a>(
        &self,
        key: &AtlasKey,
        build: &mut dyn FnMut() -> anyhow::Result<
            Option<(Size<DevicePixels>, std::borrow::Cow<'a, [u8]>)>,
        >,
    ) -> anyhow::Result<Option<AtlasTile>> {
        {
            let atlas = self.0.lock();
            if let Some(tile) = atlas.tiles_by_key.get(key) {
                #[cfg(feature = "flamegraph")]
                crate::record_atlas_cache_hit();
                return Ok(Some(tile.clone()));
            }
        }

        wgpui_scope!("new tile");
        #[cfg(feature = "flamegraph")]
        crate::record_atlas_cache_miss();
        // Rasterize without the lock: a glyph or image can take a while, and
        // the renderer looks pages up under the same lock.
        let Some((size, bytes)) = build()? else {
            return Ok(None);
        };

        let mut atlas = self.0.lock();
        let max_side = atlas.context.device.limits().max_texture_dimension_2d;
        let (size, bytes) = if size.width.0.max(size.height.0) as u32 > max_side {
            drop(atlas);
            let shrunk = shrink_to_fit(size, &bytes, key.texture_kind(), max_side)?;
            atlas = self.0.lock();
            shrunk
        } else {
            (size, bytes)
        };
        // Someone else may have made the tile meanwhile; theirs stands.
        if let Some(tile) = atlas.tiles_by_key.get(key) {
            return Ok(Some(tile.clone()));
        }
        let tile = atlas.allocate(size, key.texture_kind())?;
        #[cfg(feature = "flamegraph")]
        crate::record_atlas_tile_allocated();

        atlas.upload_texture(tile.texture_id, tile.bounds, &bytes);
        atlas.tiles_by_key.insert(key.clone(), tile.clone());
        Ok(Some(tile))
    }

    fn remove(&self, key: &AtlasKey) {
        let mut atlas = self.0.lock();

        let Some(id) = atlas.tiles_by_key.remove(key).map(|x| x.texture_id) else {
            return;
        };
        #[cfg(feature = "flamegraph")]
        crate::record_atlas_tile_evicted();

        let Some(Some(texture)) = atlas.storage[id.kind].textures.get_mut(id.index as usize)
        else {
            return;
        };
        texture.decrement_ref_count();
        if texture.is_unreferenced() && texture.retired_at.is_none() {
            // A tile removed from a live page is never handed out again (its
            // region is not returned to the allocator) and the texture is
            // unchanged, so every other layer on the page still draws
            // correctly; nothing is reported for it. Reporting that case
            // poisoned every retained layer sharing the page -- any panel
            // with an icon or image went blank until it happened to
            // re-render, whenever some other view dropped an image.
            //
            // An emptied page is retired, not destroyed: a frame built before
            // now may still be drawn and sample it. It takes no new tiles and
            // keeps its index until [`WgpuAtlas::reclaim`] is called with a
            // frame built after this.
            //
            // `WGPUI_ATLAS_RETIRE=0`: destroyed at once, as before retirement
            // (frames already built then skip its sprites and re-record).
            let epoch = if retire_pages() {
                crate::shared_runtime::upcoming_surface_id()
            } else {
                0
            };
            texture.retired_at = Some(epoch);
            atlas.retired.push((epoch, id));
            if epoch == 0 {
                drop(atlas);
                self.reclaim(0);
            }
        }
    }
}

/// `bytes` scaled down, keeping its proportions, so that neither side is longer
/// than `max_side`: a tile is stretched over the bounds it is painted in, so an
/// image larger than any texture still shows, with less detail.
fn shrink_to_fit(
    size: Size<DevicePixels>,
    bytes: &[u8],
    texture_kind: AtlasTextureKind,
    max_side: u32,
) -> anyhow::Result<(Size<DevicePixels>, std::borrow::Cow<'static, [u8]>)> {
    fn shrink<P: image::Pixel<Subpixel = u8> + 'static>(
        width: u32,
        height: u32,
        bytes: &[u8],
        new_width: u32,
        new_height: u32,
    ) -> Option<Vec<u8>> {
        let image = image::ImageBuffer::<P, &[u8]>::from_raw(width, height, bytes)?;
        let filter = image::imageops::FilterType::Triangle;
        Some(image::imageops::resize(&image, new_width, new_height, filter).into_raw())
    }

    let (width, height) = (size.width.0 as u32, size.height.0 as u32);
    let scale = max_side as f64 / width.max(height) as f64;
    let shrink_side = |side: u32| ((side as f64 * scale) as u32).clamp(1, max_side);
    let (new_width, new_height) = (shrink_side(width), shrink_side(height));
    log::warn!(
        "a {width}x{height} image is larger than a texture can be; drawn at {new_width}x{new_height}"
    );
    let pixels = match texture_kind {
        AtlasTextureKind::Monochrome => {
            shrink::<image::Luma<u8>>(width, height, bytes, new_width, new_height)
        }
        AtlasTextureKind::Polychrome => {
            shrink::<image::Rgba<u8>>(width, height, bytes, new_width, new_height)
        }
    }
    .ok_or_else(|| anyhow::anyhow!("{} bytes are too few for {width}x{height}", bytes.len()))?;
    Ok((
        Size {
            width: DevicePixels(new_width as i32),
            height: DevicePixels(new_height as i32),
        },
        pixels.into(),
    ))
}

/// Whether emptied pages wait for [`WgpuAtlas::reclaim`] (the default) or are
/// destroyed at once (`WGPUI_ATLAS_RETIRE=0`).
fn retire_pages() -> bool {
    static RETIRE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var("WGPUI_ATLAS_RETIRE").map_or(true, |value| value != "0")
    });
    *RETIRE
}

impl WgpuAtlas {
    /// Every frame from `epoch` on was built after the pages retired before
    /// it: destroy those pages now, free their indices, and report them
    /// destroyed so retained content that still names them is recorded
    /// again (see [`Self::drain_destroyed_pages`]). Called when a frame of
    /// that epoch is adopted for drawing, before it is drawn; no older frame
    /// is drawn after that.
    pub(crate) fn reclaim(&self, epoch: u64) {
        let mut guard = self.0.lock();
        let atlas = &mut *guard;
        if atlas.retired.is_empty() {
            return;
        }
        let mut index = 0;
        while index < atlas.retired.len() {
            let (retired_at, id) = atlas.retired[index];
            if retired_at > epoch {
                index += 1;
                continue;
            }
            atlas.retired.swap_remove(index);
            let list = &mut atlas.storage[id.kind];
            let Some(slot) = list.textures.get_mut(id.index as usize) else {
                continue;
            };
            // Only a destroyed page invalidates slab residency: its index is
            // recycled for a new texture, so retained sprites pointing at it
            // would sample unrelated content.
            if let Some(texture) = slot.take() {
                list.free_list.push(id.index as usize);
                atlas.destroyed_pages.push(id);
                // Dropped now: wgpu keeps it alive for work already submitted.
                texture.destroy(&atlas.context);
            }
        }
    }

    /// Pages emptied but not reclaimed yet, with the epoch they retired at.
    #[cfg(test)]
    pub(crate) fn retired_pages(&self) -> Vec<(u64, AtlasTextureId)> {
        self.0.lock().retired.clone()
    }
}

struct WgpuAtlasState {
    atlas_target: Option<wgpu::Texture>,
    atlas_target_view: Option<wgpu::TextureView>,
    context: Arc<WgpuContext>,
    storage: WgpuAtlasStorage,
    tiles_by_key: FxHashMap<AtlasKey, AtlasTile>,
    uploads: Vec<PendingUpload>,
    /// Evictions not yet reported to the slab registry: destroyed pages and
    /// tiles freed from live pages, deduplicated at drain time.
    destroyed_pages: Vec<crate::AtlasTextureId>,
    /// Emptied pages a frame built before them may still sample, with the
    /// epoch they retired at; see [`WgpuAtlas::reclaim`].
    retired: Vec<(u64, crate::AtlasTextureId)>,
}

impl WgpuAtlasState {
    fn allocate(
        &mut self,
        size: Size<DevicePixels>,
        texture_kind: AtlasTextureKind,
    ) -> anyhow::Result<AtlasTile> {
        {
            let textures = &mut self.storage[texture_kind];

            if let Some(tile) = textures
                .iter_mut()
                .rev()
                .find_map(|texture| texture.allocate(size))
            {
                return Ok(tile);
            }
        }

        let texture = self.push_texture(size, texture_kind);

        texture.allocate(size).ok_or_else(|| {
            anyhow::anyhow!(
                "newly created atlas texture of size {}x{} could not satisfy allocation of size {}x{}",
                texture.raw.width(),
                texture.raw.height(),
                size.width.0,
                size.height.0,
            )
        })
    }

    fn push_texture(
        &mut self,
        min_size: Size<DevicePixels>,
        texture_kind: AtlasTextureKind,
    ) -> &mut WgpuAtlasTexture {
        const DEFAULT_ATLAS_SIZE: Size<DevicePixels> = Size {
            width: DevicePixels(1024),
            height: DevicePixels(1024),
        };

        let size = min_size.max(&DEFAULT_ATLAS_SIZE);

        let (format, usage) = match texture_kind {
            AtlasTextureKind::Monochrome => (
                wgpu::TextureFormat::R8Unorm,
                wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::TEXTURE_BINDING,
            ),
            AtlasTextureKind::Polychrome => (
                wgpu::TextureFormat::Rgba8Unorm,
                wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::TEXTURE_BINDING,
            ),
        };

        let texture_raw = self
            .context
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("Atlas Texture"),
                size: wgpu::Extent3d {
                    width: size.width.0 as u32,
                    height: size.height.0 as u32,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });

        let texture_raw_view = texture_raw.create_view(&wgpu::TextureViewDescriptor {
            label: Some("Atlas Texture Raw"),
            format: Some(format),
            dimension: Some(wgpu::TextureViewDimension::D2),
            usage: Some(texture_raw.usage()),
            aspect: wgpu::TextureAspect::All,
            base_mip_level: 0,
            mip_level_count: None,
            base_array_layer: 0,
            array_layer_count: None,
            swizzle: wgpu::TextureComponentSwizzle::default(),
        });

        let texture_list = &mut self.storage[texture_kind];

        let index = texture_list.free_list.pop();

        let atlas_texture = WgpuAtlasTexture {
            id: AtlasTextureId {
                kind: texture_kind,
                index: index.unwrap_or(texture_list.textures.len()) as u32,
            },
            allocator: BucketedAtlasAllocator::new(size.into()),
            raw: texture_raw,
            raw_view: texture_raw_view,
            format,
            live_atlas_keys: 0,
            retired_at: None,
        };

        // If we popped a free slot from the free list, place the texture there;
        // otherwise append to the end.
        match index {
            Some(index) => {
                texture_list.textures[index] = Some(atlas_texture);
                texture_list
                    .textures
                    .get_mut(index)
                    .unwrap()
                    .as_mut()
                    .unwrap()
            }
            None => {
                texture_list.textures.push(Some(atlas_texture));
                texture_list.textures.last_mut().unwrap().as_mut().unwrap()
            }
        }
    }

    fn upload_texture(
        &mut self,
        texture_id: AtlasTextureId,
        bounds: Bounds<DevicePixels>,
        bytes: &[u8],
    ) {
        let texture = &self.storage[texture_id];
        let bytes_per_pixel = texture.bytes_per_pixel();
        let unpadded_bytes_per_row = bounds.size.width.to_bytes(bytes_per_pixel) as usize;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;
        let padded_bytes_per_row = (unpadded_bytes_per_row + align - 1) / align * align;
        let height = bounds.size.height.0 as usize;

        let padded_data = if padded_bytes_per_row != unpadded_bytes_per_row {
            let mut padded = vec![0u8; padded_bytes_per_row * height];
            for row in 0..height {
                let src_start = row * unpadded_bytes_per_row;
                let dst_start = row * padded_bytes_per_row;
                padded[dst_start..dst_start + unpadded_bytes_per_row]
                    .copy_from_slice(&bytes[src_start..src_start + unpadded_bytes_per_row]);
            }
            Some(padded)
        } else {
            None
        };

        let contents = padded_data.as_deref().unwrap_or(bytes);

        // Work around driver issues by using queue.write_texture directly
        // instead of staging through a buffer (see helio/ship_flight repro).
        let texture = &self.storage[texture_id];

        self.context.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture.raw,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: bounds.origin.x.into(),
                    y: bounds.origin.y.into(),
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            contents,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_bytes_per_row as u32),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: bounds.size.width.into(),
                height: bounds.size.height.into(),
                depth_or_array_layers: 1,
            },
        )
    }

    fn flush(&mut self, encoder: &mut wgpu::CommandEncoder) {
        for upload in self.uploads.drain(..) {
            let texture = &self.storage[upload.texture_id];

            encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &upload.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: upload.offset,
                        bytes_per_row: Some(upload.padded_bytes_per_row),
                        rows_per_image: None,
                    },
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &texture.raw,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: upload.bounds.origin.x.into(),
                        y: upload.bounds.origin.y.into(),
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: upload.bounds.size.width.into(),
                    height: upload.bounds.size.height.into(),
                    depth_or_array_layers: 1,
                },
            );
        }
    }
}

pub(crate) struct WgpuAtlasTexture {
    id: AtlasTextureId,
    allocator: BucketedAtlasAllocator,
    raw: wgpu::Texture,
    raw_view: wgpu::TextureView,
    format: wgpu::TextureFormat,
    live_atlas_keys: u32,
    /// Set when the page emptied: it takes no new tiles and waits for
    /// [`WgpuAtlas::reclaim`].
    retired_at: Option<u64>,
}

impl WgpuAtlasTexture {
    fn allocate(&mut self, size: Size<DevicePixels>) -> Option<AtlasTile> {
        if self.retired_at.is_some() {
            return None;
        }
        let allocation = self.allocator.allocate(size.into())?;

        let tile = AtlasTile {
            texture_id: self.id,
            tile_id: allocation.id.into(),
            padding: 0,
            bounds: Bounds {
                origin: allocation.rectangle.min.into(),
                size,
            },
        };

        self.live_atlas_keys += 1;

        Some(tile)
    }

    fn bytes_per_pixel(&self) -> u8 {
        self.format
            .block_copy_size(None)
            .expect("atlas texture format should have a known block copy size") as u8
    }

    fn decrement_ref_count(&mut self) {
        self.live_atlas_keys = self.live_atlas_keys.saturating_sub(1);
    }

    fn is_unreferenced(&self) -> bool {
        self.live_atlas_keys == 0
    }

    fn destroy(self, _context: &WgpuContext) {
        // NOTE(mdeand): In wgpu, textures are automatically cleaned up when dropped.
        // NOTE(mdeand): If there were any additional resources to free, they would be handled here.
    }
}

impl std::ops::Index<AtlasTextureKind> for WgpuAtlasStorage {
    type Output = AtlasTextureList<WgpuAtlasTexture>;
    fn index(&self, kind: AtlasTextureKind) -> &Self::Output {
        match kind {
            crate::AtlasTextureKind::Monochrome => &self.monochrome_textures,
            crate::AtlasTextureKind::Polychrome => &self.polychrome_textures,
        }
    }
}

impl std::ops::IndexMut<AtlasTextureKind> for WgpuAtlasStorage {
    fn index_mut(&mut self, kind: AtlasTextureKind) -> &mut Self::Output {
        match kind {
            crate::AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            crate::AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
        }
    }
}

impl std::ops::Index<AtlasTextureId> for WgpuAtlasStorage {
    type Output = WgpuAtlasTexture;
    fn index(&self, id: AtlasTextureId) -> &Self::Output {
        let textures = match id.kind {
            crate::AtlasTextureKind::Monochrome => &self.monochrome_textures,
            crate::AtlasTextureKind::Polychrome => &self.polychrome_textures,
        };

        textures[id.index as usize].as_ref().unwrap()
    }
}

#[derive(Default)]
struct WgpuAtlasStorage {
    monochrome_textures: AtlasTextureList<WgpuAtlasTexture>,
    polychrome_textures: AtlasTextureList<WgpuAtlasTexture>,
}

pub(crate) struct WgpuTextureInfo {
    pub raw_view: wgpu::TextureView,
}

struct PendingUpload {
    texture_id: AtlasTextureId,
    bounds: Bounds<DevicePixels>,
    buffer: wgpu::Buffer,
    offset: u64,
    padded_bytes_per_row: u32,
}

impl From<Size<DevicePixels>> for etagere::Size {
    fn from(size: Size<DevicePixels>) -> Self {
        etagere::Size::new(size.width.into(), size.height.into())
    }
}

impl From<etagere::Point> for Point<DevicePixels> {
    fn from(value: etagere::Point) -> Self {
        Point {
            x: DevicePixels::from(value.x),
            y: DevicePixels::from(value.y),
        }
    }
}

impl From<etagere::Size> for Size<DevicePixels> {
    fn from(size: etagere::Size) -> Self {
        Size {
            width: DevicePixels::from(size.width),
            height: DevicePixels::from(size.height),
        }
    }
}

impl From<etagere::Rectangle> for Bounds<DevicePixels> {
    fn from(rectangle: etagere::Rectangle) -> Self {
        Bounds {
            origin: rectangle.min.into(),
            size: rectangle.size().into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use image::{Frame, Rgba, RgbaImage};

    use crate::headless::HeadlessWindow;
    use crate::{
        Context, IntoElement, ObjectFit, ParentElement, Render, RenderImage, Styled, StyledImage,
        TestAppContext, Window, div, img, px, size,
    };

    struct Picture(Arc<RenderImage>);

    impl Render for Picture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().child(
                img(self.0.clone())
                    .w(px(200.))
                    .h(px(100.))
                    .object_fit(ObjectFit::Fill),
            )
        }
    }

    /// Wider than any GPU's textures. It used to fail validation, which ends
    /// the process.
    #[gpui::test]
    fn an_image_too_large_for_a_texture_is_drawn_smaller(cx: &mut TestAppContext) {
        const WIDTH: u32 = 40_000;
        const GREEN: Rgba<u8> = Rgba([0, 255, 0, 255]);
        const WHITE: Rgba<u8> = Rgba([255; 4]);
        let image = RgbaImage::from_fn(WIDTH, 40, |x, _| if x < WIDTH / 2 { GREEN } else { WHITE });
        let image = Arc::new(RenderImage::new([Frame::new(image)]));

        let window = cx.open_window(size(px(200.), px(100.)), move |_, _| Picture(image));
        let Some(headless) = HeadlessWindow::attach(window, cx) else {
            return;
        };
        let pixels = headless.presented();
        let (width, height) = headless.size();
        let pixel = |x: u32| {
            let index = ((height / 2 * width + x) * 4) as usize;
            &pixels[index..index + 4]
        };
        assert_eq!(pixel(width / 4), GREEN.0);
        assert_eq!(pixel(width * 3 / 4), WHITE.0);
    }
}
