use super::shape::rectangle;
use super::text::shape_lines;
use super::*;
use cosmic_text::Weight;
use serde_json::json;
use std::time::Duration;

fn card_count(ink: &Ink) -> usize {
    ink.drawing
        .items
        .iter()
        .filter(|item| matches!(item.mark, Mark::Card(_)))
        .count()
}

fn outline() -> Value {
    json!({"type":"computer.ink","tool":"pen","color":"cyan","size":6,
            "points":["156,288","464,288","464,436","156,436","156,288"]})
}

fn pixels(ink: &Ink) -> Result<Vec<u32>> {
    let mut pixmap = Pixmap::new(ink.canvas.width as u32, ink.canvas.height as u32)
        .context("Failed to allocate test pixmap")?;
    ink.paint(&mut pixmap)?;
    Ok(pixmap
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&[r, g, b, a]| u32::from_be_bytes([a, r, g, b]))
        .collect())
}

#[test]
fn views_paint_their_part_of_the_video_and_status_only_where_asked() -> Result<()> {
    let mut ink = Ink::new(640, 480);
    ink.apply(&outline())?;
    ink.set_status("Working".into(), Tone::Info);
    let paint = |view: View| -> Result<Pixmap> {
        let mut pixmap = Pixmap::new(640, 240).context("pixmap")?;
        ink.paint_view(&mut pixmap, Some(view))?;
        Ok(pixmap)
    };
    let top = View {
        x: 0.0,
        y: 0.0,
        width: 640.0,
        height: 240.0,
        status: false,
    };
    assert!(empty(&paint(top)?));
    assert!(!empty(&paint(View {
        status: true,
        ..top
    })?));

    let mut full = Pixmap::new(640, 480).context("pixmap")?;
    ink.paint(&mut full)?;
    let bottom = paint(View { y: 240.0, ..top })?;
    assert_eq!(bottom.data(), &full.data()[640 * 240 * 4..]);
    Ok(())
}

#[test]
fn ink_coordinates_are_relative_per_tool_and_validate_before_drawing() -> Result<()> {
    assert_eq!(point(&json!("+20,-5"), Some((10.0, 12.0)))?, (30.0, 7.0));
    assert_eq!(
        point(
            &json!({"x":{"absolute":1},"y":{"relative":2}}),
            Some((3.0, 4.0))
        )?,
        (1.0, 6.0)
    );
    let mut ink = Ink::new(640, 480);
    for invalid in [
        json!([]),
        json!(["+1,+2"]),
        json!(["nan,0"]),
        json!(["3,4", "bad"]),
    ] {
        let mut cmd = outline();
        cmd["points"] = invalid;
        assert!(ink.apply(&cmd).is_err());
        assert!(ink.drawing.items.is_empty() && ink.drawing.base_raster.is_none());
    }
    ink.apply(&outline())?;
    let mut cmd = json!({"type":"computer.ink","tool":"pen2","points":["+5,+2"]});
    assert!(ink.apply(&cmd).is_err());
    cmd["tool"] = json!("pen");
    ink.apply(&cmd)?;
    assert_eq!(ink.drawing.positions[&Tool::Pen], (161.0, 290.0));
    Ok(())
}

#[test]
fn attached_label_leaves_the_top_stroke_intact() -> Result<()> {
    for (width, height, y, box_height, above) in [
        (360, 240, 120, 80, true),
        (360, 240, 40, 80, false),
        (1280, 720, 40, 650, true),
        (1280, 720, 30, 650, false),
        (360, 240, 22, 200, true),
    ] {
        let mut ink = Ink::new(width, height);
        let mut shape =
            json!({"type":"box","drawing_id":"box","origin":[54,y],"size":[200,box_height]});
        ink.apply(&shape)?;
        let plain = pixels(&ink)?;
        shape["label"] = json!("Skydive");
        ink.apply(&shape)?;
        let labeled = pixels(&ink)?;
        assert_ne!(labeled, plain);
        let protected = if above {
            (y - 3) * width as usize..plain.len()
        } else {
            0..(y + box_height + 3) * width as usize
        };
        assert!(
            labeled[protected.clone()] == plain[protected],
            "y={y}, height={box_height}"
        );
    }
    Ok(())
}

#[test]
fn attached_label_stays_inside_a_nearly_full_height_box() -> Result<()> {
    for (width, height) in [(1100, 688), (48, 688), (200, 32)] {
        let mut ink = Ink::new(1280, height as u32 + 32);
        let mut shape =
            json!({"type":"box","drawing_id":"box","origin":[54,16],"size":[width,height]});
        ink.apply(&shape)?;
        let plain = pixels(&ink)?;
        shape["label"] = json!("Skydive");
        ink.apply(&shape)?;
        let labeled = pixels(&ink)?;
        let mut visible = false;
        for (i, (before, after)) in plain.iter().zip(&labeled).enumerate() {
            if before != after {
                let (x, y) = (i % 1280, i / 1280);
                assert!(
                    (56..54 + width - 2).contains(&x) && (18..16 + height - 2).contains(&y),
                    "{width}×{height} label outside the box interior at ({x}, {y})"
                );
                visible |= x < 128 && y < 64 && after & 0xff > 150;
            }
        }
        assert!(visible, "{width}×{height} missing label text at top left");
    }
    Ok(())
}

#[test]
fn attached_label_handles_extreme_and_offscreen_boxes() -> Result<()> {
    for (cw, ch, shape) in [
        (
            200,
            120,
            json!({"type":"box","origin":[-50,-50],"size":[40,40],"label":"Offscreen"}),
        ),
        (
            200,
            120,
            json!({"type":"box","origin":[10,10],"size":[180,100],"stroke_width":512,"label":"Thick"}),
        ),
        (
            24,
            24,
            json!({"type":"box","origin":[2,2],"size":[20,20],"label":"Tiny"}),
        ),
    ] {
        let mut ink = Ink::new(cw, ch);
        ink.apply(&shape)?;
        let frame = pixels(&ink)?;
        assert!(frame.iter().any(|&p| p != 0));
    }
    Ok(())
}

#[test]
fn label_preserves_box_edge_and_eraser_only_clears_ink() -> Result<()> {
    let mut ink = Ink::new(640, 480);
    ink.apply(&outline())?;
    let before = pixels(&ink)?;
    for (x, y) in [(156, 350), (464, 350), (300, 288), (300, 436)] {
        assert_ne!(before[y * 640 + x], 0);
    }
    ink.apply(&json!({"type":"computer.ink","tool":"text1","size":48,"points":["165,441"],"text":"TOTAL"}))?;
    let after = pixels(&ink)?;
    assert_eq!(&before[434 * 640..439 * 640], &after[434 * 640..439 * 640]);
    assert_ne!(before, after);
    ink.apply(
        &json!({"type":"computer.ink","tool":"eraser","size":500,"points":["130,330","490,330"]}),
    )?;
    assert!(pixels(&ink)?.iter().all(|&p| p == 0));
    ink.apply(&outline())?;
    ink.apply(&json!({"type":"annotations.clear"}))?;
    assert!(
        ink.drawing.items.is_empty()
            && ink.drawing.base_raster.is_none()
            && ink.drawing.positions.is_empty()
    );
    Ok(())
}

