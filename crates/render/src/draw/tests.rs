//! Renders small documents offscreen and checks the pixels.

use crate::offscreen::render_region;
use crate::Renderer;
use pen::layout::{compute_bounds, layout};
use pen::scene::{compile_root, Rect, RootScene};
use pen::vars::Vars;
use pen::Document;
use serde_json::{json, Value};

const FONT: &[u8] = include_bytes!("../../../web/fonts/inter-latin.woff2");

/// A renderer with a bundled font (as "Study Test") and the scene of a one-root document.
fn scene(root: Value) -> (Renderer, RootScene) {
    let doc = Document::parse(&json!({"version": "2.17", "children": [root]}).to_string()).unwrap();
    let mut r = Renderer::new();
    r.text.fonts.preload("Study Test", FONT);
    let mut s = compile_root(&doc, &Vars::new(&doc), doc.roots[0]);
    layout(&mut s, &mut r.text);
    compute_bounds(&mut s);
    (r, s)
}

/// The scene's pixels as RGBA, `size` document units square from the origin.
fn pixels(r: &mut Renderer, s: &RootScene, size: i32) -> Vec<[u8; 4]> {
    let img = render_region(r, &[s], Rect::new(0.0, 0.0, size as f32, size as f32), 1.0, None).unwrap();
    let info = skia_safe::ImageInfo::new((size, size), skia_safe::ColorType::RGBA8888, skia_safe::AlphaType::Unpremul, None);
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    assert!(img.read_pixels(&info, &mut rgba, (size * 4) as usize, (0, 0), skia_safe::image::CachingHint::Allow));
    rgba.chunks(4).map(|p| [p[0], p[1], p[2], p[3]]).collect()
}

#[test]
fn screenshots_ignore_the_draw_in_animation() {
    let (mut r, s) = scene(json!({
        "type": "frame", "id": "frame", "width": 40, "height": 40, "fill": "#ffffff", "layout": "none",
        "children": [{"type": "path", "id": "shape", "width": 40, "height": 40, "geometry": "M0 0h40v40h-40z", "fill": "#ff0000"}]
    }));
    // What a window leaves on the renderer after a frame in which the pen hasn't reached the path.
    let root = s.doc_root.unwrap().0;
    r.reveal.entry(root).or_default().insert(1, 0.0);
    assert_eq!(pixels(&mut r, &s, 40)[20 * 40 + 20], [255, 0, 0, 255]);
    assert_eq!(r.reveal[&root][&1], 0.0, "the live animation carries on");
}

const SIZE: i32 = 240;

/// Two centered lines of large text in a taller box, so a stroke has to follow the line break and
/// both alignments to land on the glyphs.
fn text(style: Value) -> Vec<[u8; 4]> {
    let mut text = json!({
        "type": "text", "id": "text", "x": 20, "y": 20, "width": 200, "height": 200, "content": "HI\nH",
        "fontFamily": "Study Test", "fontSize": 64, "textAlign": "center",
        "textGrowth": "fixed-width-height", "textAlignVertical": "middle"
    });
    text.as_object_mut().unwrap().extend(style.as_object().unwrap().clone());
    let (mut r, s) = scene(json!({"type": "frame", "id": "frame", "width": SIZE, "height": SIZE, "layout": "none", "children": [text]}));
    pixels(&mut r, &s, SIZE)
}

fn white(p: &[u8; 4]) -> bool {
    p[3] > 128 && p[0] > 200
}
fn black(p: &[u8; 4]) -> bool {
    p[3] > 128 && p[0] < 60
}
fn count(px: &[[u8; 4]], f: impl Fn(&[u8; 4]) -> bool) -> usize {
    px.iter().filter(|p| f(p)).count()
}

/// Left, top, right, bottom of everything painted.
fn ink_bounds(px: &[[u8; 4]]) -> [i32; 4] {
    px.iter().enumerate().filter(|(_, p)| p[3] > 128).fold([SIZE, SIZE, 0, 0], |[l, t, r, b], (i, _)| {
        let (x, y) = (i as i32 % SIZE, i as i32 / SIZE);
        [l.min(x), t.min(y), r.max(x), b.max(y)]
    })
}

#[test]
fn text_strokes_follow_the_glyphs() {
    let plain = text(json!({"fill": "#ffffff"}));
    // Pixels wholly inside a glyph.
    let solid: Vec<usize> = (0..plain.len()).filter(|&i| plain[i] == [255; 4]).collect();
    assert!(solid.len() > 1000);
    let stroked = |align: &str| text(json!({"fill": "#ffffff", "stroke": "#000000", "strokeWidth": 4, "strokeAlignment": align}));
    let (inner, center, outer) = (stroked("inner"), stroked("center"), stroked("outer"));
    let still_white = |px: &[[u8; 4]]| solid.iter().filter(|&&i| white(&px[i])).count() as f32 / solid.len() as f32;

    // Outer: the fill stays whole, ringed by ink reaching 4 px further out on every side.
    // (Glyph rasterizing snaps baselines to whole pixels, so a few edge pixels differ.)
    assert!(still_white(&outer) > 0.97 && count(&outer, black) > 1000, "{}", still_white(&outer));
    for (side, grown) in [-4, -4, 4, 4].into_iter().enumerate() {
        assert!((ink_bounds(&outer)[side] - ink_bounds(&plain)[side] - grown).abs() <= 1, "{:?} vs {:?}", ink_bounds(&outer), ink_bounds(&plain));
    }
    // Inner: the glyphs keep their size and the ink eats into the fill.
    assert_eq!(ink_bounds(&inner), ink_bounds(&plain));
    assert!(still_white(&inner) < 0.5 && count(&inner, black) > 1000, "{}", still_white(&inner));
    // Center takes half from each side.
    assert!(still_white(&inner) < still_white(&center) && still_white(&center) < still_white(&outer));
    assert!(count(&center, black) > 1000 && ink_bounds(&center)[0] < ink_bounds(&plain)[0]);

    // Center is the default, and a stroke alone draws hollow letters.
    assert!(text(json!({"fill": "#ffffff", "stroke": "#000000", "strokeWidth": 4})) == center);
    let hollow = text(json!({"stroke": "#000000", "strokeWidth": 2}));
    assert!(count(&hollow, white) == 0 && count(&hollow, black) > 500);
    assert!(solid.iter().filter(|&&i| hollow[i][3] == 0).count() > solid.len() / 4, "letters are see-through");
}

#[test]
fn outline_only_text_keeps_its_shadow() {
    let shadowed = text(json!({"effect": {"type": "shadow", "offset": {"x": 8, "y": 8}, "color": "#000000"}, "stroke": "#ffffff", "strokeWidth": 1}));
    assert!(count(&shadowed, black) > 1000 && count(&shadowed, white) > 100);
}
