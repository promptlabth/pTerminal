//! One figure to pixels. Slow (fonts are read from disk on first use), so it
//! runs on [`view::Figures`](crate::view::Figures)' worker thread.

use crate::doc::{Figure, FileKind};
use egui::{Color32, ColorImage, Vec2, vec2};
use mermaid_rs_renderer as mermaid;
use ratex_types::color::Color;
use resvg::{tiny_skia, usvg};
use std::path::Path;

/// A source longer than this is not drawn: layout time grows much faster
/// than the source does.
const MAX_SOURCE: usize = 64 * 1024;
const MAX_TEX: usize = 8 * 1024;
const MAX_FILE: u64 = 64 * 1024 * 1024;
/// Pixels drawn per point shown, so a figure stays sharp when zoomed into.
const OVERSAMPLE: f32 = 2.0;
/// Point size of math, a little over the text around it.
const TEX_SIZE: f64 = 17.0;

pub struct Drawn {
    pub image: ColorImage,
    /// The same at half the scale, for showing it shrunk: lines and
    /// letters drawn small stay whole, ones sampled from `image` break up.
    /// `None` for a picture, which mipmaps shrink well.
    pub small: Option<ColorImage>,
    /// In points.
    pub size: Vec2,
}

pub struct Renderer {
    svg: usvg::Options<'static>,
    theme: mermaid::Theme,
}

impl Renderer {
    pub fn new() -> Self {
        let mut svg = usvg::Options::default();
        svg.fontdb_mut().load_system_fonts();
        // A file named inside an SVG is never read; embedded images still work.
        svg.image_href_resolver.resolve_string = Box::new(|_, _| None);
        Self { svg, theme: theme() }
    }

    /// `scale` is pixels per point; no side comes out over `max_side` pixels.
    pub fn draw(&self, figure: &Figure, scale: f32, max_side: usize) -> Result<Drawn, String> {
        if figure.source().is_some_and(|s| s.len() > MAX_SOURCE) {
            return Err(format!("too long to draw (over {} KB)", MAX_SOURCE / 1024));
        }
        match figure {
            Figure::Mermaid(source) => self.svg(&self.mermaid(source)?, scale, max_side),
            Figure::Svg(source) => self.svg(source, scale, max_side),
            Figure::Math { tex, inline } => self.svg(&math(tex, *inline)?, scale, max_side),
            Figure::Image(path, _) => {
                let len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
                if len > MAX_FILE {
                    return Err(format!("too large to show (over {} MB)", MAX_FILE >> 20));
                }
                if FileKind::of(path) == Some(FileKind::Svg) {
                    let source = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
                    return self.svg(&source, scale, max_side);
                }
                photo(path, scale, max_side)
            }
        }
    }

    fn mermaid(&self, source: &str) -> Result<String, String> {
        // Naming only some participants of a sequence is valid Mermaid, which
        // this check does not know; its other complaints are real.
        match mermaid::validator::validate(source) {
            Ok(()) | Err(mermaid::ParseError::UnknownParticipant { .. }) => {}
            Err(e) => return Err(e.to_string()),
        }
        let mut graph = mermaid::parse_mermaid(source).map_err(|e| e.to_string())?.graph;
        for style in graph
            .node_styles
            .values_mut()
            .chain(graph.class_defs.values_mut())
            .chain(graph.subgraph_styles.values_mut())
        {
            // Sources pick fills for mermaid's light theme and leave the text
            // to it; ours is light and would vanish on them.
            if let (Some(fill), None) = (&style.fill, &style.text_color) {
                style.text_color = Color::parse(fill).map(|c| legible_on(&c).to_string());
            }
        }
        let mut layout = mermaid::LayoutConfig::default();
        layout.mindmap.root_fill = Some(ACCENT.into());
        layout.mindmap.root_text = Some(DARK_TEXT.into());
        layout.mindmap.section_colors = SERIES.map(String::from).to_vec();
        layout.mindmap.section_label_colors = [DARK_TEXT; 8].map(String::from).to_vec();
        layout.mindmap.section_line_colors = SERIES.map(String::from).to_vec();
        let placed = mermaid::compute_layout(&graph, &self.theme, &layout);
        Ok(mermaid::render_svg(&placed, &self.theme, &layout))
    }

