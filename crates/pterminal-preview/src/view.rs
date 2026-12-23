//! Showing blocks. Text is laid out by egui; figures are textures drawn on a
//! worker thread and kept while they are on screen.

use crate::doc::{Block, Figure};
use crate::render::{self, Drawn, Renderer};
use egui::{Color32, RichText, TextureHandle, Vec2};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};

/// A picture not shown for this long is dropped from memory.
const KEEP_SECS: f64 = 20.0;

/// For pictures. On line art the mipmaps blur.
const SMOOTH: egui::TextureOptions =
    egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear));

/// Brighter than the app's labels: this is text to read, not to glance at.
const TEXT: Color32 = Color32::from_rgb(222, 226, 230);

enum State {
    Drawing,
    Ready { texture: TextureHandle, small: Option<TextureHandle>, size: Vec2 },
    Failed(String),
}

struct Slot {
    state: State,
    last_shown: f64,
}

struct Job {
    figure: Figure,
    scale: f32,
    max_side: usize,
}

struct Worker {
    jobs: Sender<Job>,
    done: Receiver<(Figure, Result<Drawn, String>)>,
}

/// The pictures of every preview, and the one opened large.
#[derive(Default)]
pub struct Figures {
    /// Started by the first figure, so a session without one loads no fonts.
    worker: Option<Worker>,
    slots: HashMap<Figure, Slot>,
    zoomed: Option<(Figure, egui::Rect)>,
}

impl Figures {
    /// Takes in what the worker finished and forgets what is no longer
    /// shown. Call once per frame.
    pub fn poll(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        while let Some((figure, drawn)) = self.worker.as_ref().and_then(|w| w.done.try_recv().ok()) {
            let Some(slot) = self.slots.get_mut(&figure) else { continue };
            slot.last_shown = now;
            slot.state = match drawn {
                Ok(Drawn { image, small, size }) => {
                    let options = if small.is_some() { egui::TextureOptions::LINEAR } else { SMOOTH };
                    State::Ready {
                        texture: ctx.load_texture("figure", image, options),
                        small: small.map(|s| ctx.load_texture("small figure", s, options)),
                        size,
                    }
                }
                Err(e) => State::Failed(e),
            };
        }
        // One still being drawn stays, or it would be asked for again.
        self.slots.retain(|_, s| matches!(s.state, State::Drawing) || now - s.last_shown < KEEP_SECS);
    }

    /// Whether a figure is open large and owns the keyboard.
    pub fn is_zoomed(&self) -> bool {
        self.zoomed.is_some()
    }

    fn get(&mut self, ctx: &egui::Context, figure: &Figure) -> &State {
        let now = ctx.input(|i| i.time);
        if !self.slots.contains_key(figure) {
            let job = Job {
                figure: figure.clone(),
                scale: ctx.pixels_per_point(),
                max_side: ctx.input(|i| i.max_texture_side).min(4096),
            };
            let worker = self.worker.get_or_insert_with(|| start(ctx.clone()));
            let state = match worker.jobs.send(job) {
                Ok(()) => State::Drawing,
                Err(_) => State::Failed("the drawing thread has stopped".into()),
            };
            self.slots.insert(figure.clone(), Slot { state, last_shown: now });
        }
        let slot = self.slots.get_mut(figure).expect("inserted above");
        slot.last_shown = now;
        &slot.state
    }

