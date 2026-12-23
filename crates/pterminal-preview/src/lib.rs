//! Drawn previews: markdown with Mermaid diagrams, TeX math, diffs, SVG and
//! images. Everything is drawn in-process, with no browser and no network.
//!
//! [`doc`] splits a source into blocks, [`render`] turns one figure into
//! pixels, and [`view`] shows blocks, with the rendering on a worker thread.

mod doc;
mod render;
mod view;

pub use doc::{Block, Figure, FileKind, markdown};
pub use view::{Figures, Preview};