    fn svg(&self, source: &str, scale: f32, max_side: usize) -> Result<Drawn, String> {
        let tree = usvg::Tree::from_str(source, &self.svg).map_err(|e| e.to_string())?;
        let size = vec2(tree.size().width(), tree.size().height());
        let at = |scale: f32| {
            let (w, h) = ((size.x * scale).ceil() as u32, (size.y * scale).ceil() as u32);
            let mut pixels = tiny_skia::Pixmap::new(w.max(1), h.max(1)).ok_or("has no size")?;
            resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale), &mut pixels.as_mut());
            let dims = [pixels.width() as usize, pixels.height() as usize];
            Ok::<_, String>(ColorImage::from_rgba_premultiplied(dims, pixels.data()))
        };
        let full = fit(size, scale * OVERSAMPLE, max_side);
        Ok(Drawn { image: at(full)?, small: Some(at(full / OVERSAMPLE)?), size })
    }
}

/// The scale to draw `size` points at: `wanted`, or what keeps the longer
/// side within `max_side` pixels.
fn fit(size: Vec2, wanted: f32, max_side: usize) -> f32 {
    wanted.min(max_side as f32 / size.max_elem().max(1.0))
}

fn math(tex: &str, inline: bool) -> Result<String, String> {
    use ratex_types::math_style::MathStyle;
    if tex.len() > MAX_TEX {
        return Err(format!("too long to draw (over {} KB)", MAX_TEX / 1024));
    }
    let ast = ratex_parser::parser::parse(tex.trim()).map_err(|e| e.to_string())?;
    let options = ratex_layout::LayoutOptions::default()
        .with_style(if inline { MathStyle::Text } else { MathStyle::Display })
        .with_color(Color::parse(TEXT).unwrap_or(Color::WHITE));
    let placed = ratex_layout::layout(&ast, &options);
    ratex_layout::validate_layout(&placed).map_err(|e| e.to_string())?;
    let svg = ratex_svg::SvgOptions {
        font_size: TEX_SIZE,
        padding: if inline { 1.0 } else { 6.0 },
        stroke_width: 0.8,
        embed_glyphs: true,
        ..Default::default()
    };
    let list = ratex_layout::to_display_list(&placed);
    Ok(ratex_svg::render_to_svg_with_color_syntax(&list, &svg, ratex_svg::SvgColorSyntax::Rgb))
}

fn photo(path: &Path, scale: f32, max_side: usize) -> Result<Drawn, String> {
    let mut reader = image::ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(512 << 20);
    reader.limits(limits);
    let mut picture = reader.decode().map_err(|e| e.to_string())?;
    // Shown at its own pixel size, as an image viewer does.
    let size = vec2(picture.width() as f32, picture.height() as f32) / scale;
    if picture.width().max(picture.height()) as usize > max_side {
        picture = picture.thumbnail(max_side as u32, max_side as u32);
    }
    let rgba = picture.to_rgba8();
    let dims = [rgba.width() as usize, rgba.height() as usize];
    Ok(Drawn { image: ColorImage::from_rgba_unmultiplied(dims, rgba.as_raw()), small: None, size })
}

// The app's palette (`brand_visuals` in the root package).
pub const PAPER: Color32 = Color32::from_rgb(33, 37, 41);
const PAPER_HEX: &str = "#212529";
const TEXT: &str = "#e6e9ec";
const DARK_TEXT: &str = "#14171a";
const QUIET: &str = "#a3abb3";
const NODE: &str = "#2c3238";
const LINE: &str = "#7d8790";
const CLUSTER: &str = "#272c31";
const ACCENT: &str = "#00ffab";
/// Hues told apart on the dark paper, all light enough for dark text.
const SERIES: [&str; 8] =
    ["#4fd1a5", "#6fa8ff", "#f2b866", "#e58ac0", "#a994f0", "#62cbe0", "#ef8d7a", "#b5cc6a"];

fn legible_on(fill: &Color) -> &'static str {
    let light = 0.299 * fill.r + 0.587 * fill.g + 0.114 * fill.b;
    if light > 0.55 { DARK_TEXT } else { TEXT }
}