    /// Draws `figure`, no wider than the space there is.
    fn show(&mut self, ui: &mut egui::Ui, figure: &Figure) {
        let ctx = ui.ctx().clone();
        let inline = matches!(figure, Figure::Math { inline: true, .. });
        let mut open = false;
        match self.get(&ctx, figure) {
            State::Drawing if inline => drop(ui.weak("...")),
            State::Drawing => drop(ui.weak("drawing...")),
            State::Failed(e) => {
                if !inline {
                    ui.colored_label(Color32::from_rgb(255, 170, 40), format!("could not draw this: {e}"));
                }
                match figure.source() {
                    Some(source) => drop(ui.label(RichText::new(source).code())),
                    None => {}
                }
            }
            State::Ready { texture, small, size } => {
                let shrink = (ui.available_width() / size.x).min(1.0);
                let texture = small.as_ref().filter(|_| shrink < 0.75).unwrap_or(texture);
                let image = egui::Image::new((texture.id(), *size * shrink));
                if inline {
                    ui.add(image);
                } else {
                    let resp = ui
                        .add(image.sense(egui::Sense::click()))
                        .on_hover_cursor(egui::CursorIcon::ZoomIn)
                        .on_hover_text("click to enlarge");
                    open = resp.clicked();
                    if let Some(source) = figure.source() {
                        resp.context_menu(|ui| {
                            if ui.button("Copy source").clicked() {
                                ui.ctx().copy_text(source.to_string());
                                ui.close_menu();
                            }
                        });
                    }
                }
            }
        }
        if open {
            self.zoomed = Some((figure.clone(), egui::Rect::ZERO));
        }
    }

    /// The enlarged figure, over the whole window: drag to move, scroll or
    /// pinch to zoom, Esc to close. Call after everything else is drawn.
    pub fn show_zoomed(&mut self, ctx: &egui::Context) {
        let Some((figure, mut view)) = self.zoomed.take() else { return };
        let screen = ctx.screen_rect();
        let mut close = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        egui::Area::new("zoomed figure".into())
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                ui.set_min_size(screen.size());
                ui.painter().rect_filled(screen, 0.0, render::PAPER);
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    close |= ui.button("Close (Esc)").clicked();
                    if ui.button("Fit").clicked() {
                        view = egui::Rect::ZERO;
                    }
                    ui.weak("drag to move, Ctrl+scroll to zoom");
                });
                if let State::Ready { texture, size, .. } = self.get(ctx, &figure) {
                    let (id, size) = (texture.id(), *size);
                    egui::Scene::new().zoom_range(0.05..=8.0).show(ui, &mut view, |ui| {
                        ui.add(egui::Image::new((id, size)));
                    });
                }
            });
        if !close {
            self.zoomed = Some((figure, view));
        }
    }
}

fn start(ctx: egui::Context) -> Worker {
    let (jobs, todo) = channel::<Job>();
    let (finished, done) = channel();
    let run = move || {
        let renderer = Renderer::new();
        for job in todo {
            // A library's panic over an odd source costs that figure only.
            let drawn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                renderer.draw(&job.figure, job.scale, job.max_side)
            }))
            .unwrap_or_else(|_| Err("the renderer failed on this source".into()));
            if finished.send((job.figure, drawn)).is_err() {
                return;
            }
            ctx.request_repaint();
        }
    };
    // If it cannot start, `todo` is dropped and the first send reports it.
    let _ = std::thread::Builder::new()
        .name(pterminal_core::crash::CONTAINED_THREAD.into())
        .stack_size(render::STACK)
        .spawn(run);
    Worker { jobs, done }
}

/// One document on screen.
#[derive(Default)]
pub struct Preview {
    blocks: Vec<Block>,
    /// Each block's height when it was last laid out, at `width`.
    heights: Vec<Option<f32>>,
    width: f32,
    text: CommonMarkCache,
}