#[test]
fn label_has_rounded_contrast_background_and_fading_shadow() -> Result<()> {
    for color in ["white", "black"] {
        let mut ink = Ink::new(360, 140);
        ink.apply(&json!({"type":"annotations.label","size":28,"x":45,"y":12,"text":"Skydive","color":color}))?;
        let frame = pixels(&ink)?;
        let pixel = |x: usize, y: usize| frame[y * 360 + x];
        assert_eq!(pixel(24, 12), 0);
        let fill = pixel(65, 16);
        let border = pixel(65, 12);
        assert!((210..245).contains(&(fill >> 24)));
        if color == "white" {
            assert_eq!(fill & 0xffffff, 0);
            assert!(border & 255 > 30);
        } else {
            assert!(fill & 255 > 230);
            assert!(border & 255 < fill & 255);
        }
        // 39 px line plus 9 px above and below, then a 4 px shadow.
        assert!(pixel(65, 68) >> 24 > 210);
        assert!(pixel(65, 69) > pixel(65, 72));
        assert_ne!(pixel(65, 72), 0);
        assert_eq!(pixel(65, 73), 0);
    }
    Ok(())
}

#[test]
fn pen_above_a_reply_is_visible_and_separates_the_next_reply() -> Result<()> {
    let mut ink = Ink::new(480, 240);
    let reply = |y| json!({"type":"text1","points":[[96,y]],"text":"hello"});
    ink.apply(&reply(40))?;
    ink.apply(&json!({"type":"pen","points":[[110,60],[110,105]],"color":"red","size":10}))?;
    let red = |frame: &[u32], y: usize| (frame[y * 480 + 110] >> 16) & 255;
    assert!(red(&pixels(&ink)?, 60) > 200);
    ink.apply(&reply(82))?;
    let frame = pixels(&ink)?;
    assert!(red(&frame, 60) > 200);
    assert!(red(&frame, 100) < 100);
    assert!(ink.drawing.base_raster.is_none());
    Ok(())
}

#[test]
fn pen_and_reply_history_bounds_memory_and_preserves_z_order() -> Result<()> {
    let mut ink = Ink::new(1280, 720);
    let pen = json!({"type":"pen","points":[[110,30],[110,160]],"color":"red","size":10});
    let mut frame = Pixmap::new(1280, 720).unwrap();
    for i in 0..80 {
        ink.apply(&pen)?;
        let y = if i % 2 == 0 { 40 } else { 100 };
        ink.apply(&json!({"type":"text1","points":[[96,y]],"text":"hello"}))?;
        assert!(
            ink.drawing.items.len() <= MAX_VECTOR_ITEMS,
            "pair {i}: {} items",
            ink.drawing.items.len()
        );
        frame.fill(SkiaColor::TRANSPARENT);
        ink.paint(&mut frame)?;
        assert!(frame.pixel(110, y + 20).unwrap().red() < 100);
        if i > 0 {
            assert!(frame.pixel(110, 160 - y).unwrap().red() > 200);
        }
    }
    assert!(ink.drawing.base_raster.is_some());
    for (x, y) in [(110, 32), (130, 60)] {
        ink.apply(&json!({"type":"eraser","points":[[x,y]]}))?;
        assert_eq!(pixels(&ink)?[y * 1280 + x], 0);
    }
    let wipe = json!({"type":"eraser","size":500,"points":[[160,100]]});
    ink.apply(&wipe)?;
    assert!(ink.drawing.items.is_empty() && ink.drawing.base_raster.is_none());
    ink.apply(&wipe)?;
    assert!(ink.drawing.items.is_empty() && ink.drawing.base_raster.is_none());
    Ok(())
}

#[test]
fn repeated_partial_erasures_bound_retained_state() -> Result<()> {
    let mut ink = Ink::new(480, 240);
    let reply = json!({"type":"text1","points":[[96,40]],"text":"first line\nsecond line"});
    let erase = json!({"type":"eraser","points":[[110,60]],"size":20});
    let mut frame = ink.canvas.surface()?;
    for i in 0..80 {
        ink.apply(&reply)?;
        ink.apply(&erase)?;
        assert!(
            ink.drawing.items.len() <= MAX_VECTOR_ITEMS,
            "pair {i}: {} items",
            ink.drawing.items.len()
        );
    }
    frame.fill(SkiaColor::TRANSPARENT);
    ink.paint(&mut frame)?;
    assert_eq!(frame.pixel(110, 60).unwrap().alpha(), 0);
    assert_eq!(frame.pixel(130, 100).unwrap().alpha(), 255);
    ink.apply(&json!({"type":"eraser","points":[[110,60]],"size":4}))?;
    let before = pixels(&ink)?;
    ink.apply(&json!({"type":"eraser","points":[[130,100]],"size":4}))?;
    assert_ne!(before, pixels(&ink)?);
    assert_eq!(pixels(&ink)?[100 * 480 + 130], 0);
    Ok(())
}

#[test]
fn erasing_one_card_preserves_the_other_and_ignores_misses() -> Result<()> {
    let mut ink = Ink::new(480, 240);
    for x in [60, 310] {
        ink.apply(&json!({"type":"text1","points":[[x,40]],"text":"hello"}))?;
    }
    assert_eq!(card_count(&ink), 2);
    let before = pixels(&ink)?;
    // Eraser outside both cards and in the gap between them leaves cards untouched.
    ink.apply(&json!({"type":"eraser","points":[[20,15],[450,15],[450,220]]}))?;
    assert_eq!(pixels(&ink)?, before);
    ink.apply(&json!({"type":"eraser","points":[[220,70]]}))?;
    assert_eq!(pixels(&ink)?, before);
    assert!(
        ink.drawing
            .items
            .iter()
            .all(|item| item.eraser_count() == 0)
    );

    // Partial erasure on left card leaves right card pixel-identical.
    ink.apply(&json!({"type":"eraser","size":20,"points":[[80,20],[80,68]]}))?;
    let partial = pixels(&ink)?;
    // Erasing inside an already-erased hole is a no-op and does not append redundant erasers.
    ink.apply(&json!({"type":"eraser","size":4,"points":[[80,54]]}))?;
    assert_eq!(partial, pixels(&ink)?);
    assert_eq!(ink.drawing.items[0].eraser_count(), 1);
    assert_eq!(ink.drawing.items[1].eraser_count(), 0);
    assert_eq!(partial[66 * 480 + 80], 0);
    for y in 0..240 {
        let right = y * 480 + 240..(y + 1) * 480;
        assert_eq!(&partial[right.clone()], &before[right]);
    }

    // Full wipe removes the left card cleanly while retaining the right card.
    let wipe = json!({"type":"eraser","size":200,"points":[[100,70]]});
    ink.apply(&wipe)?;
    assert_eq!(card_count(&ink), 1);
    let wiped = pixels(&ink)?;
    ink.apply(&wipe)?;
    assert_eq!(wiped, pixels(&ink)?);
    Ok(())
}