fn theme() -> mermaid::Theme {
    let own = |s: &str| s.to_string();
    let mut t = mermaid::Theme::dark();
    // The Thai faces come first because they hold Latin letters too, so one
    // face draws, and measures, a label that mixes both.
    t.font_family = own("Leelawadee UI, Noto Sans Thai, Segoe UI, Noto Sans, DejaVu Sans, sans-serif");
    t.background = own(PAPER_HEX);
    t.primary_color = own(NODE);
    t.primary_text_color = own(TEXT);
    t.primary_border_color = own(LINE);
    t.line_color = own(QUIET);
    t.secondary_color = own(CLUSTER);
    t.tertiary_color = own(CLUSTER);
    t.text_color = own(TEXT);
    t.edge_label_background = own(PAPER_HEX);
    t.cluster_background = own(CLUSTER);
    t.cluster_border = own("#495057");
    t.sequence_actor_fill = own(NODE);
    t.sequence_actor_border = own(LINE);
    t.sequence_actor_line = own("#495057");
    t.sequence_note_fill = own("#3a3524");
    t.sequence_note_border = own("#8a7a45");
    t.sequence_activation_fill = own("#495057");
    t.sequence_activation_border = own(LINE);
    t.git_colors = SERIES.map(own);
    t.git_inv_colors = SERIES.map(own);
    t.git_branch_label_colors = [DARK_TEXT; 8].map(own);
    t.git_commit_label_color = own(TEXT);
    t.git_commit_label_background = own(NODE);
    t.git_tag_label_color = own(TEXT);
    t.git_tag_label_background = own(NODE);
    t.git_tag_label_border = own(LINE);
    t.pie_colors = std::array::from_fn(|i| own(SERIES[i % SERIES.len()]));
    t.pie_title_text_size = 18.0;
    t.pie_title_text_color = own(TEXT);
    t.pie_section_text_size = 15.0;
    t.pie_section_text_color = own(DARK_TEXT);
    t.pie_legend_text_size = 15.0;
    t.pie_legend_text_color = own(TEXT);
    t.pie_stroke_color = own(PAPER_HEX);
    t.pie_outer_stroke_color = own(PAPER_HEX);
    t.pie_opacity = 1.0;
    t
}

/// The worker's stack: deep nesting in a figure recurses.
pub const STACK: usize = 64 << 20;

#[cfg(test)]
mod tests {
    use super::*;

