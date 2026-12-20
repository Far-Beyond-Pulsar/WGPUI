//! What the UI hands the compositor for one frame, and how scenes are shared
//! between them without copying (`.agents/UI_COMPOSITOR_DESIGN.md`, 5.2-5.3).
//!
//! A window builds its scene in place, then seals it: the finished scene is
//! an `Arc<Scene>` that the window keeps (later frames replay ranges out of
//! it) and a [`FramePacket`] shares with the compositor. Building the next
//! scene needs a scene nobody else holds; a retired one goes back to a small
//! pool so its allocations are kept.

use std::sync::Arc;

use parking_lot::Mutex;

use crate::{
    AtlasTextureId, LayerKey, Scene, TextureExport, platform::FrameCaptureRequest,
    texture_export::ExportRegion,
};

/// Finished scenes nobody else holds any more, kept for their allocations
/// (the `Arc` included).
pub(crate) type ScenePool = Arc<Mutex<Vec<Arc<Scene>>>>;

/// At most this many pooled scenes: with the UI's two frames and the one a
/// compositor holds, three are alive at a time.
const POOL_LIMIT: usize = 2;

/// A frame's scene: built in place, shared once finished.
///
/// Dereferences to the [`Scene`]. Mutable access is only for building, when
/// no packet shares it; [`FrameScene::clear`] makes sure of that.
pub(crate) struct FrameScene {
    scene: Arc<Scene>,
    pool: ScenePool,
}

impl Default for FrameScene {
    fn default() -> Self {
        Self {
            scene: Arc::new(Scene::default()),
            pool: ScenePool::default(),
        }
    }
}

impl FrameScene {
    /// Start a new scene: in place when nobody else holds this one, else from
    /// the pool (or new).
    pub(crate) fn clear(&mut self) {
        match Arc::get_mut(&mut self.scene) {
            Some(scene) => scene.clear(),
            None => {
                let pooled = self.pool.lock().pop();
                crate::render_stats::count(if pooled.is_some() {
                    "scene: shared at clear, pooled scene reused"
                } else {
                    "scene: shared at clear, new scene allocated"
                });
                let mut scene = pooled.unwrap_or_default();
                match Arc::get_mut(&mut scene) {
                    Some(pooled) => pooled.clear(),
                    None => scene = Arc::default(),
                }
                self.scene = scene;
            }
        }
    }

    /// The finished scene, shared.
    pub(crate) fn share(&self) -> Arc<Scene> {
        self.scene.clone()
    }

    /// Where a scene shared out of this frame goes back to.
    pub(crate) fn pool(&self) -> ScenePool {
        self.pool.clone()
    }

    /// Share `other`'s pool: a window's two frames take turns being built,
    /// so a scene retired out of one is reused by the other.
    pub(crate) fn use_pool_of(&mut self, other: &FrameScene) {
        self.pool = other.pool.clone();
    }
}

impl std::ops::Deref for FrameScene {
    type Target = Scene;

    fn deref(&self) -> &Scene {
        &self.scene
    }
}

impl std::ops::DerefMut for FrameScene {
    fn deref_mut(&mut self) -> &mut Scene {
        Arc::get_mut(&mut self.scene)
            .expect("a frame's scene is only changed while it is built, when no packet shares it")
    }
}

/// Give a scene back: kept for reuse when this was the last holder.
pub(crate) fn retire_scene(mut scene: Arc<Scene>, pool: &ScenePool) {
    if Arc::get_mut(&mut scene).is_some() {
        let mut pool = pool.lock();
        if pool.len() < POOL_LIMIT {
            pool.push(scene);
        }
    }
}

/// One finished frame, from the UI to the compositor. Nothing in it is
/// copied: the scene is shared.
pub(crate) struct FramePacket {
    pub(crate) scene: Arc<Scene>,
    /// The scene's build epoch (its generation). Atlas pages retired before
    /// it are reclaimed when the packet is adopted (`WgpuAtlas::reclaim`).
    pub(crate) epoch: u64,
    /// The texture exports, each with its region as of this scene: an export
    /// copies the region out of the frame it was laid out in, not a newer one.
    pub(crate) exports: Vec<(TextureExport, Option<ExportRegion>)>,
    pub(crate) captures: Vec<FrameCaptureRequest>,
    /// Where the scene goes back to once drawn.
    pub(crate) pool: ScenePool,
}

impl FramePacket {
    pub(crate) fn new(
        scene: &FrameScene,
        exports: &[TextureExport],
        captures: Vec<FrameCaptureRequest>,
    ) -> Self {
        Self {
            epoch: scene.generation,
            scene: scene.share(),
            exports: exports
                .iter()
                .map(|export| (export.clone(), export.region_snapshot()))
                .collect(),
            captures,
            pool: scene.pool(),
        }
    }

