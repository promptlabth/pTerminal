//! Splitting a source into blocks: runs of markdown text, and figures.

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What is drawn as one picture. Also the key its picture is cached under.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Figure {
    Mermaid(String),
    Svg(String),
    Math { tex: String, inline: bool },
    /// The time is part of the key, so a rewritten file is drawn again.
    Image(PathBuf, Option<SystemTime>),
}

impl Figure {
    pub fn image(path: PathBuf) -> Self {
        let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        Self::Image(path, modified)
    }

    /// The text it is drawn from, if it is drawn from text.
    pub fn source(&self) -> Option<&str> {
        match self {
            Self::Mermaid(s) | Self::Svg(s) | Self::Math { tex: s, .. } => Some(s),
            Self::Image(..) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Text(String),
    Diff(String),
    Figure(Figure),
}

/// The files that have a drawn view, by extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Markdown,
    Mermaid,
    Svg,
    Diff,
    /// Has no text to edit.
    Image,
}

impl FileKind {
    pub fn of(path: &Path) -> Option<Self> {
        Some(match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "md" | "markdown" => Self::Markdown,
            "mmd" | "mermaid" => Self::Mermaid,
            "svg" => Self::Svg,
            "diff" | "patch" => Self::Diff,
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" => Self::Image,
            _ => return None,
        })
    }

    pub fn blocks(self, path: &Path, text: &str) -> Vec<Block> {
        match self {
            Self::Markdown => markdown(text, path.parent()),
            Self::Mermaid => vec![Block::Figure(Figure::Mermaid(text.to_string()))],
            Self::Svg => vec![Block::Figure(Figure::Svg(text.to_string()))],
            Self::Diff => vec![Block::Diff(text.to_string())],
            Self::Image => vec![Block::Figure(Figure::image(path.to_path_buf()))],
        }
    }
}

/// Text blocks are cut at the first top-level element past this size, so that
/// a long document only lays out what is on screen.
const TEXT_BLOCK: usize = 1500;

/// Nesting the text view can recurse into without endangering the stack.
const MAX_DEPTH: usize = 32;

/// `base` is the folder relative image paths start from; without it no image
/// is read from disk.
pub fn markdown(source: &str, base: Option<&Path>) -> Vec<Block> {
    // The view turns the same options on.
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_MATH;
    let mut parser = Parser::new_ext(source, options).into_offset_iter();
    let mut elements: Vec<(Range<usize>, Option<Block>)> = Vec::new();
    // Where an image's `!` stands: without it the image is a plain link.
    let mut bangs = Vec::new();
    let (mut depth, mut deepest) = (0usize, 0usize);
    let mut fence: Option<(String, String)> = None;
    let mut pictures = Pictures::default();
    while let Some((event, range)) = parser.next() {
        if depth == 0 {
            elements.push((range.clone(), None));
            pictures = Pictures::default();
        }
        match event {
            Event::Start(tag) => {
                match tag {
                    Tag::CodeBlock(CodeBlockKind::Fenced(info)) if depth == 0 => {
                        let lang = info.split([' ', ',', '{']).next().unwrap_or_default();
                        fence = Some((lang.to_ascii_lowercase(), String::new()));
                    }
                    Tag::Image { dest_url, .. } => {
                        bangs.push(range.start);
                        pictures.found.extend(local_image(&dest_url, base));
                        pictures.total += 1;
                        pictures.open = true;
                    }
                    Tag::Paragraph => {}
                    _ => pictures.other = true,
                }
                depth += 1;
                deepest = deepest.max(depth);
            }
            Event::End(tag) => {
                depth = depth.saturating_sub(1);
                if matches!(tag, TagEnd::Image) {
                    pictures.open = false;
                }
                if depth == 0 {
                    let block = match fence.take() {
                        Some((lang, body)) => fenced(&lang, body).map(|b| vec![b]),
                        None => pictures.alone(),
                    };
                    if let Some(blocks) = block {
                        elements.pop();
                        elements.extend(blocks.into_iter().map(|b| (range.clone(), Some(b))));
                    }
                }
            }
            Event::Text(text) => match &mut fence {
                Some((_, body)) => body.push_str(&text),
                None => pictures.other |= !pictures.open && !text.trim().is_empty(),
            },
            Event::SoftBreak | Event::HardBreak => {}
            _ => pictures.other = true,
        }
    }
    if deepest > MAX_DEPTH {
        return vec![Block::Diff(source.to_string())];
    }

    // Each text block is parsed on its own, so each needs the definitions.
    let definitions: String = parser
        .reference_definitions()
        .iter()
        .map(|(label, def)| format!("\n[{label}]: <{}>", def.dest))
        .collect();
    let mut blocks = Vec::new();
    let mut text: Option<Range<usize>> = None;
    let flush = |text: &mut Option<Range<usize>>, blocks: &mut Vec<Block>| {
        let Some(range) = text.take() else { return };
        let mut out = String::with_capacity(range.len() + definitions.len() + 1);
        let mut from = range.start;
        for &bang in bangs.iter().filter(|b| range.contains(*b)) {
            out.push_str(&source[from..bang]);
            from = bang + 1;
        }
        out.push_str(&source[from..range.end]);
        if !definitions.is_empty() {
            out.push('\n');
            out.push_str(&definitions);
        }
        blocks.push(Block::Text(out));
    };
    for (range, block) in elements {
        match block {
            Some(block) => {
                flush(&mut text, &mut blocks);
                blocks.push(block);
            }
            None => {
                let start = text.as_ref().map_or(range.start, |t| t.start);
                text = Some(start..range.end.max(start));
                if range.end.saturating_sub(start) >= TEXT_BLOCK {
                    flush(&mut text, &mut blocks);
                }
            }
        }
    }
    flush(&mut text, &mut blocks);
    blocks
}