#[test]
fn text_scale_changes_explicit_and_default_sizes_but_not_strokes() -> Result<()> {
    let mut scaled = Ink::new(480, 240).with_text_scale(150);
    let mut expected = Ink::new(480, 240);
    for (y, size, rendered) in [(40, Some(20), 30), (140, None, 39)] {
        let mut cmd = json!({"type":"computer.ink","tool":"text1","points":[[80,y]],"text":"Note"});
        if let Some(size) = size {
            cmd["size"] = json!(size);
        }
        scaled.apply(&cmd)?;
        cmd["size"] = json!(rendered);
        expected.apply(&cmd)?;
    }
    let pen = json!({"type":"pen","points":[[10,10],[40,40]],"size":4});
    scaled.apply(&pen)?;
    expected.apply(&pen)?;
    assert!(pixels(&scaled)? == pixels(&expected)?);
    Ok(())
}

#[test]
fn small_text_still_groups_consecutive_lines_in_video_coordinates() -> Result<()> {
    let mut ink = Ink::new(480, 240).with_text_scale(50);
    for y in [40, 80] {
        ink.apply(&json!({"type":"text1","points":[[96,y]],"text":"hello"}))?;
    }
    assert_eq!(card_count(&ink), 1);
    Ok(())
}

#[test]
fn only_consecutive_stacked_replies_share_a_card() -> Result<()> {
    let reply = |x, y| json!({"type":"text1","points":[[x,y]],"text":"hello"});
    for (middle, last, expected) in [
        (reply(96, 40), None, 1), // A same-anchor replacement.
        (reply(380, 60), Some(reply(96, 80)), 3),
        (reply(96, 80), Some(reply(96, 80)), 2),
        (
            json!({"type":"annotations.label","text":"note","x":280,"y":50}),
            Some(reply(96, 80)),
            2,
        ),
    ] {
        let mut ink = Ink::new(480, 240);
        ink.apply(&reply(96, 40))?;
        ink.apply(&middle)?;
        if let Some(last) = last {
            ink.apply(&last)?;
        }
        assert_eq!(card_count(&ink), expected, "{middle}");
    }
    Ok(())
}

#[test]
fn dark_replies_use_light_backgrounds_and_dark_text() -> Result<()> {
    for color in ["black", "#000000"] {
        let mut ink = Ink::new(360, 140);
        ink.apply(
            &json!({"type":"text1","size":28,"points":[[45,12]],"text":"Skydive","color":color}),
        )?;
        let frame = pixels(&ink)?;
        assert!(frame[16 * 360 + 65] & 255 > 230, "{color}");
        assert!(
            frame
                .chunks(360)
                .skip(30)
                .take(25)
                .any(|row| row[50..110].iter().any(|p| p & 255 < 80 && p >> 24 > 230))
        );
    }
    Ok(())
}

#[test]
fn reply_at_the_same_anchor_replaces_old_glyphs() -> Result<()> {
    let reply =
        |text| json!({"type":"text1","size":28,"color":"cyan","points":[[96,40]],"text":text});
    let mut ink = Ink::new(480, 240);
    ink.apply(&reply("OLD"))?;
    for text in ["NEW VALUE", "OK"] {
        ink.apply(&reply(text))?;
        let mut single = Ink::new(480, 240);
        single.apply(&reply(text))?;
        assert_eq!(card_count(&ink), 1);
        assert!(pixels(&ink)? == pixels(&single)?);
    }
    Ok(())
}

#[test]
fn separate_card_backgrounds_never_cover_glyphs_on_transparent_or_opaque_canvas() -> Result<()> {
    let mut ink = Ink::new(960, 320);
    ink.apply(&json!({"type":"computer.ink","tool":"text1","size":28,"color":"cyan","points":[[96,40]],"text":"другу ряд"}))?;
    let before = pixels(&ink)?;
    ink.apply(&json!({"type":"computer.ink","tool":"text1","size":28,"color":"orange","points":[[96,66]],"text":"другу ряд"}))?;
    assert_eq!(card_count(&ink), 2);
    let after = pixels(&ink)?;
    for (a, b) in before.iter().zip(&after) {
        if a & 255 > 100 {
            assert_eq!(*a, *b);
        }
    }
    // On an opaque canvas, grazing card 2 must not restore background pixels
    // over card 2's own rounded background.
    let background = Color(0.094, 0.11, 0.149, 1.0).to_skia();
    let mut opaque = Pixmap::new(960, 320).unwrap();
    opaque.fill(background);
    ink.paint(&mut opaque)?;
    // A little of the underlying blue canvas shows through the second card.
    let p = opaque.pixel(110, 80).unwrap();
    assert_eq!(p.alpha(), 255);
    assert!(p.red() > 0 && p.red() <= p.blue() && p.blue() < 10);
    // Card 1's cyan glyphs must still be intact on the opaque canvas too.
    let mut opaque_before = Pixmap::new(960, 320).unwrap();
    opaque_before.fill(background);
    let mut first_only = Ink::new(960, 320);
    first_only.apply(&json!({"type":"computer.ink","tool":"text1","size":28,"color":"cyan","points":[[96,40]],"text":"другу ряд"}))?;
    first_only.paint(&mut opaque_before)?;
    for (a, b) in opaque_before.pixels().iter().zip(opaque.pixels()) {
        if a.blue() > 150 && a.green() > 150 && a.red() < 80 {
            assert_eq!(a, b);
        }
    }
    Ok(())
}

#[test]
fn desktop_reply_at_1080p_uses_native_glyphs_even_after_pen_and_partial_erase() -> Result<()> {
    let coverage = |image: &Pixmap, y_range: std::ops::Range<usize>| {
        image.pixels().as_chunks::<1920>().0[y_range]
            .iter()
            .flat_map(|row| row.iter())
            .filter(|p| p.blue() > p.red())
            .map(|p| p.blue())
            .filter(|&b| b > 0)
            .collect::<Vec<_>>()
    };
    for (size, font_px) in [(None, 26.0), (Some(28), 28.0)] {
        let mut ink = Ink::new(1280, 720);
        let mut reply = json!({"type":"text1","points":[[96,40]],"text":"H"});
        if let Some(size) = size {
            reply["size"] = json!(size);
        }
        ink.apply(&reply)?;
        let mut frame = Pixmap::new(1920, 1080).unwrap();
        ink.paint(&mut frame)?;
        let height = frame
            .pixels()
            .as_chunks::<1920>()
            .0
            .iter()
            .filter(|row| row.iter().any(|p| p.alpha() > 210))
            .count();
        assert!((50..=59).contains(&height), "pill height {height}");

        let mut reference = Pixmap::new(64, 64).unwrap();
        TextBlock::styled("H", font_px, 64, Weight::MEDIUM, 1.36)?.draw(
            &mut reference,
            0,
            0,
            Color::parse("primary"),
        )?;
        let expected: Vec<_> = reference
            .pixels()
            .iter()
            .filter(|p| p.blue() > p.red())
            .map(|p| p.blue())
            .filter(|&b| b > 0)
            .collect();
        assert!(!expected.is_empty() && coverage(&frame, 0..1080) == expected);

        // Adding a pen stroke, a second card, and partially erasing the bottom-right corner
        // of the first card must keep the first card's glyph native-scale crisp at 1080p!
        ink.apply(&json!({"type":"pen","color":"red","size":6,"points":[[500,500],[600,500]]}))?;
        ink.apply(&json!({"type":"text1","color":"orange","points":[[500,300]],"text":"second"}))?;
        ink.apply(&json!({"type":"eraser","size":8,"points":[[96,82]]}))?;
        assert!(ink.drawing.base_raster.is_none());
        let mut after = Pixmap::new(1920, 1080).unwrap();
        ink.paint(&mut after)?;
        assert_eq!(coverage(&after, 0..200), expected);
    }
    Ok(())
}