    /// This packet replaces `older`, which was never drawn: captures asked of
    /// it are answered by this one; everything else in it is superseded.
    pub(crate) fn supersede(&mut self, older: FramePacket) {
        let FramePacket {
            scene,
            mut captures,
            pool,
            ..
        } = older;
        captures.append(&mut self.captures);
        self.captures = captures;
        retire_scene(scene, &pool);
    }

    /// Drop the packet, giving its scene back.
    pub(crate) fn retire(self) {
        retire_scene(self.scene, &self.pool);
    }
}

/// What a renderer asks of the window after drawing: layers to record again
/// and atlas pages it found destroyed under content drawn without a layer key.
#[derive(Default, Debug)]
pub(crate) struct RendererRequests {
    pub(crate) layers: Vec<LayerKey>,
    pub(crate) dead_pages: Vec<AtlasTextureId>,
}

impl RendererRequests {
    pub(crate) fn is_empty(&self) -> bool {
        self.layers.is_empty() && self.dead_pages.is_empty()
    }

    pub(crate) fn append(&mut self, mut other: RendererRequests) {
        self.layers.append(&mut other.layers);
        self.dead_pages.append(&mut other.dead_pages);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::Quad;
    use crate::{Bounds, ContentMask, ScaledPixels, point, size};
    use collections::FxHashSet;
    use futures::channel::oneshot;

    fn build(scene: &mut FrameScene, quads: usize) {
        let bounds = Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(ScaledPixels(8.), ScaledPixels(8.)),
        };
        for _ in 0..quads {
            scene.insert_primitive(Quad {
                bounds,
                content_mask: ContentMask { bounds },
                ..Quad::default()
            });
        }
        scene.finish();
    }

    /// A window's frame loop (build, swap, clear, present) against a
    /// compositor that holds the packet it drew last: three scenes take
    /// turns, none is allocated after the first rounds, and none is changed
    /// while a packet shares it (that would panic in `deref_mut`).
    #[test]
    fn scenes_rotate_through_the_pool_while_a_compositor_holds_one() {
        let mut rendered = FrameScene::default();
        let mut next = FrameScene::default();
        next.use_pool_of(&rendered);
        let mut held: Option<FramePacket> = None;
        let mut seen = FxHashSet::default();
        for frame in 0..16 {
            build(&mut next, 4 + frame);
            std::mem::swap(&mut rendered, &mut next);
            next.clear();
            let packet = FramePacket::new(&rendered, &[], Vec::new());
            seen.insert(Arc::as_ptr(&packet.scene) as usize);
            if let Some(previous) = held.replace(packet) {
                previous.retire();
            }
        }
        assert_eq!(seen.len(), 3, "scenes built: {}", seen.len());
    }

    /// Without a holder (the inline driver) the window builds in place: two
    /// scenes, no pool.
    #[test]
    fn without_a_holder_both_frames_build_in_place() {
        let mut rendered = FrameScene::default();
        let mut next = FrameScene::default();
        next.use_pool_of(&rendered);
        let mut seen = FxHashSet::default();
        for frame in 0..8 {
            build(&mut next, 1 + frame);
            std::mem::swap(&mut rendered, &mut next);
            next.clear();
            let packet = FramePacket::new(&rendered, &[], Vec::new());
            seen.insert(Arc::as_ptr(&packet.scene) as usize);
            packet.retire();
        }
        assert_eq!(seen.len(), 2);
        assert!(rendered.pool().lock().is_empty());
    }

    fn capture() -> (FrameCaptureRequest, oneshot::Receiver<crate::platform::ElementCapture>) {
        let (completion, receiver) = oneshot::channel();
        let request = FrameCaptureRequest {
            bounds: Bounds::default(),
            scale_factor: 1.,
            size: size(1, 1),
            completion,
        };
        (request, receiver)
    }

    /// A packet replaced before it was drawn hands its captures on, oldest
    /// first, and gives its scene back.
    #[test]
    fn a_superseded_packet_keeps_its_captures() {
        let mut first_scene = FrameScene::default();
        build(&mut first_scene, 1);
        let mut second_scene = FrameScene::default();
        second_scene.use_pool_of(&first_scene);
        build(&mut second_scene, 2);
        let (first_capture, _first) = capture();
        let (second_capture, _second) = capture();
        let older = FramePacket::new(&first_scene, &[], vec![first_capture]);
        let mut newer = FramePacket::new(&second_scene, &[], vec![second_capture]);
        let older_epoch = older.epoch;
        drop(first_scene);
        newer.supersede(older);
        assert_eq!(newer.captures.len(), 2);
        assert!(newer.epoch > older_epoch);
        assert_eq!(newer.pool.lock().len(), 1, "the superseded scene went back to the pool");
    }
}
