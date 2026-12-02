//! 2D software rasterizer and PNG export for `pbrowser`.

pub mod background;
pub mod border_image;
pub mod filters;
pub mod framebuffer;
pub mod png_export;
pub mod rasterizer;
pub mod svg;
pub mod text;

pub use background::{paint_background_image, rasterize_linear_gradient, rasterize_radial_gradient};
pub use framebuffer::{ClipRect, Framebuffer, StrokeStyle, blend_over, pack_rgb};
pub use png_export::save_png;
pub use rasterizer::{
    CmdStats, ImageMap, PaintImage, PaintOptions, PaintProfile, ScaledImageCache, SlowCmdSample,
    fixed_layer_bounds, fixed_repaint_regions, paint_display_list, set_chunk_skipping, paint_display_list_cached,
    paint_display_list_profiled,
};
pub use svg::rasterize_svg;
pub use text::GlyphCache;

#[cfg(test)]
mod tests {
    use super::*;
    use layout::{DrawCmd, FontId, FontSet, LayoutArena};

    #[test]
    fn fill_rect_opaque_and_clipped() {
        let mut fb = Framebuffer::new(16, 16, [255, 255, 255, 255]);
        let clip = ClipRect::new(4, 4, 12, 12);
        fb.fill_rect(0.0, 0.0, 16.0, 16.0, [255, 0, 0, 255], clip);

        assert_eq!(fb.pixels[0], pack_rgb(255, 255, 255));
        assert_eq!(fb.pixels[4 * 16 + 4], pack_rgb(255, 0, 0));
        assert_eq!(fb.pixels[11 * 16 + 11], pack_rgb(255, 0, 0));
        assert_eq!(fb.pixels[12 * 16 + 12], pack_rgb(255, 255, 255));
    }

    #[test]
    fn alpha_blend_half_red_over_white() {
        let mut fb = Framebuffer::new(4, 4, [255, 255, 255, 255]);
        let clip = fb.full_clip();
        fb.fill_rect(0.0, 0.0, 4.0, 4.0, [255, 0, 0, 128], clip);
        let px = fb.pixels[0];
        let r = ((px >> 16) & 0xFF) as u8;
        let g = ((px >> 8) & 0xFF) as u8;
        let b = (px & 0xFF) as u8;
        assert_eq!(r, 255);
        assert!((126..=129).contains(&g), "g={g}");
        assert!((126..=129).contains(&b), "b={b}");
    }

    #[test]
    fn border_draws_four_sides() {
        let mut fb = Framebuffer::new(10, 10, [255, 255, 255, 255]);
        let clip = fb.full_clip();
        fb.draw_border(
            1.0,
            1.0,
            8.0,
            8.0,
            [1.0, 1.0, 1.0, 1.0],
            [[0, 0, 0, 255]; 4],
            [StrokeStyle::Solid; 4],
            clip,
        );
        assert_eq!(fb.pixels[1 * 10 + 5], pack_rgb(0, 0, 0));
        assert_eq!(fb.pixels[8 * 10 + 5], pack_rgb(0, 0, 0));
        assert_eq!(fb.pixels[5 * 10 + 1], pack_rgb(0, 0, 0));
        assert_eq!(fb.pixels[5 * 10 + 8], pack_rgb(0, 0, 0));
        assert_eq!(fb.pixels[5 * 10 + 5], pack_rgb(255, 255, 255));
    }

    #[test]
    fn blit_rgba_1to1_and_scaled() {
        let mut fb = Framebuffer::new(8, 8, [0, 0, 0, 255]);
        let clip = fb.full_clip();
        let src = vec![
            255, 0, 0, 255, 0, 255, 0, 255, //
            0, 0, 255, 255, 255, 255, 0, 255,
        ];
        fb.blit_rgba(1.0, 1.0, 2.0, 2.0, 2, 2, &src, clip);
        assert_eq!(fb.pixels[1 * 8 + 1], pack_rgb(255, 0, 0));
        assert_eq!(fb.pixels[1 * 8 + 2], pack_rgb(0, 255, 0));
        assert_eq!(fb.pixels[2 * 8 + 1], pack_rgb(0, 0, 255));
        assert_eq!(fb.pixels[2 * 8 + 2], pack_rgb(255, 255, 0));

        fb.blit_rgba(4.0, 4.0, 4.0, 4.0, 2, 2, &src, clip);
        assert_ne!(fb.pixels[4 * 8 + 4], pack_rgb(0, 0, 0));
    }

    #[test]
    fn display_list_scroll_clip_and_text() {
        let mut layout = LayoutArena::new(4, 120.0, 60.0);
        let red = css::Color::rgb(220, 30, 30);
        let black = css::Color::BLACK;
        layout.display_list.push(DrawCmd::PushClip {
            rect: [0.0, 20.0, 120.0, 40.0],
        });
        layout.display_list.push(DrawCmd::FillRect {
            rect: [10.0, 30.0, 30.0, 20.0],
            color: red,
            border_radius: [0; 4],
        });
        layout.display_list.push(DrawCmd::DrawText {
            x: 50.0,
            y: 25.0,
            baseline: 42.0,
            text: "Hello".to_string(),
            font_id: FontId::SansRegular,
            font_size: 16.0,
            color: black,
            width: f32::INFINITY,
            letter_spacing: 0.0,
        });
        layout.display_list.push(DrawCmd::PopClip);

        let mut fb = Framebuffer::new(120, 60, [255, 255, 255, 255]);
        let mut cache = GlyphCache::new();
        let fonts = FontSet::global();
        let images = ImageMap::new();

        paint_display_list(
            &mut fb,
            &layout,
            fonts,
            &images,
            &mut cache,
            PaintOptions {
                scroll_y: 10.0,
                ..PaintOptions::default()
            },
        );

        // Rect at y=30 with scroll_y=10 lands at y=20..40.
        assert_eq!(fb.pixels[25 * 120 + 15], pack_rgb(220, 30, 30));
        // Glyph cache populated if system DejaVu font loaded.
        if fonts.has_loaded_fonts() {
            assert!(!cache.is_empty());
        }
    }