#[test]
fn attached_and_standalone_labels_render_crisp_at_hidpi() -> Result<()> {
    let mut ink = Ink::new(1280, 720);
    ink.apply(
        &json!({"type":"annotations.label","size":20,"x":96,"y":40,"text":"H","color":"primary"}),
    )?;
    let mut frame = Pixmap::new(1920, 1080).unwrap();
    ink.paint(&mut frame)?;
    let got: Vec<_> = frame
        .pixels()
        .iter()
        .filter(|p| p.blue() > p.red())
        .map(|p| p.blue())
        .filter(|&b| b > 0)
        .collect();
    let mut reference = Pixmap::new(64, 64).unwrap();
    TextBlock::styled("H", 30.0, 64, Weight::MEDIUM, 1.36)?.draw(
        &mut reference,
        0,
        0,
        Color::parse("primary"),
    )?;
    let expected: Vec<_> = reference
        .pixels()
        .iter()
        .filter(|p| p.blue() > p.red())
        .map(|p| p.blue())
        .filter(|&b| b > 0)
        .collect();
    assert!(!expected.is_empty() && got == expected);
    Ok(())
}

#[test]
fn multiline_replies_fill_the_wrap_column() -> Result<()> {
    let width = |parts: &[&str]| -> Result<f32> {
        let mut ink = Ink::with_typewriter(1280, 720, true);
        for (i, part) in parts.iter().enumerate() {
            ink.apply(&json!({"type":"text1", "size":30, "points":[[96,40+i*28]], "text":part}))?;
        }
        let [
            Layer {
                mark: Mark::Card(card),
                ..
            },
        ] = ink.drawing.items.as_slice()
        else {
            panic!("expected a single card");
        };
        Ok(card.bounds().width())
    };
    let full = width(&["First\nSecond"])?;
    // 42% of 1280 video pixels plus two 12-pixel insets.
    assert_eq!(full, 561.);
    assert!(width(&["First"])? < 150.);
    assert_eq!(width(&["First", "Second"])?, full);
    assert_eq!(
        width(&["This line has enough words to wrap twice and leave some space on the right."])?,
        full
    );
    Ok(())
}

#[test]
fn desktop_card_wraps_long_text_and_widens_huge_replies() -> Result<()> {
    // Moderately long reply wraps inside the 42% desktop column.
    let mut ink = Ink::new(1280, 720);
    ink.apply(&json!({"type":"computer.ink","tool":"text1","points":[[32,32]],"text":"a very long message ".repeat(24)}))?;
    let mut image = Pixmap::new(1920, 1080).unwrap();
    ink.paint(&mut image)?;
    let width = image
        .pixels()
        .as_chunks::<1920>()
        .0
        .iter()
        .filter_map(|row| row.iter().rposition(|p| p.blue() > p.red()))
        .max()
        .unwrap()
        + 1
        - 48;
    assert!((720..=807).contains(&width), "text width {width}");
    assert!(image.pixels()[300 * 1920..].iter().any(|p| p.blue() > 0));

    // Huge reply exceeding canvas height at 42% width widens across available canvas width
    // instead of crushing into an illegible narrow strip.
    let mut huge = Ink::new(1280, 720);
    huge.apply(&json!({"type":"computer.ink","tool":"text1","points":[[32,32]],"text":"a very long message ".repeat(140)}))?;
    let mut huge_img = Pixmap::new(1920, 1080).unwrap();
    huge.paint(&mut huge_img)?;
    let huge_width = huge_img
        .pixels()
        .as_chunks::<1920>()
        .0
        .iter()
        .filter_map(|row| row.iter().rposition(|p| p.blue() > p.red()))
        .max()
        .unwrap()
        + 1;
    assert!(
        huge_width > 1200,
        "expected huge reply to widen beyond 42% column, got {huge_width}"
    );
    Ok(())
}

#[test]
fn unicode_rtl_cjk_emoji_and_combining_marks_fit_compact_cards() -> Result<()> {
    for (label, text) in [
        ("arabic", "مرحبا"),
        ("hebrew", "שלום"),
        ("cjk", "日本語テスト"),
        ("combining", "e\u{0301} a\u{0302}\u{0308}"),
        ("emoji", "OK 🚀"),
    ] {
        let mut ink = Ink::new(1280, 720);
        ink.apply(&json!({"type":"text1","points":[[96,40]],"text":text}))?;
        let [
            Layer {
                mark: Mark::Card(card),
                ..
            },
        ] = ink.drawing.items.as_slice()
        else {
            panic!("expected card for {label}");
        };
        // A short word must stay compact, never stretched to the 42% wrap limit (~537 px).
        let bounds = card.bounds();
        assert!(
            bounds.width() < 260.0,
            "{label} card unexpectedly wide: {}",
            bounds.width()
        );
        let mut frame = Pixmap::new(1920, 1080).unwrap();
        ink.paint(&mut frame)?;
        assert!(
            frame.pixels().iter().any(|p| p.alpha() == 255),
            "{label} rendered empty"
        );
    }
    // Zero-width space is non-whitespace and must not panic during shaping or painting.
    let mut zwsp = Ink::new(640, 480);
    zwsp.apply(&json!({"type":"text1","points":[[96,40]],"text":"\u{200b}"}))?;
    let _ = pixels(&zwsp)?;
    Ok(())
}