    /// Draws on a stack like the worker's. With `PTERMINAL_PREVIEW_OUT` set
    /// to a folder, the pictures are also saved there to look at.
    fn draw_all(figures: Vec<(&'static str, Figure)>) -> Vec<(&'static str, Result<Drawn, String>)> {
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(move || {
                let r = Renderer::new();
                figures
                    .into_iter()
                    .map(|(name, f)| {
                        let drawn = r.draw(&f, 1.0, 4096);
                        if let (Some(dir), Ok(d)) = (std::env::var_os("PTERMINAL_PREVIEW_OUT"), &drawn) {
                            let [w, h] = d.image.size;
                            let px = d.image.pixels.iter().flat_map(|p| p.to_array()).collect();
                            let img = image::RgbaImage::from_raw(w as u32, h as u32, px).unwrap();
                            img.save(Path::new(&dir).join(format!("{name}.png"))).unwrap();
                        }
                        (name, drawn)
                    })
                    .collect()
            })
            .unwrap()
            .join()
            .unwrap()
    }

    #[test]
    fn every_common_diagram_kind_draws() {
        let kinds = [
            ("flow", "flowchart TD\nA[ผู้ใช้เปิดแอป] --> B{ล็อกอินแล้ว?}\nB -->|ใช่| C[หน้าแรก]\nB -->|ยัง| D[(ฐานข้อมูล)]\nsubgraph s [ระบบหลังบ้าน]\nD\nend\nstyle C fill:#ffeeaa\nclassDef hot fill:#d33\nclass A hot"),
            ("sequence", "sequenceDiagram\nparticipant U as ผู้ใช้\nU->>API: POST /login\nactivate API\nalt ถูก\nAPI-->>U: 200\nelse ผิด\nAPI-->>U: 401\nend\ndeactivate API\nNote over U,API: จบ"),
            ("class", "classDiagram\nTab <|-- AgentTab\nTab : +String title\nTab : +poll() bool"),
            ("state", "stateDiagram-v2\n[*] --> Idle\nIdle --> Working : prompt\nWorking --> Idle : stop"),
            ("er", "erDiagram\nCUSTOMER ||--o{ ORDER : places\nCUSTOMER {\nstring name\n}"),
            ("gantt", "gantt\ntitle แผนงาน\ndateFormat YYYY-MM-DD\nsection ออกแบบ\nร่าง :a1, 2026-01-01, 7d\nโค้ด :after a1, 14d"),
            ("pie", "pie title สัดส่วน\n\"แอป\" : 45\n\"เว็บ\" : 30\n\"อื่น ๆ\" : 25"),
            ("xy", "xychart-beta\ntitle \"ยอดขาย\"\nx-axis [ม.ค., ก.พ., มี.ค.]\ny-axis \"พันบาท\" 0 --> 100\nbar [30, 45, 80]\nline [30, 45, 80]"),
            ("git", "gitGraph\ncommit\nbranch dev\ncommit\ncheckout main\nmerge dev"),
            ("mind", "mindmap\n  root((pTerminal))\n    Terminal\n      ไทย\n    Agents"),
        ];
        for (name, drawn) in draw_all(kinds.map(|(n, s)| (n, Figure::Mermaid(s.into()))).to_vec()) {
            let d = drawn.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(d.size.min_elem() > 20.0, "{name} is {:?}", d.size);
            let inks: std::collections::HashSet<_> = d.image.pixels.iter().collect();
            assert!(inks.len() > 10, "{name} came out blank");
        }
    }

    #[test]
    fn bad_sources_report_an_error() {
        let deep = |open: &str, close: &str, n: usize| format!("{}x{}", open.repeat(n), close.repeat(n));
        let tex = |s: String| Figure::Math { tex: s, inline: false };
        let results = draw_all(vec![
            ("words", Figure::Mermaid("hello world".into())),
            ("empty", Figure::Mermaid(String::new())),
            ("long", Figure::Mermaid(format!("flowchart LR\n{}", "A-->B\n".repeat(20_000)))),
            ("tex", tex(r"\frac{1}{".into())),
            ("long tex", tex("x".repeat(MAX_TEX + 1))),
            ("not svg", Figure::Svg("<html/>".into())),
            ("no file", Figure::image("does-not-exist.png".into())),
        ]);
        for (name, r) in results {
            assert!(r.is_err_and(|e| !e.is_empty()), "{name} should fail");
        }
        // Only has to come back; whether it draws is up to the library.
        draw_all(vec![
            ("deep tex", tex(deep("{", "}", MAX_TEX / 2 - 1))),
            ("deep svg", Figure::Svg(format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'>{}</svg>",
                deep("<g>", "</g>", 7000)
            ))),
        ]);
    }

    #[test]
    fn math_and_images_draw_at_the_expected_size() {
        let dir = tempfile::tempdir().unwrap();
        let wide = dir.path().join("wide.png");
        image::RgbaImage::from_pixel(5000, 10, image::Rgba([255, 0, 0, 255])).save(&wide).unwrap();
        let secret = dir.path().join("secret.png");
        image::RgbaImage::from_pixel(8, 8, image::Rgba([255, 0, 0, 255])).save(&secret).unwrap();
        let link = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' width='8' height='8'>\
             <image width='8' height='8' xlink:href='{}'/></svg>",
            secret.display()
        );
        let r = draw_all(vec![
            ("math", Figure::Math { tex: r"\sum_{i=1}^{n} i = \frac{n(n+1)}{2}".into(), inline: false }),
            ("wide", Figure::image(wide)),
            ("link", Figure::Svg(link)),
        ]);
        let get = |i: usize| r[i].1.as_ref().unwrap_or_else(|e| panic!("{}: {e}", r[i].0));
        assert!(get(0).size.x > 60.0);
        assert_eq!(get(1).size, vec2(5000.0, 10.0));
        assert_eq!(get(1).image.size[0], 4096);
        assert_eq!(get(1).image.pixels[0], Color32::RED);
        assert!(get(2).image.pixels.iter().all(|p| *p == Color32::TRANSPARENT), "read a file named in an SVG");
    }
}
