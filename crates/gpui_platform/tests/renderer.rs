//! Rendering behavior that every platform's renderer must share.
//!
//! These tests draw scenes with [`gpui_platform::current_headless_renderer`]: Metal on macOS,
//! Direct3D 11 on Windows and wgpu on Linux, and read back the pixels.

use anyhow::{Context as _, Result};
use gpui::{
    BorderStyle, Bounds, ColorSpace, ContentMask, Corners, DevicePixels, Edges, Hsla,
    PlatformHeadlessRenderer, Point, Quad, Scene, Size, linear_color_stop, linear_gradient,
};

/// Channels may differ by this much from the expected value, so the assertions hold across
/// drivers and gradient dithering without pinning exact rasterizer output.
const TOLERANCE: u8 = 3;

fn headless_renderer() -> Result<Box<dyn PlatformHeadlessRenderer>> {
    gpui_platform::current_headless_renderer()?.context("this platform has no headless renderer")
}

/// Draws a horizontal gradient from `from` to `to` and returns the pixel halfway along it.
fn gradient_midpoint(
    renderer: &mut dyn PlatformHeadlessRenderer,
    from: Hsla,
    to: Hsla,
    color_space: ColorSpace,
) -> Result<[u8; 4]> {
    // An odd width puts the middle pixel's center exactly halfway along the gradient.
    let (width, height) = (65, 4);
    let bounds = Bounds {
        origin: Point::default(),
        size: Size {
            width: (width as f32).into(),
            height: (height as f32).into(),
        },
    };
    let mut scene = Scene::default();
    scene.insert_primitive(Quad {
        order: 0,
        border_style: BorderStyle::Solid,
        bounds,
        content_mask: ContentMask { bounds },
        background: linear_gradient(90., linear_color_stop(from, 0.), linear_color_stop(to, 1.))
            .color_space(color_space),
        border_color: from,
        corner_radii: Corners::default(),
        border_widths: Edges::default(),
    });
    scene.finish();
    let size = Size {
        width: DevicePixels(width),
        height: DevicePixels(height),
    };
    let image = renderer.render_scene_to_image(&scene, size)?;
    Ok(image.get_pixel(width as u32 / 2, height as u32 / 2).0)
}

#[track_caller]
fn assert_color(actual: [u8; 4], expected: [u8; 4]) {
    assert!(
        actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.abs_diff(expected) <= TOLERANCE),
        "pixel was {actual:?}, expected {expected:?}"
    );
}

#[test]
fn gradients_interpolate_in_their_color_space() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let renderer = renderer.as_mut();

    // Halfway between red and blue, as CSS `color-mix()` gives it in each space.
    let (red, blue) = (gpui::red(), gpui::blue());
    let midpoint = gradient_midpoint(renderer, red, blue, ColorSpace::Srgb)?;
    assert_color(midpoint, [128, 0, 128, 255]);
    let midpoint = gradient_midpoint(renderer, red, blue, ColorSpace::Oklab)?;
    assert_color(midpoint, [140, 83, 162, 255]);

    // Red and blue have only 0 and 1 channels, which every transfer function leaves alone.
    // Mid-tone stops check that the stops are read in the right space: mixing them as linear
    // values gives 118 in sRGB and 117 in Oklab.
    let dark: Hsla = gpui::rgb(0x404040).into();
    let light: Hsla = gpui::rgb(0xc0c0c0).into();
    let midpoint = gradient_midpoint(renderer, dark, light, ColorSpace::Srgb)?;
    assert_color(midpoint, [128, 128, 128, 255]);
    let midpoint = gradient_midpoint(renderer, dark, light, ColorSpace::Oklab)?;
    assert_color(midpoint, [125, 125, 125, 255]);
    Ok(())
}

#[cfg(feature = "test-support")]
#[test]
fn retained_layers_match_full_frames_during_motion_and_resize() -> Result<()> {
    use gpui::{
        Context, IntoElement, Render, Styled, TestAppContext, TestDispatcher, Window, canvas, fill,
        point, px, rgb, rgba, size,
    };
    use std::rc::Rc;

    struct Player(Option<usize>);

    impl Render for Player {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let player = cx.weak_entity();
            canvas(
                |_, _, _| (),
                move |_, _, window, cx| {
                    let rect = |x: usize, y: usize, width: usize, height: usize| {
                        Bounds::new(
                            point(px(x as f32), px(y as f32)),
                            size(px(width as f32), px(height as f32)),
                        )
                    };
                    for i in 0..300 {
                        let (x, y) = (i % 20 * 6, i / 20 * 6);
                        window.paint_quad(fill(rect(x, y, 6, 6), rgb(0x205581 + i as u32)));
                        window.paint_quad(fill(rect(x + 1, y + 1, 4, 4), rgba(0xffffff77)));
                    }
                    window.paint_region(rect(0, 0, 94, 24), cx, move |window, cx| {
                        if let Some(player) = player.upgrade()
                            && let Some(x) = player.read(cx).0
                        {
                            window.paint_quad(fill(rect(x, 4, 22, 12), rgba(0xff0088bb)));
                        }
                        false
                    });
                    window.paint_quad(fill(rect(52, 10, 12, 19), rgba(0x00ff0088)));
                    window.paint_quad(fill(rect(70, 58, 10, 10), rgb(0xff66ae)));
                },
            )
            .size_full()
        }
    }

    let mut renderer = headless_renderer()?;
    let mut reference = headless_renderer()?;
    let mut app = TestAppContext::build(TestDispatcher::new(0), None);
    let (player, cx) = app.add_window_view(|_, _| Player(Some(0)));
    let mut previous = None;
    for (x, width) in [
        (Some(6), 120),
        (Some(46), 120),
        (Some(88), 120),
        (None, 120),
        (Some(8), 105),
    ] {
        cx.update(|window, cx| {
            player.update(cx, |p, _| p.0 = x);
            assert!(window.repaint_region(player.entity_id()));
        });
        cx.update(|window, _| -> Result<()> {
            let scene = window.rendered_scene();
            let size = size(DevicePixels(width), DevicePixels(90));
            let (key, base, foreground) =
                scene.raster_layers(size).context("missing raster layers")?;
            if let Some(old) = previous.replace(key.clone()) {
                assert!(Rc::ptr_eq(key, &old));
            }
            assert_eq!(base.quads.len(), 601);
            assert_eq!(foreground.quads.len(), 1 + usize::from(x.is_some()));
            let mut full = Scene::default();
            full.quads.clone_from(&scene.quads);
            let expected = reference.render_scene_to_image(&full, size)?;
            let actual = renderer.render_scene_to_image(scene, size)?;
            assert!(actual == expected, "cached output diverged at {x:?}");
            Ok(())
        })?;
    }
    Ok(())
}