#[test]
fn stacked_replies_match_one_card_down_to_the_descenders() -> Result<()> {
    let reply = |y, text: &str| json!({"type":"computer.ink","tool":"text1","color":"cyan","size":28,"points":[[96,y]],"text":text});
    let compare = |lines: &[(i32, &str)]| -> Result<Ink> {
        let mut stacked = Ink::new(960, 320);
        for &(y, text) in lines {
            stacked.apply(&reply(y, text))?;
        }
        assert_eq!(card_count(&stacked), 1, "{lines:?}");
        let mut multiline = Ink::new(960, 320);
        let text = lines
            .iter()
            .map(|(_, text)| *text)
            .collect::<Vec<_>>()
            .join("\n");
        multiline.apply(&reply(40, &text))?;
        assert!(pixels(&stacked)? == pixels(&multiline)?, "{lines:?}");
        Ok(stacked)
    };
    compare(&[
        (40, "first"),
        (66, "second"),
        (92, "third"),
        (118, "fourth"),
    ])?;
    let wrapped = "A desktop reply long enough to wrap onto another line of text.";
    assert_eq!(
        shape_lines(wrapped, 28.0 * 2.0 / 3.0, (960.0 * 0.42) as i32, false)?
            .lines
            .len(),
        2
    );
    compare(&[(40, wrapped), (78, "next")])?;
    let line = "другу ряд";
    let mut stacked = compare(&[(40, line), (78, line), (120, line)])?;
    let frame = pixels(&stacked)?;
    for row in 0..26 {
        let start = (46 + row) * 960;
        for offset in [26, 52] {
            let other = start + offset * 960;
            assert!(
                frame[start..start + 960]
                    .iter()
                    .zip(&frame[other..other + 960])
                    .all(|(a, b)| {
                        // Ignore the neutral border when comparing glyphs.
                        let cyan = |p: &u32| (p & 255).saturating_sub((p >> 16) & 255);
                        cyan(a) == cyan(b)
                    })
            );
        }
    }
    stacked.apply(&json!({"type":"computer.ink","tool":"eraser","size":16,"points":[[120,80]]}))?;
    let erased = pixels(&stacked)?;
    assert_eq!(erased[80 * 960 + 120], 0);
    assert!(erased[90 * 960..] == frame[90 * 960..]);
    Ok(())
}

#[test]
fn reply_wraps_at_the_bottom_right_corner() -> Result<()> {
    let mut ink = Ink::new(340, 205);
    ink.apply(&json!({"type":"computer.ink","tool":"text1","size":28,"color":"cyan","points":["324,190"],"text":"A blue planet with an ocean beneath a sheet of ice."}))?;
    let image = pixels(&ink)?;
    let rows: Vec<_> = image
        .chunks(340)
        .enumerate()
        .filter(|(_, row)| row.iter().any(|p| p & 0xff > 150 && (p >> 8) & 0xff > 150))
        .map(|(y, _)| y)
        .collect();
    assert!(rows.len() > 45 && rows.last().unwrap() - rows[0] > 60 && *rows.last().unwrap() < 204);
    Ok(())
}

#[test]
fn pixmap_to_bgra_in_place_swaps_red_and_blue() {
    let mut pixmap = Pixmap::new(2, 1).unwrap();
    pixmap
        .data_mut()
        .copy_from_slice(&[10, 20, 30, 255, 40, 50, 60, 128]);
    pixmap_to_bgra_in_place(&mut pixmap);
    assert_eq!(pixmap.data(), &[30, 20, 10, 255, 60, 50, 40, 128]);
}

#[test]
fn legacy_shape_geometry_and_replacement() -> Result<()> {
    assert_eq!(Color::parse("#336699cc"), Color(0.2, 0.4, 0.6, 0.8));
    assert_eq!(
        rectangle(&json!({"origin":[15,25],"size":[80,40]}))?,
        (15.0, 25.0, 80.0, 40.0)
    );
    assert_eq!(
        rectangle(&json!({"origin":{"x":10,"y":20},"size":{"width":100,"height":50}}))?,
        (10.0, 20.0, 100.0, 50.0)
    );
    assert_eq!(
        rectangle(&json!({"from":{"x":{"absolute":200},"y":100},"to":[50,40]}))?,
        (50.0, 40.0, 150.0, 60.0)
    );
    let mut ink = Ink::new(320, 180);
    for x in [5, 55] {
        ink.apply(&json!({"type":"box","x":x,"y":20,"style":{"stroke":"red","width":6},"drawing_id":"d1"}))?;
    }
    let image = pixels(&ink)?;
    assert_eq!(image[40 * 320 + 5], 0);
    assert!((image[40 * 320 + 55] >> 16) & 255 > 200);
    ink.apply(&json!({"type":"annotations.clear"}))?;
    assert!(ink.drawing.shapes.is_empty());
    Ok(())
}
#[test]
fn partial_reply_erase_survives_compaction_and_scaled_redraw() -> Result<()> {
    for compact in [false, true] {
        let mut ink = Ink::new(480, 240);
        ink.apply(&json!({"type":"text1","points":[[96,40]],"text":"first line\nsecond line"}))?;
        ink.apply(
            &json!({"type":"pen","size":20,"color":"#ff0000ff","points":[[25,60],[150,60]]}),
        )?;
        if compact {
            for _ in 0..MAX_VECTOR_ITEMS {
                ink.apply(&json!({"type":"pen","points":[[320,30],[360,30]]}))?;
            }
            assert!(ink.drawing.base_raster.is_some());
        }
        let erase = |x, size| json!({"type":"eraser","points":[[x,60]],"size":size});
        ink.apply(&erase(40, 12))?;
        ink.apply(&erase(110, 20))?;
        ink.apply(&erase(110, 20))?;
        ink.apply(&erase(110, 6))?;
        for (w, h) in [(480, 240), (720, 360), (960, 480)] {
            let mut frame = Pixmap::new(w, h).unwrap();
            ink.paint(&mut frame)?;
            let at = |x, y| frame.pixel(x * w / 480, y * h / 240).unwrap();
            assert_eq!(at(110, 60).alpha(), 0);
            assert_eq!(at(140, 60).red(), 255);
            assert_ne!(at(110, 100).alpha(), 0);
        }
        ink.apply(&erase(140, 10))?;
    }
    Ok(())
}

