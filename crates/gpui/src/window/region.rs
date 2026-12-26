use super::*;

type Paint = dyn Fn(&mut Window, &mut App) -> bool;

#[derive(Clone)]
pub(super) struct PaintRegion {
    view: EntityId,
    operation: usize,
    mask: ContentMask<Pixels>,
    opacity: f32,
    rem: Pixels,
    text_styles: Vec<TextStyleRefinement>,
    scope: RenderScope,
    paint: Rc<Paint>,
    scheduled: Rc<Cell<bool>>,
    accessed: FxHashSet<EntityId>,
    images: Vec<RenderImageParams>,
}

impl PaintRegion {
    fn animate(&self, window: &Window) {
        if self.scheduled.replace(true) {
            return;
        }
        let scheduled = Rc::downgrade(&self.scheduled);
        let view = self.view;
        window.schedule_next_frame(
            move |window, _| {
                if let Some(scheduled) = scheduled.upgrade() {
                    scheduled.set(false);
                    window.repaint_region(view);
                }
            },
            true,
        );
    }

    fn repaint(&mut self, window: &mut Window, cx: &mut App) -> bool {
        mem::swap(&mut window.text_style_stack, &mut self.text_styles);
        let animate = self.scope.clone().enter(window, cx, |window, cx| {
            window.with_rendered_view(self.view, |window| {
                window.with_rem_size(Some(self.rem), |window| {
                    window.with_element_opacity(Some(self.opacity), |window| {
                        window.with_content_mask(Some(self.mask), |window| (self.paint)(window, cx))
                    })
                })
            })
        });
        mem::swap(&mut window.text_style_stack, &mut self.text_styles);
        animate
    }
}

impl Window {
    #[expect(missing_docs)]
    pub fn paint_region(
        &mut self,
        bounds: Bounds<Pixels>,
        cx: &mut App,
        paint: impl Fn(&mut Window, &mut App) -> bool + 'static,
    ) {
        self.invalidator.debug_assert_paint();
        let mask = self.content_mask().intersect(&ContentMask { bounds });
        if mask.bounds.is_empty() {
            return;
        }
        if self.painting_region
            || !self.next_frame.scene.can_isolate()
            || self.is_inspector_picking(cx)
        {
            if self.with_content_mask(Some(mask), |window| paint(window, cx)) {
                self.request_animation_frame_while_inactive();
            }
            return;
        }
        self.painting_region = true;
        let start = self.paint_index();
        let mut scene = mem::take(&mut self.next_frame.scene);
        let operation = scene.len();
        let first_image = self.next_frame.painted_images.len();
        let (animate, accessed) = cx.detect_accessed_entities(|cx| {
            self.with_content_mask(Some(mask), |window| paint(window, cx))
        });
        self.painting_region = false;
        mem::swap(&mut self.next_frame.scene, &mut scene);
        if self.region_changed_input(&start) {
            self.next_frame.scene.replay(0..scene.len(), &scene);
            if animate {
                self.request_animation_frame_while_inactive();
            }
            return;
        }
        scene.finish();
        if !self
            .next_frame
            .scene
            .insert_region(Rc::new(scene), mask.bounds.scale(self.scale_factor()))
        {
            if animate {
                self.request_animation_frame_while_inactive();
            }
            return;
        }
        let region = PaintRegion {
            view: self.current_view(),
            operation,
            mask,
            opacity: self.element_opacity(),
            rem: self.rem_size(),
            text_styles: self.text_style_stack.clone(),
            scope: self.render_scope.clone(),
            paint: Rc::new(paint),
            scheduled: Rc::default(),
            accessed,
            images: self.next_frame.painted_images[first_image..].to_vec(),
        };
        if animate {
            region.animate(self);
        }
        self.next_frame.regions.push(region);
    }

    #[expect(missing_docs)]
    pub fn repaint_region(&mut self, view: EntityId) -> bool {
        if !self.invalidator.not_drawing()
            || !self
                .rendered_frame
                .regions
                .iter()
                .any(|region| region.view == view)
        {
            return false;
        }
        if self.dirty_regions.insert(view) {
            self.invalidator.set_dirty(
                true,
                #[cfg(feature = "profiler")]
                || self.window_profiler.now(),
            );
        }
        true
    }

    fn region_changed_input(&self, start: &PaintIndex) -> bool {
        let frame = &self.next_frame;
        frame.mouse_listeners.len() != start.mouse_listeners_index
            || frame.input_handlers.len() != start.input_handlers_index
            || frame.cursor_styles.len() != start.cursor_styles_index
            || frame.accessed_element_states.len() != start.accessed_element_states_index
            || frame.tab_stops.paint_index() != start.tab_handle_index
    }

    pub(super) fn reuse_regions(
        &mut self,
        range: &Range<PaintIndex>,
        start_scene_index: usize,
        map: &crate::ReplayMap,
    ) -> SmallVec<[usize; 0]> {
        let mut dropped = SmallVec::new();
        for (offset, region) in self.rendered_frame.regions
            [range.start.regions_index..range.end.regions_index]
            .iter()
            .enumerate()
        {
            if map.was_expanded(region.operation) {
                dropped.push(range.start.regions_index + offset);
                continue;
            }
            let mut region = region.clone();
            region.operation =
                map.map(region.operation, range.start.scene_index, start_scene_index);
            self.next_frame.regions.push(region);
        }
        dropped
    }

    pub(super) fn draw_regions(&mut self, cx: &mut App) -> bool {
        if self.dirty_regions.is_empty()
            || self.refreshing
            // Eviction can invalidate tiles outside the dirty regions.
            || self.glyph_cache.needs_outline_trim()
            || cx.mode.skip_drawing()
            || self.scale_factor != self.last_atlas_scale_factor
            || self.is_inspector_picking(cx)
        {
            return false;
        }
        #[cfg(feature = "profiler")]
        if self.debug_frame_overlay.mode() != DebugFrameOverlayMode::Hidden {
            return false;
        }
        if self.sprite_atlas.take_glyphs_invalidated() {
            self.glyph_cache.clear();
            self.refreshing = true;
            return false;
        }
        self.invalidator.set_phase(DrawPhase::Paint);
        let mut regions = mem::take(&mut self.rendered_frame.regions);
        let mut text = self
            .region_text
            .take()
            .unwrap_or_else(|| Rc::new(WindowTextSystem::new(cx.text_system().clone())));
        mem::swap(&mut self.text_system, &mut text);
        let mut success = true;
        self.painting_region = true;
        let start = self.paint_index();
        for region in &mut regions {
            if !self.dirty_regions.contains(&region.view) {
                continue;
            }
            let (animate, accessed) = cx.detect_accessed_entities(|cx| region.repaint(self, cx));
            if self.region_changed_input(&start)
                || accessed != region.accessed
                || self.next_frame.painted_images != region.images
                || !self
                    .rendered_frame
                    .scene
                    .replace_region(region.operation, &mut self.next_frame.scene)
            {
                success = false;
                break;
            }
            self.next_frame.scene.clear();
            self.next_frame.painted_images.clear();
            if animate {
                region.animate(self);
            }
        }
        self.painting_region = false;
        self.text_system.finish_frame();
        mem::swap(&mut self.text_system, &mut text);
        self.region_text = Some(text);
        self.rendered_frame.regions = regions;
        self.next_frame.clear();
        self.invalidator.set_phase(DrawPhase::None);
        success
    }
}