/// The images of the current top-level element, and whether it is made of
/// nothing else.
#[derive(Default)]
struct Pictures {
    found: Vec<PathBuf>,
    total: usize,
    open: bool,
    other: bool,
}

impl Pictures {
    fn alone(&mut self) -> Option<Vec<Block>> {
        let all_local = !self.other && self.total > 0 && self.found.len() == self.total;
        all_local.then(|| {
            std::mem::take(&mut self.found).into_iter().map(|p| Block::Figure(Figure::image(p))).collect()
        })
    }
}

fn local_image(url: &str, base: Option<&Path>) -> Option<PathBuf> {
    let base = base?;
    // A UNC path would make Windows contact the server it names.
    if url.contains("://") || url.starts_with("data:") || url.starts_with("//") || url.starts_with("\\\\") {
        return None;
    }
    let path = base.join(url.split(['?', '#']).next()?.replace("%20", " "));
    (matches!(FileKind::of(&path), Some(FileKind::Image | FileKind::Svg)) && path.is_file()).then_some(path)
}

fn fenced(lang: &str, body: String) -> Option<Block> {
    Some(match lang {
        "mermaid" | "mmd" => Block::Figure(Figure::Mermaid(body)),
        "svg" => Block::Figure(Figure::Svg(body)),
        "math" | "latex" | "tex" | "katex" => Block::Figure(Figure::Math { tex: body, inline: false }),
        "diff" | "patch" => Block::Diff(body),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(b: &Block) -> &str {
        match b {
            Block::Text(t) => t,
            other => panic!("not text: {other:?}"),
        }
    }

    #[test]
    fn figures_are_cut_out_and_the_text_around_them_kept() {
        let blocks = markdown(
            "ก่อน\n\n```mermaid\nflowchart LR\nA-->B\n```\n\nกลาง\n\n```diff\n-a\n+b\n```\n```rust\nfn x() {}\n```\n",
            None,
        );
        assert_eq!(blocks.len(), 5, "{blocks:#?}");
        assert_eq!(text(&blocks[0]).trim(), "ก่อน");
        assert_eq!(blocks[1], Block::Figure(Figure::Mermaid("flowchart LR\nA-->B\n".into())));
        assert_eq!(text(&blocks[2]).trim(), "กลาง");
        assert_eq!(blocks[3], Block::Diff("-a\n+b\n".into()));
        assert!(text(&blocks[4]).contains("```rust"));
    }

    #[test]
    fn long_text_is_cut_between_elements_and_keeps_its_link_definitions() {
        let para = "คำ [ลิงก์][a] ".repeat(30);
        let source = format!("{}\n[a]: https://example.com\n", format!("{para}\n\n").repeat(10));
        let blocks = markdown(&source, None);
        assert!(blocks.len() > 1);
        for b in &blocks {
            assert!(text(b).contains("[a]: <https://example.com>"));
        }
        assert_eq!(blocks.iter().map(|b| text(b).matches("ลิงก์").count()).sum::<usize>(), 300);
    }

    #[test]
    fn only_a_local_image_standing_alone_becomes_a_figure() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a b.png"), "x").unwrap();
        let read = |s: &str| markdown(s, Some(dir.path()));
        assert!(matches!(&read("![x](a%20b.png)")[..], [Block::Figure(Figure::Image(..))]));
        assert_eq!(text(&read("see ![x](a%20b.png)")[0]), "see [x](a%20b.png)");
        for other in ["![x](https://e.com/a.png)", "![x](missing.png)", "![x](//srv/a.png)", "![x](\\\\\\\\srv/a.png)"] {
            assert!(matches!(&read(other)[..], [Block::Text(t)] if t.starts_with("[x]")), "{other}");
        }
        assert!(matches!(&markdown("![x](a%20b.png)", None)[..], [Block::Text(_)]));
    }

    #[test]
    fn nesting_too_deep_to_lay_out_is_shown_as_source() {
        let deep = format!("{}x", "> ".repeat(5000));
        assert_eq!(markdown(&deep, None), vec![Block::Diff(deep.clone())]);
    }
}