#[test]
fn reply_erasure_ignores_pen_strokes_misses_and_repeated_passes() -> Result<()> {
    assert!(is_reply(
        &json!({"type":"computer.ink","tool":"text1","points":[[10,10]],"text":"hi"})
    ));
    assert!(is_reply(
        &json!({"type":"text1","points":[[10,10]],"text":"hi"})
    ));
    assert!(!is_reply(
        &json!({"type":"text1","x":10,"y":10,"text":"legacy shape"})
    ));
    assert!(!is_reply(
        &json!({"type":"computer.ink","tool":"pen","points":[[10,10]]})
    ));

    let mut ink = Ink::new(640, 480);
    assert!(ink.is_empty());

    assert!(
        ink.apply(&json!({"type":"computer.ink","tool":"text1","points":[[64,32]],"text":"   "}))
            .is_err()
    );
    assert!(ink.is_empty());

    // Pen strokes and replies share the same eraser.
    ink.apply(&outline())?;
    assert!(!ink.is_empty());
    ink.apply(&json!({
        "type": "computer.ink",
        "tool": "eraser",
        "size": 40,
        "points": ["156,288", "464,288"]
    }))?;

    // Erasing far from or off-canvas relative to a reply does not clear it.
    ink.apply(&json!({
        "type": "computer.ink",
        "tool": "text1",
        "points": [[64, 32]],
        "text": "hello"
    }))?;
    let before = pixels(&ink)?;
    ink.apply(&json!({
        "type": "computer.ink",
        "tool": "eraser",
        "size": 20,
        "points": [[500, 400]]
    }))?;
    ink.apply(&json!({
        "type": "computer.ink",
        "tool": "eraser",
        "size": 20,
        "points": [[80, -40]]
    }))?;

    assert_eq!(pixels(&ink)?, before);
    // Repeating an eraser pass leaves the center transparent.
    let hit = json!({
        "type": "computer.ink",
        "tool": "eraser",
        "size": 120,
        "points": [[80, 45]]
    });
    assert_ne!(before[45 * 640 + 80], 0);
    for _ in 0..2 {
        ink.apply(&hit)?;
        assert_eq!(pixels(&ink)?[45 * 640 + 80], 0);
    }

    // Shorthand text1 is also tracked and cleared by drawing.eraser or annotations.clear.
    ink.apply(&json!({
        "type": "text1",
        "points": [[64, 160]],
        "text": "second"
    }))?;
    ink.apply(&json!({
        "type": "drawing.eraser",
        "size": 40,
        "points": [[80, 175]]
    }))?;
    ink.apply(&json!({"type":"annotations.clear"}))?;
    assert!(ink.is_empty());
    assert!(ink.drawing.base_raster.is_none());

    ink.set_status("Working".into(), Tone::Info);
    assert!(!ink.is_empty());
    ink.reset();
    assert!(ink.is_empty());
    Ok(())
}

// Walk the actual wake-ups requested by the renderer. Fail on busy loops.
fn deadlines(ink: &Ink, mut now: Instant) -> Vec<Instant> {
    let mut frames = Vec::new();
    while let Some(next) = ink.next_reveal(now) {
        assert!(next > now && frames.len() < 100);
        frames.push(next);
        now = next;
    }
    frames
}

impl Ink {
    fn reveal_end(&self, now: Instant) -> Option<Instant> {
        deadlines(self, now).last().copied()
    }
}

fn pixels_at(ink: &Ink, now: Instant) -> Result<(Vec<u32>, Option<Instant>)> {
    let mut pixmap = Pixmap::new(ink.canvas.width as u32, ink.canvas.height as u32)
        .context("Failed to allocate test pixmap")?;
    let end = ink.paint_at(&mut pixmap, None, now, &mut PaintScratch::default())?;
    let data = pixmap
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&[r, g, b, a]| u32::from_be_bytes([a, r, g, b]))
        .collect();
    Ok((data, end))
}

#[test]
fn typewriter_is_off_by_default_and_ignores_non_reply_drawings() -> Result<()> {
    let t0 = Instant::now();
    let mut plain = Ink::new(640, 480);
    plain.apply_at(
        &json!({"type":"text1","points":[[96,40]],"text":"Hello World"}),
        t0,
    )?;
    assert!(plain.reveal_end(t0).is_none());
    let plain_layout = shape_lines("Hello World", 20.0, 640, false)?;
    assert!(
        plain_layout
            .lines
            .iter()
            .all(|line| line.chunk_ends.is_empty())
    );
    let (animated, end) = pixels_at(&plain, t0)?;
    assert!(end.is_none());
    assert_eq!(animated, pixels(&plain)?);

    let mut tw = Ink::with_typewriter(640, 480, true);
    tw.apply_at(&outline(), t0)?;
    tw.apply_at(
        &json!({"type":"box","origin":[40,40],"size":[160,80],"label":"Box Label"}),
        t0,
    )?;
    tw.apply_at(
        &json!({"type":"annotations.label","x":60,"y":180,"text":"Standalone"}),
        t0,
    )?;
    tw.set_status("Status banner".into(), Tone::Info);
    assert!(tw.reveal_end(t0).is_none());
    let (frame, end) = pixels_at(&tw, t0)?;
    assert!(end.is_none());
    assert_eq!(frame, pixels(&tw)?);
    Ok(())
}

#[test]
fn switching_typewriter_mid_reply_finishes_once_and_preserves_existing_text() -> Result<()> {
    let mut ink = Ink::with_typewriter(640, 360, true);
    let t = Instant::now();
    let first = json!({"type":"text1","points":[[50,40]],"text":"A long reply for testing the animation switch"});
    ink.apply_at(&first, t)?;
    let complete = pixels(&ink)?;
    assert_ne!(pixels_at(&ink, t)?.0, complete);
    ink.set_typewriter(false);
    assert_eq!(pixels_at(&ink, t)?, (complete.clone(), None));
    ink.set_typewriter(true);
    assert_eq!(pixels_at(&ink, t)?, (complete, None));
    ink.apply_at(
        &json!({"type":"text1","points":[[50,80]],"text":"A second reply"}),
        t,
    )?;
    assert!(ink.reveal_end(t).is_some());
    ink.reset();
    ink.apply_at(&first, t)?;
    assert!(ink.reveal_end(t).is_some());
    Ok(())
}

#[test]
fn reveal_chunks_keep_words_and_graphemes_together() -> Result<()> {
    use unicode_segmentation::UnicodeSegmentation;
    for (text, expected) in [
        (
            "Circle the oranges in red.",
            vec!["Circle ", "the oranges ", "in red."],
        ),
        (
            "Don't split 3.14 or e-mail.",
            vec!["Don't ", "split ", "3.14 ", "or e-mail."],
        ),
        ("مرحبا بالعالم!", vec!["مرحبا ", "بالعالم!"]),
        ("שלום עולם", vec!["שלום ", "עולם"]),
        ("東京駅から、大阪まで。", vec!["東京駅から、", "大阪まで。"]),
        ("请点这里，然后继续。", vec!["请点这里，", "然后继续。"]),
        ("東京駅から大阪まで", vec!["東京駅から大阪まで"]),
    ] {
        let shaped = shape_lines(text, 20., 1600, true)?;
        let mut start = 0;
        let chunks: Vec<_> = shaped.lines[0]
            .chunk_ends
            .iter()
            .map(|&end| {
                let part = &text[start..end];
                start = end;
                part
            })
            .collect();
        assert_eq!(chunks, expected, "{text}");
    }
    for text in [
        "family 👩‍👩‍👧‍👧 friends 🇯🇵",
        "cafe\u{301} ouvert",
        "नमस्ते दुनिया",
        "日本語の文章です。",
    ] {
        let shaped = shape_lines(text, 20., 1600, true)?;
        for &end in &shaped.lines[0].chunk_ends {
            assert!(end == text.len() || text.grapheme_indices(true).any(|(at, _)| at == end));
        }
    }
    Ok(())
}

