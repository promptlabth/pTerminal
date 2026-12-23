//! The answers panel (F3): what the active tab's agent said last, with its
//! diagrams, math and diffs drawn.

use crate::app::PtApp;
use eframe::egui;
use pterminal_core::answers::Answers;
use pterminal_preview::{Block, Preview};
use std::path::PathBuf;
use std::time::SystemTime;

/// How many answers back the panel can page.
const RECENT: usize = 30;

#[derive(Default)]
pub struct AnswersPanel {
    pub open: bool,
    transcript: Option<Answers>,
    /// The transcript's time when it was last read.
    read_at: Option<SystemTime>,
    /// Oldest first.
    answers: Vec<String>,
    /// How many answers before the newest one is shown; 0 follows the newest.
    back: usize,
    /// The newest answer holds something the terminal can only show as source.
    pub has_figure: bool,
    preview: Preview,
}

impl AnswersPanel {
    /// Reads the transcript again if it is another one or has grown.
    fn sync(&mut self, transcript: Option<(PathBuf, Option<SystemTime>)>) {
        let current = self.transcript.as_ref().map(Answers::path);
        let same_session = current == transcript.as_ref().map(|(p, _)| p.as_path());
        let modified = transcript.as_ref().and_then(|(_, m)| *m);
        if same_session && modified == self.read_at {
            return;
        }
        self.read_at = modified;
        if !same_session {
            self.transcript = transcript.map(|(path, _)| Answers::new(path, RECENT));
        }
        let answers = self.transcript.as_mut().map(|t| {
            t.update();
            t.texts.clone()
        });
        self.replace(answers.unwrap_or_default(), same_session);
    }

    fn replace(&mut self, answers: Vec<String>, same_session: bool) {
        if answers == self.answers {
            return;
        }
        // An older answer being read stays put while new ones arrive.
        self.back = match self.shown() {
            Some(reading) if same_session && self.back > 0 => {
                answers.iter().rev().position(|a| a == reading).unwrap_or(0)
            }
            _ => 0,
        };
        self.has_figure = answers.last().is_some_and(|a| {
            pterminal_preview::markdown(a, None).iter().any(|b| !matches!(b, Block::Text(_)))
        });
        self.answers = answers;
        self.show_current();
    }

    fn shown(&self) -> Option<&String> {
        self.answers.iter().rev().nth(self.back)
    }

    fn show_current(&mut self) {
        let blocks = self.shown().map(|a| pterminal_preview::markdown(a, None)).unwrap_or_default();
        self.preview.set(blocks);
    }

    fn page(&mut self, back: usize) {
        self.back = back;
        self.show_current();
    }
}

impl PtApp {
    /// Call before the panels are laid out: the tab strip marks its button
    /// when the newest answer has something drawn to see.
    pub(crate) fn sync_answers(&mut self) {
        let transcript = self
            .workspaces
            .get(self.active_ws)
            .and_then(|w| w.tabs.get(w.active_tab))
            .and_then(|t| Some((t.transcript_path.clone()?, t.ctx_mtime)));
        self.answers.sync(transcript);
    }

    pub(crate) fn answers_ui(&mut self, ctx: &egui::Context) {
        if !self.answers.open {
            return;
        }
        let panel = &mut self.answers;
        egui::SidePanel::right("answers").default_width(460.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("answer");
                let count = panel.answers.len();
                if count > 0 {
                    if ui.add_enabled(panel.back + 1 < count, egui::Button::new("<")).clicked() {
                        panel.page(panel.back + 1);
                    }
                    ui.label(format!("{} / {count}", count - panel.back));
                    if ui.add_enabled(panel.back > 0, egui::Button::new(">")).clicked() {
                        panel.page(panel.back - 1);
                    }
                    if ui.button("copy").on_hover_text("copy this answer as markdown").clicked() {
                        if let Some(text) = panel.shown() {
                            ui.ctx().copy_text(text.clone());
                        }
                    }
                }
                if ui.button("close").on_hover_text("F3").clicked() {
                    panel.open = false;
                }
            });
            ui.separator();
            if panel.answers.is_empty() {
                ui.weak(
                    "Nothing to show yet. This panel draws what a Claude Code agent answers: \
                     Mermaid diagrams, math, diffs and tables.",
                );
                return;
            }
            // Each answer keeps its own scroll position.
            let id = egui::Id::new((panel.transcript.as_ref().map(Answers::path), panel.shown()));
            egui::ScrollArea::vertical().id_salt(id).auto_shrink(false).show(ui, |ui| {
                panel.preview.ui(ui, &mut self.figures);
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn the_newest_answer_is_followed_until_the_reader_pages_back() {
        let mut p = AnswersPanel::default();
        p.replace(said(&["a", "b"]), true);
        assert_eq!(p.shown().unwrap(), "b");
        p.replace(said(&["a", "b", "c"]), true);
        assert_eq!(p.shown().unwrap(), "c");
        p.page(1);
        p.replace(said(&["b", "c", "d"]), true);
        assert_eq!(p.shown().unwrap(), "b");
        p.replace(said(&["x", "b", "y"]), false);
        assert_eq!(p.shown().unwrap(), "y", "another session starts at its newest");
    }

    #[test]
    fn only_drawn_content_marks_the_button() {
        let mut p = AnswersPanel::default();
        p.replace(said(&["```mermaid\npie\n\"a\" : 1\n```", "plain"]), true);
        assert!(!p.has_figure);
        p.replace(said(&["plain", "see\n\n```mermaid\npie\n\"a\" : 1\n```"]), true);
        assert!(p.has_figure);
    }
}