impl Preview {
    pub fn set(&mut self, blocks: Vec<Block>) {
        if blocks != self.blocks {
            self.heights = vec![None; blocks.len()];
            self.blocks = blocks;
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, figures: &mut Figures) {
        ui.visuals_mut().widgets.noninteractive.fg_stroke.color = TEXT;
        let width = ui.available_width();
        if width != self.width {
            self.width = width;
            self.heights.fill(None);
        }
        // The text view wants its math callback `'static`, so for the length
        // of this call the figures move into something it can own a share of.
        let owner = figures;
        let figures = Rc::new(RefCell::new(std::mem::take(owner)));
        let in_text = figures.clone();
        let math = move |ui: &mut egui::Ui, tex: &str, inline: bool| {
            in_text.borrow_mut().show(ui, &Figure::Math { tex: tex.to_string(), inline });
        };
        for (i, block) in self.blocks.iter().enumerate() {
            // Off screen, a block whose height is known only takes its space.
            if let Some(height) = self.heights[i] {
                let rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width, height));
                if !ui.is_rect_visible(rect) {
                    ui.allocate_space(rect.size());
                    continue;
                }
            }
            let settled = match block {
                Block::Figure(f) => !matches!(figures.borrow_mut().get(ui.ctx(), f), State::Drawing),
                _ => true,
            };
            let shown = ui.push_id(i, |ui| {
                ui.set_width(width);
                match block {
                    Block::Text(text) => {
                        CommonMarkViewer::new().render_math_fn(Some(&math)).show(ui, &mut self.text, text);
                    }
                    Block::Diff(text) => diff(ui, text),
                    Block::Figure(figure) => figures.borrow_mut().show(ui, figure),
                }
            });
            self.heights[i] = settled.then(|| shown.response.rect.height());
        }
        *owner = figures.take();
    }
}

fn diff(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new().fill(ui.visuals().extreme_bg_color).inner_margin(6).show(ui, |ui| {
        egui::ScrollArea::horizontal().show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let row = ui.text_style_height(&egui::TextStyle::Monospace);
            let plain = ui.visuals().text_color();
            for line in text.lines() {
                // A patch can have many thousand lines.
                let rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(1.0, row));
                if !ui.is_rect_visible(rect) {
                    ui.allocate_space(rect.size());
                    continue;
                }
                let color = line_color(line).unwrap_or(plain);
                ui.add(egui::Label::new(RichText::new(line).monospace().color(color)).extend());
            }
        });
    });
}

fn line_color(line: &str) -> Option<Color32> {
    match line.as_bytes().first()? {
        _ if line.starts_with("+++") || line.starts_with("---") => Some(Color32::from_rgb(163, 171, 179)),
        b'+' => Some(Color32::from_rgb(110, 220, 150)),
        b'-' => Some(Color32::from_rgb(245, 125, 125)),
        b'@' => Some(Color32::from_rgb(125, 180, 250)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ctx: &egui::Context, time: f64, mut add: impl FnMut(&mut egui::Ui)) {
        let input = egui::RawInput {
            time: Some(time),
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 400.0))),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| add(ui));
        });
    }

    #[test]
    fn figures_are_drawn_in_the_background_and_dropped_when_out_of_sight() {
        let ctx = egui::Context::default();
        let (mut figures, mut preview) = (Figures::default(), Preview::default());
        preview.set(crate::markdown("$x^2$ text\n\n```mermaid\npie\n\"a\" : 1\n```\n```mermaid\nnope\n```\n", None));
        let start = std::time::Instant::now();
        loop {
            frame(&ctx, 1.0, |ui| {
                figures.poll(ui.ctx());
                preview.ui(ui, &mut figures);
            });
            if figures.slots.len() == 3 && figures.slots.values().all(|s| !matches!(s.state, State::Drawing)) {
                break;
            }
            assert!(start.elapsed().as_secs() < 60, "never finished");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let failed = figures.slots.values().filter(|s| matches!(s.state, State::Failed(_))).count();
        assert_eq!(failed, 1, "only the diagram that is not one");

        frame(&ctx, 1.0 + KEEP_SECS + 1.0, |ui| figures.poll(ui.ctx()));
        assert!(figures.slots.is_empty());
    }

    #[test]
    fn a_long_document_lays_out_only_what_is_visible() {
        let ctx = egui::Context::default();
        let (mut figures, mut preview) = (Figures::default(), Preview::default());
        preview.set(crate::markdown(&"some words in a paragraph\n\n".repeat(20_000), None));
        let mut show = |t| {
            let start = std::time::Instant::now();
            frame(&ctx, t, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| preview.ui(ui, &mut figures));
            });
            start.elapsed()
        };
        let first = show(1.0);
        show(2.0);
        let later = show(3.0);
        assert!(later * 5 < first, "first frame {first:?}, a later one {later:?}");
    }
}