#[test]
fn typewriter_reveals_in_logical_order_for_ltr_rtl_bidi_and_combining() -> Result<()> {
    let t0 = Instant::now();
    let cyan_xs = |frame: &[u32], width: usize| -> Vec<usize> {
        frame
            .iter()
            .enumerate()
            .filter(|(_, p)| (*p & 0xff) > 150 && ((*p >> 8) & 0xff) > 150)
            .map(|(i, _)| i % width)
            .collect()
    };

    // LTR reveals left-to-right and settles pixel-identically to instant paint.
    let mut ltr = Ink::with_typewriter(640, 240, true);
    ltr.apply_at(
        &json!({"type":"text1","color":"cyan","size":28,"points":[[80,40]],"text":"Hello World"}),
        t0,
    )?;
    let end = ltr.reveal_end(t0).expect("LTR reply should animate");
    let (start_frame, start_end) = pixels_at(&ltr, t0)?;
    assert_eq!(start_end, Some(end));
    assert_eq!(deadlines(&ltr, t0), [end]);
    let first = cyan_xs(&start_frame, 640);
    assert!(!first.is_empty());

    let settled = pixels(&ltr)?;
    let settled_xs = cyan_xs(&settled, 640);
    let mid_x = (*settled_xs.iter().min().unwrap() + *settled_xs.iter().max().unwrap()) / 2;

    let (early_frame, early_end) = pixels_at(&ltr, t0 + (end - t0) / 4)?;
    assert_eq!(early_end, Some(end));
    let early_xs = cyan_xs(&early_frame, 640);
    assert_eq!(early_xs, first);
    assert!(*early_xs.iter().max().unwrap() <= mid_x);

    let (done_frame, done_end) = pixels_at(&ltr, end)?;
    assert!(done_end.is_none());
    assert_eq!(done_frame, settled);

    // RTL (Hebrew & Arabic) must reveal right-to-left (logical first character is on the right).
    for (label, text) in [("hebrew", "שלום עולם"), ("arabic", "مرحبا بالعالم")]
    {
        let mut rtl = Ink::with_typewriter(640, 240, true);
        rtl.apply_at(
            &json!({"type":"text1","color":"cyan","size":28,"points":[[80,40]],"text":text}),
            t0,
        )?;
        let end = rtl
            .reveal_end(t0)
            .unwrap_or_else(|| panic!("{label} should animate"));
        let settled = pixels(&rtl)?;
        let all_xs = cyan_xs(&settled, 640);
        let min_x = *all_xs.iter().min().unwrap();
        let max_x = *all_xs.iter().max().unwrap();
        let mid_x = (min_x + max_x) / 2;

        let (early, _) = pixels_at(&rtl, t0 + (end - t0) / 5)?;
        let early_xs = cyan_xs(&early, 640);
        assert!(!early_xs.is_empty(), "{label} early frame had no glyphs");
        assert!(
            *early_xs.iter().min().unwrap() > mid_x,
            "{label} revealed left side before right side: min={} mid={}",
            early_xs.iter().min().unwrap(),
            mid_x
        );
        let (done, done_end) = pixels_at(&rtl, end)?;
        assert!(done_end.is_none());
        assert_eq!(done, settled);
    }

    // Combining marks stay attached to their base characters as single clusters.
    let shaped = shape_lines("e\u{0301} a\u{0302}\u{0308}", 24.0, 400, true)?;
    assert_eq!(shaped.lines.len(), 1);
    assert_eq!(shaped.lines[0].chunk_ends.len(), 1);

    // Mixed Bidi and single-cluster / ZWSP edge cases settle cleanly without panicking.
    let mut bidi = Ink::with_typewriter(640, 240, true);
    bidi.apply_at(
        &json!({"type":"text1","color":"cyan","size":28,"points":[[80,40]],"text":"Hello שלום!"}),
        t0,
    )?;
    let bidi_end = bidi.reveal_end(t0).expect("bidi should animate");
    assert_eq!(pixels_at(&bidi, bidi_end)?.0, pixels(&bidi)?);

    for instant_text in ["Citrus", "H", "\u{200b}", "🇯🇵", "👩‍💻", "שָׁ"] {
        let mut single = Ink::with_typewriter(640, 240, true);
        single.apply_at(
            &json!({"type":"text1","points":[[80,40]],"text":instant_text}),
            t0,
        )?;
        assert!(single.reveal_end(t0).is_none());
    }
    Ok(())
}

#[test]
fn reveal_schedules_only_distinct_frames_and_skips_missed_steps() -> Result<()> {
    let mut ink = Ink::with_typewriter(1280, 720, true).with_text_scale(125);
    let now = Instant::now();
    let text = "Lemons, limes, and oranges belong to the citrus family. A long reply should still finish in two seconds. This sentence checks wrapping across several lines and the last word.";
    ink.apply_at(
        &json!({"type":"text1","points":[[200,100]],"size":40,"text":text}),
        now,
    )?;
    let times = deadlines(&ink, now);
    assert!((2..=25).contains(&times.len()));
    let (mut previous, first) = pixels_at(&ink, now)?;
    assert_eq!(first, Some(times[0]));
    for &at in &times {
        let (frame, _) = pixels_at(&ink, at)?;
        assert!(previous != frame, "duplicate frame at {:?}", at - now);
        previous = frame;
    }
    assert!(previous == pixels(&ink)?);
    let late = times[times.len() - 2] + Duration::from_millis(10);
    assert_eq!(ink.next_reveal(late), times.last().copied());
    Ok(())
}

#[test]
fn typewriter_preserves_card_stacking_and_bounds_burst_duration() -> Result<()> {
    let t0 = Instant::now();
    let reply = |y, text: &str| json!({"type":"computer.ink","tool":"text1","color":"cyan","size":28,"points":[[96,y]],"text":text});
    let mut ink = Ink::with_typewriter(960, 320, true);
    ink.apply_at(&reply(40, "first line here"), t0)?;
    let first_end = ink.reveal_end(t0).expect("first line animates");
    let mid = t0 + (first_end - t0) / 2;
    let (before_stack, _) = pixels_at(&ink, mid)?;

    // Stacking mid-reveal keeps one card, queues the new line after line 1, and does not
    // rewind already-visible pixels on line 1.
    ink.apply_at(&reply(66, "second line here"), mid)?;
    assert_eq!(card_count(&ink), 1);
    let second_end = ink.reveal_end(mid).expect("stacked line animates");
    assert!(second_end > first_end);
    let (at_mid, _) = pixels_at(&ink, mid)?;
    for y in 40..72 {
        let row = y * 960..(y + 1) * 960;
        for (before, after) in before_stack[row.clone()].iter().zip(&at_mid[row]) {
            if (*before & 0xff) > 150 {
                assert_eq!(*before, *after);
            }
        }
    }
    assert_eq!(pixels_at(&ink, second_end)?.0, pixels(&ink)?);

    // Stacking after settle animates only the newly appended line starting at arrival time.
    let later = second_end + Duration::from_secs(3);
    ink.apply_at(&reply(92, "third line here"), later)?;
    assert_eq!(card_count(&ink), 1);
    let third_end = ink.reveal_end(later).expect("appended line animates");
    assert!(third_end > later);
    assert_eq!(pixels_at(&ink, third_end)?.0, pixels(&ink)?);

    // Huge replies and rapid stacked bursts stay strictly bounded to <= 2s.
    let mut huge = Ink::with_typewriter(1280, 720, true);
    huge.apply_at(
        &json!({"type":"text1","points":[[32,32]],"text":"a very long message ".repeat(140)}),
        t0,
    )?;
    let huge_end = huge.reveal_end(t0).expect("huge reply animates");
    assert!(huge_end <= t0 + Duration::from_secs(2));
    assert!(deadlines(&huge, t0).len() <= 25);
    assert_eq!(pixels_at(&huge, huge_end)?.0, pixels(&huge)?);
    Ok(())
}