    #[test]
    fn png_export_writes_valid_signature() {
        let fb = Framebuffer::new(8, 8, [10, 20, 30, 255]);
        let path = std::env::temp_dir().join("pbrowser_paint_test.png");
        save_png(&fb, &path).expect("save_png");
        let bytes = std::fs::read(&path).expect("read png");
        assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rounded_rect_fill_and_border_clip_corners() {
        let mut layout = LayoutArena::new(2, 40.0, 40.0);
        layout.display_list.push(DrawCmd::FillRect {
            rect: [4.0, 4.0, 32.0, 32.0],
            color: css::Color::rgb(20, 120, 220),
            border_radius: [10; 4],
        });
        layout.display_list.push(DrawCmd::BorderRect {
            rect: [4.0, 4.0, 32.0, 32.0],
            widths: [2.0, 2.0, 2.0, 2.0],
            styles: [css::BorderStyle::Solid; 4],
            color: css::Color::rgb(0, 0, 0),
            border_radius: [10; 4],
        });

        let mut fb = Framebuffer::new(40, 40, [255, 255, 255, 255]);
        let mut cache = GlyphCache::new();
        let fonts = FontSet::global();
        let images = ImageMap::new();
        paint_display_list(
            &mut fb,
            &layout,
            fonts,
            &images,
            &mut cache,
            PaintOptions::default(),
        );

        let white = pack_rgb(255, 255, 255);
        let fill = pack_rgb(20, 120, 220);
        let border = pack_rgb(0, 0, 0);

        // Outer corner pixel (4, 4) is outside the 10px radius arc -> stays white.
        assert_eq!(fb.pixels[4 * 40 + 4], white, "top-left corner should be clipped");
        assert_eq!(fb.pixels[4 * 40 + 35], white, "top-right corner should be clipped");
        assert_eq!(fb.pixels[35 * 40 + 4], white, "bottom-left corner should be clipped");
        assert_eq!(fb.pixels[35 * 40 + 35], white, "bottom-right corner should be clipped");

        // Center of box is solid fill color.
        assert_eq!(fb.pixels[20 * 40 + 20], fill, "center should be filled");
        // Straight top border midpoint is solid border color.
        assert_eq!(fb.pixels[4 * 40 + 20], border, "top edge should have border");
        // Straight bottom border midpoint is solid border color.
        assert_eq!(fb.pixels[35 * 40 + 20], border, "bottom edge should have border");
    }

    #[test]
    fn scroll_vertical_shifts_up_and_down() {
        let mut fb = Framebuffer::new(8, 8, [0, 0, 0, 255]);
        let full = fb.full_clip();
        for y in 0..8 {
            fb.fill_rect(0.0, y as f32, 8.0, 1.0, [y as u8 * 20, 0, 0, 255], full);
        }
        fb.scroll_vertical(full, 2);
        assert_eq!(fb.pixels[0], pack_rgb(40, 0, 0));
        assert_eq!(fb.pixels[5 * 8], pack_rgb(140, 0, 0));

        fb.scroll_vertical(full, -2);
        assert_eq!(fb.pixels[2 * 8], pack_rgb(40, 0, 0));
    }

    #[test]
    fn scaled_image_cache_renders_consistently_across_scrolls() {
        let mut layout = LayoutArena::new(4, 100.0, 200.0);
        layout.display_list.push(DrawCmd::DrawImage {
            rect: [10.0, 20.0, 20.0, 20.0],
            src: "img".to_string(),
            alt: String::new(),
            node_id: Default::default(),
        });
        let mut images = ImageMap::new();
        let mut rgba = vec![0u8; 40 * 40 * 4];
        for px in rgba.chunks_exact_mut(4) {
            px[0] = 10;
            px[1] = 120;
            px[2] = 220;
            px[3] = 255;
        }
        images.insert(
            "img".to_string(),
            PaintImage {
                width: 40,
                height: 40,
                rgba,
                svg_source: None,
            },
        );

        let mut fb_cached = Framebuffer::new(100, 100, [255, 255, 255, 255]);
        let mut glyph_cache = GlyphCache::new();
        let mut scaled_cache = ScaledImageCache::new();
        let fonts = FontSet::global();

        paint_display_list_cached(
            &mut fb_cached,
            &layout,
            fonts,
            &images,
            &mut glyph_cache,
            &mut scaled_cache,
            PaintOptions {
                scroll_y: 5.37,
                ..Default::default()
            },
        );
        assert_eq!(fb_cached.pixels[20 * 100 + 20], pack_rgb(10, 120, 220));
        assert_eq!(fb_cached.pixels[5 * 100 + 5], pack_rgb(255, 255, 255));
    }
}
