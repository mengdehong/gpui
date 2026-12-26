use super::*;
use crate::DevicePixels;

const MIN_BACKGROUND_PRIMITIVES: usize = 512;
const MAX_LAYER_PIXELS: i64 = 8_388_608;

pub(super) struct RasterLayers {
    identity: Rc<()>,
    background: Scene,
    pub(super) foreground: Scene,
}

impl Scene {
    #[expect(missing_docs)]
    pub fn raster_layers(&self, size: Size<DevicePixels>) -> Option<(&Rc<()>, &Scene, &Scene)> {
        let layers = self.raster.as_ref()?;
        let pixels = i64::from(size.width.0) * i64::from(size.height.0);
        (1..=MAX_LAYER_PIXELS).contains(&pixels).then_some((
            &layers.identity,
            &layers.background,
            &layers.foreground,
        ))
    }

    pub(super) fn prepare_raster_layers(&mut self) {
        if self.raster_checked {
            return;
        }
        self.raster_checked = true;
        if self.paint_operations.len() < MIN_BACKGROUND_PRIMITIVES
            || !self.animations.is_empty()
            || !self.native_views.is_empty()
        {
            return;
        }
        let mut regions = self
            .paint_operations
            .iter()
            .filter_map(|op| match op {
                PaintOperation::Region { orders, bounds, .. } => Some((orders, *bounds)),
                PaintOperation::Primitive(_)
                | PaintOperation::StartLayer(_)
                | PaintOperation::EndLayer => None,
            })
            .peekable();
        if self.video_operations.is_empty() && regions.peek().is_none() {
            return;
        }

        let mut background = Scene::default();
        let mut foreground = Scene::default();
        let mut area: Option<Bounds<ScaledPixels>> = None;
        let mut region_end = 0;
        let mut cached = 0;
        let mut distribute = |primitive: Primitive, order| {
            while let Some((orders, bounds)) = regions.next_if(|(range, _)| range.start <= order) {
                region_end = orders.end;
                let bounds = bounds.dilate(ScaledPixels(1.));
                area = Some(area.map_or(bounds, |old| old.join(&bounds)));
            }
            let video = match &primitive {
                Primitive::Surface(_) => true,
                Primitive::PolychromeSprite(sprite) => self.has_video_tile(sprite.tile),
                Primitive::Shadow(_)
                | Primitive::Quad(_)
                | Primitive::Path(_)
                | Primitive::Underline(_)
                | Primitive::MonochromeSprite(_)
                | Primitive::SubpixelSprite(_)
                | Primitive::NativeView(_) => false,
            };
            let bounds = primitive.clipped_bounds();
            if order < region_end || video || area.is_some_and(|old| old.intersects(&bounds)) {
                foreground.push_primitive(&primitive, order);
                if order >= region_end {
                    area = Some(area.map_or(bounds, |old| old.join(&bounds)));
                }
            } else {
                background.push_primitive(&primitive, order);
                cached += 1;
            }
        };
        macro_rules! distribute {
            ($items:ident, $range:ident) => {
                for item in &self.$items[$range] {
                    distribute(item.clone().into(), item.order);
                }
            };
        }
        for batch in self.batches() {
            match batch {
                PrimitiveBatch::Quads(range) => distribute!(quads, range),
                PrimitiveBatch::Shadows(range) => distribute!(shadows, range),
                PrimitiveBatch::Paths(range) => distribute!(paths, range),
                PrimitiveBatch::Underlines(range) => distribute!(underlines, range),
                PrimitiveBatch::MonochromeSprites { range, .. } => {
                    distribute!(monochrome_sprites, range)
                }
                PrimitiveBatch::SubpixelSprites { range, .. } => {
                    distribute!(subpixel_sprites, range)
                }
                PrimitiveBatch::PolychromeSprites { range, .. } => {
                    distribute!(polychrome_sprites, range)
                }
                PrimitiveBatch::Surfaces(range) => distribute!(surfaces, range),
                PrimitiveBatch::NativeViews(_) => return,
            }
        }
        if cached >= MIN_BACKGROUND_PRIMITIVES {
            foreground.video_geometry = self.video_geometry.as_ref().map(|_| Rc::new(()));
            self.raster = Some(Box::new(RasterLayers {
                identity: Rc::new(()),
                background,
                foreground,
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AtlasTextureKind, TileId, point, size};

    fn bounds(x: f32) -> Bounds<ScaledPixels> {
        Bounds::new(
            point(ScaledPixels(x), ScaledPixels(0.)),
            size(ScaledPixels(10.), ScaledPixels(10.)),
        )
    }

    fn quad(x: f32) -> Quad {
        Quad {
            bounds: bounds(x),
            content_mask: ContentMask { bounds: bounds(x) },
            ..Default::default()
        }
    }

    fn tile(index: u32) -> AtlasTile {
        AtlasTile {
            texture_id: AtlasTextureId {
                index,
                kind: AtlasTextureKind::Polychrome,
            },
            tile_id: TileId(0),
            padding: 0,
            bounds: Bounds::new(Point::default(), size(DevicePixels(10), DevicePixels(10))),
        }
    }

    #[test]
    fn video_replacement_survives_flat_layer_replay_without_baking_frames_into_the_cache() {
        let mut scene = Scene::default();
        for i in 0..MIN_BACKGROUND_PRIMITIVES {
            scene.insert_primitive(quad(i as f32));
        }
        scene.push_layer();
        scene.insert_video_sprite(PolychromeSprite {
            order: 0,
            pad: 0,
            tile: tile(1),
            grayscale: false.into(),
            opacity: 1.,
            bounds: bounds(0.),
            content_mask: ContentMask { bounds: bounds(0.) },
            corner_radii: Corners::default(),
        });
        scene.pop_layer();
        scene.insert_primitive(quad(4.));
        scene.insert_primitive(quad(13.));
        scene.insert_primitive(quad(40.));
        scene.finish();
        let mut replay = Scene::default();
        replay.insert_primitive(quad(100.));
        replay.replay(0..scene.len(), &scene);
        replay.finish();
        let viewport = size(DevicePixels(640), DevicePixels(360));
        let mut previous = None;
        for i in 1..=3 {
            assert!(replay.has_video_tile(tile(i)));
            replay.replace_video_tile(tile(i), tile(i + 1));
            assert!(!replay.has_video_tile(tile(i)));
            let (identity, base, foreground) = replay.raster_layers(viewport).unwrap();
            if let Some(old) = previous.replace(identity.clone()) {
                assert!(Rc::ptr_eq(identity, &old));
            }
            assert_eq!(base.quads.len(), MIN_BACKGROUND_PRIMITIVES + 2);
            assert!(base.polychrome_sprites.is_empty());
            assert_eq!(foreground.quads.len(), 2);
            assert_eq!(foreground.polychrome_sprites[0].tile, tile(i + 1));
        }
        assert!(
            replay
                .raster_layers(size(DevicePixels(7680), DevicePixels(4320)))
                .is_none()
        );
        replay.clear();
        assert!(replay.raster_layers(viewport).is_none());
    }

    #[test]
    fn replaying_a_partial_slice_preserves_flat_layer_video_operations() {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0.));
        let layer_start = scene.len();
        scene.push_layer();
        scene.insert_video_sprite(PolychromeSprite {
            order: 0,
            pad: 0,
            tile: tile(1),
            grayscale: false.into(),
            opacity: 1.,
            bounds: bounds(0.),
            content_mask: ContentMask { bounds: bounds(0.) },
            corner_radii: Corners::default(),
        });
        scene.pop_layer();
        let layer_end = scene.len();
        scene.insert_primitive(quad(20.));
        scene.insert_primitive(quad(40.));
        scene.finish();

        let mut replay = Scene::default();
        replay.insert_primitive(quad(100.));
        replay.replay(layer_start..layer_end, &scene);
        replay.finish();

        assert!(replay.has_video_tile(tile(1)));
        replay.replace_video_tile(tile(1), tile(2));
        assert!(!replay.has_video_tile(tile(1)));
        assert!(replay.has_video_tile(tile(2)));

        let mut second = Scene::default();
        second.replay(0..replay.len(), &replay);
        second.finish();
        assert!(second.has_video_tile(tile(2)));
    }

    #[test]
    fn replay_mapped_tracks_inline_expanded_regions_inside_a_layer() {
        let mut scene = Scene::default();
        let region_op = scene.len();
        assert!(scene.insert_region(Rc::new(Scene::default()), bounds(0.)));
        let trailing_start = scene.len();
        scene.insert_primitive(quad(10.));
        let trailing_end = scene.len();
        scene.finish();

        let mut replay = Scene::default();
        replay.push_layer();
        let start = replay.len();
        let map = replay.replay_mapped(0..scene.len(), &scene);
        replay.pop_layer();
        replay.finish();

        assert!(map.was_expanded(region_op));
        let mapped_start = map.map(trailing_start, 0, start);
        let mapped_end = map.map(trailing_end, 0, start);
        assert_eq!(mapped_start, start);
        assert_eq!(mapped_end, start + 1);
        assert!(mapped_end <= replay.len());
    }

    #[test]
    fn small_scenes_do_not_allocate_a_background() {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0.));
        let index = scene.len();
        assert!(scene.insert_region(Rc::new(Scene::default()), bounds(0.)));
        scene.finish();
        let mut update = Scene::default();
        update.insert_primitive(quad(0.));
        assert!(scene.replace_region(index, &mut update));
        assert!(scene.raster.is_none());
        assert_eq!(scene.quads.len(), 2);
    }
}