#[test]
fn pen_blots_out_reply_and_partial_erasure_during_reveal_persists() -> Result<()> {
    let t0 = Instant::now();
    for compact in [false, true] {
        let mut ink = Ink::with_typewriter(480, 240, true);
        ink.apply_at(
            &json!({"type":"text1","points":[[96,40]],"text":"first line\nsecond line"}),
            t0,
        )?;
        let end = ink.reveal_end(t0).expect("reply animates");
        let mid = t0 + (end - t0) / 3;

        // Pen stroke drawn during reveal blots out the reply both mid-reveal and settled.
        ink.apply_at(
            &json!({"type":"pen","size":20,"color":"#ff0000ff","points":[[135,55],[135,105]]}),
            mid,
        )?;

        // Partial erasure during reveal hits once (never double-clears on repeat) and stays
        // erased even as later lines finish revealing, at HiDPI scales, and after compaction.
        let erase = json!({"type":"eraser","points":[[110,60],[110,100]],"size":20});
        ink.apply_at(&erase, mid)?;
        ink.apply_at(&erase, mid)?;

        if compact {
            for _ in 0..MAX_VECTOR_ITEMS {
                ink.apply_at(&json!({"type":"pen","points":[[340,30],[380,30]]}), mid)?;
            }
            assert!(ink.drawing.base_raster.is_some());
            assert!(ink.reveal_end(mid).is_none());
        }

        for t in [mid, end, end + Duration::from_secs(1)] {
            for (w, h) in [(480, 240), (720, 360), (960, 480)] {
                let mut frame = Pixmap::new(w, h).unwrap();
                let _ = ink.paint_at(&mut frame, None, t, &mut PaintScratch::default())?;
                let at = |x, y| frame.pixel(x * w / 480, y * h / 240).unwrap();
                // Erased strip stays transparent on both line 1 and line 2.
                assert_eq!(at(110, 60).alpha(), 0, "compact={compact} {w}x{h}");
                assert_eq!(at(110, 100).alpha(), 0, "compact={compact} {w}x{h}");
                // Red pen blots out card pixels on both line 1 and line 2.
                assert_eq!(at(135, 60).red(), 255, "compact={compact} {w}x{h}");
                assert_eq!(at(135, 100).red(), 255, "compact={compact} {w}x{h}");
                // Unerased area remains present.
                assert_ne!(at(160, 60).alpha(), 0, "compact={compact} {w}x{h}");
            }
        }
    }

    // Full wipe during reveal stops animation immediately, and reset preserves typewriter.
    let mut ink = Ink::with_typewriter(480, 240, true);
    ink.apply_at(
        &json!({"type":"text1","points":[[96,40]],"text":"wipe me"}),
        t0,
    )?;
    assert!(ink.reveal_end(t0).is_some());
    ink.apply_at(&json!({"type":"eraser","size":260,"points":[[120,60]]}), t0)?;
    assert!(ink.reveal_end(t0).is_none());

    ink.apply_at(
        &json!({"type":"text1","points":[[96,40]],"text":"before reset"}),
        t0,
    )?;
    assert!(ink.reveal_end(t0).is_some());
    ink.reset();
    assert!(ink.is_empty());
    assert!(ink.reveal_end(t0).is_none());
    ink.apply_at(
        &json!({"type":"text1","points":[[96,40]],"text":"after reset"}),
        t0,
    )?;
    assert!(ink.reveal_end(t0).is_some());
    Ok(())
}

#[test]
fn failed_replacement_keeps_the_prepared_annotation() -> Result<()> {
    let mut ink = Ink::new(320, 180);
    let mut shape =
        json!({"type":"box","drawing_id":"focus","origin":[40,60],"size":[100,50],"label":"First"});
    ink.apply(&shape)?;
    let before = pixels(&ink)?;
    assert!(before.iter().any(|&p| p != 0));
    shape["label"] = json!("");
    assert!(ink.apply(&shape).is_err());
    assert_eq!(pixels(&ink)?, before);
    Ok(())
}

#[test]
fn outputs_can_reuse_scratch_at_different_scales_and_times() -> Result<()> {
    let mut ink = Ink::with_typewriter(480, 240, true);
    let start = Instant::now();
    ink.apply_at(
        &json!({"type":"text1","points":[[96,40]],"text":"first line\nsecond line"}),
        start,
    )?;
    ink.apply_at(
        &json!({"type":"pen","points":[[135,55],[135,105]],"size":20}),
        start,
    )?;
    ink.apply_at(
        &json!({"type":"eraser","points":[[110,60],[110,100]],"size":20}),
        start,
    )?;
    let end = ink.reveal_end(start).expect("animated reply");
    let mut shared = PaintScratch::default();
    for (scale, time) in [
        (1, end),
        (1, start),
        (2, end),
        (1, start + (end - start) / 2),
    ] {
        let mut target = Pixmap::new(480 * scale, 240 * scale).unwrap();
        let mut reference = target.clone();
        let next = ink.paint_at(&mut target, None, time, &mut shared)?;
        assert_eq!(
            next,
            ink.paint_at(&mut reference, None, time, &mut PaintScratch::default())?
        );
        assert!(target.data() == reference.data());
    }
    Ok(())
}

#[test]
fn resuming_animation_only_reveals_the_new_suffix_of_a_card() -> Result<()> {
    let mut ink = Ink::with_typewriter(960, 320, true);
    let t = Instant::now();
    let reply = |y, text: &str| json!({"type":"text1","size":28,"points":[[96,y]],"text":text});
    ink.apply_at(&reply(40, "Already shown"), t)?;
    ink.set_typewriter(false);
    ink.set_typewriter(true);
    ink.apply_at(&reply(66, "Next line"), t)?;
    assert_eq!(card_count(&ink), 1);
    let (at_start, next) = pixels_at(&ink, t)?;
    assert!(next.is_some());
    let finished = pixels(&ink)?;
    assert!(at_start[..960 * 72] == finished[..960 * 72]);
    assert!(at_start != finished);
    Ok(())
}
