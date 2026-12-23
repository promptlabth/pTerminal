//! PTY transport: spawning the child process, running alacritty's PTY
//! event loop on its own thread, forwarding its events to the app, and the
//! two things the app sends the other way — bytes and window-size changes.
//!
//! This is the ONLY module that talks to the child. It knows nothing about
//! what is on screen: the `Term` grid is handed to alacritty's `EventLoop`
//! (which parses the child's output into it) and never read here. The seam
//! to the grid model is exactly `SharedTerm` — the lock both the event loop
//! and the facade take — and nothing else, so either side can be replaced
//! (a different transport, an in-process fake for tests) without the other
//! noticing.
//!
//! Also owns the repaint policy for PTY output: how hard a terminal that
//! is or isn't on screen is allowed to drive the app loop (delta 4).

use crate::theme::TerminalTheme;
use alacritty_terminal::event::{Event, EventListener, Notify, OnResize, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, Msg, Notifier};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{ClipboardType, Term};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use std::borrow::Cow;
use std::io::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// The grid the event-loop thread writes into and the facade reads from.
/// The one thing the transport and the grid model share.
pub(super) type SharedTerm = Arc<FairMutex<Term<EventProxy>>>;

/// pTerminal delta: how often a terminal that is *not* on screen asks for a
/// repaint while its child is producing output. Long enough that a chatty
/// background tab costs ~nothing, short enough that its event channel keeps
/// getting drained and its exit is noticed promptly.
const HIDDEN_REPAINT_INTERVAL: Duration = Duration::from_millis(250);

/// alacritty's `EventListener`: the `Term` and the event loop report
/// through this into the channel the forwarding thread drains.
#[derive(Clone)]
pub struct EventProxy(mpsc::Sender<Event>);

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        let _ = self.0.send(event.clone());
    }
}

/// The listener a `Term` is built with, and the receiving end the
/// transport's forwarding thread will drain.
pub(super) fn event_channel() -> (EventProxy, mpsc::Receiver<Event>) {
    let (event_sender, event_receiver) = mpsc::channel();
    (EventProxy(event_sender), event_receiver)
}

/// The bytes answering a query the child sent the terminal (device
/// attributes, cursor position, private modes, colours), or `None` for an
/// event that asks nothing. A program left unanswered waits out its own
/// timeout or guesses.
fn query_reply(event: &Event, theme: &TerminalTheme) -> Option<Vec<u8>> {
    match event {
        Event::PtyWrite(text) => Some(text.clone().into_bytes()),
        Event::ColorRequest(index, format) => {
            // The cursor is drawn in the foreground colour (`view.rs`), and
            // the theme table has no slot of its own for it.
            let index = if *index == NamedColor::Cursor as usize {
                NamedColor::Foreground as usize
            } else {
                *index
            };
            let color = if index == NamedColor::Foreground as usize {
                Color::Named(NamedColor::Foreground)
            } else if index == NamedColor::Background as usize {
                Color::Named(NamedColor::Background)
            } else {
                Color::Indexed(u8::try_from(index).ok()?)
            };
            let c = theme.get_color(color);
            Some(format(Rgb { r: c.r(), g: c.g(), b: c.b() }).into_bytes())
        },
        _ => None,
    }
}

/// How the child is launched.
pub(super) fn pty_options(
    shell: String,
    args: Vec<String>,
    working_directory: Option<PathBuf>,
    env: Vec<(String, String)>,
) -> tty::Options {
    // pTerminal delta: `tty::Options::default()` leaves `escape_args` false, so on
    // Windows a multi-word arg (e.g. an agent's initial prompt) is written into the
    // child's command line with no quoting and the child sees only its first word —
    // reproduced live in Task 13's acceptance run (`cmd /c claude Reply with ...`
    // reached Claude Code as just `Reply`). Escaping is a no-op for single-word args,
    // so this is safe to always set.
    #[cfg(target_os = "windows")]
    let pty_config = tty::Options {
        shell: Some(tty::Shell::new(shell, args)),
        working_directory,
        escape_args: true,
        env: env.into_iter().collect(),
        ..tty::Options::default()
    };
    #[cfg(not(target_os = "windows"))]
    let pty_config = tty::Options {
        shell: Some(tty::Shell::new(shell, args)),
        working_directory,
        env: env.into_iter().collect(),
        ..tty::Options::default()
    };
    pty_config
}

/// A live child process behind alacritty's event loop. Dropping it shuts
/// the event loop (and with it the child's PTY) down.
pub(super) struct PtyTransport {
    notifier: Notifier,
    /// Every byte sent to the child, for tests of what a gesture types.
    #[cfg(test)]
    sent: std::sync::Mutex<Vec<u8>>,
}

impl PtyTransport {
    /// Spawns the child described by `options`, the event-loop thread that
    /// parses its output into `term`, and the forwarding thread that
    /// relays alacritty events to `pty_event_proxy_sender` tagged with
    /// `id`.
    ///
    /// pTerminal delta: `visible` is new. It is shared with the caller
    /// (`term::TabTerm`) and tells the PTY event forwarding thread whether
    /// this terminal is currently on screen — see the thread body below.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn(
        id: u64,
        app_context: egui::Context,
        pty_event_proxy_sender: Sender<(u64, Event)>,
        options: &tty::Options,
        initial_size: WindowSize,
        term: SharedTerm,
        event_proxy: EventProxy,
        event_receiver: mpsc::Receiver<Event>,
        visible: Arc<AtomicBool>,
    ) -> Result<Self> {
        let pty = tty::new(options, initial_size, id)?;
        let pty_event_loop = EventLoop::new(term, event_proxy, pty, false, false)?;
        let notifier = Notifier(pty_event_loop.channel());
        let pty_event_loop_sender = pty_event_loop.channel();
        let _pty_event_loop_thread = pty_event_loop.spawn();
        let replies = Notifier(pty_event_loop_sender);
        // pTerminal delta: upstream was `loop { if let Ok(event) = ..recv() { .. } }`,
        // which busy-spins forever once the channel closes, and panicked the thread
        // when the consumer went away. Both happen on every terminal close.
        let _pty_event_subscription = std::thread::Builder::new()
            .name(format!("pty_event_subscription_{}", id))
            .spawn(move || {
                let theme = TerminalTheme::default();
                while let Ok(event) = event_receiver.recv() {
                    // Answered here, not in `TabTerm::poll`: a hidden tab is
                    // polled only every `HIDDEN_REPAINT_INTERVAL`.
                    if let Some(reply) = query_reply(&event, &theme) {
                        replies.notify(reply);
                        continue;
                    }
                    if let Event::ClipboardStore(ClipboardType::Clipboard, text) = event {
                        if let Ok(mut clipboard) = arboard::Clipboard::new() {
                            let _ = clipboard.set_text(text);
                        }
                        continue;
                    }
                    if pty_event_proxy_sender.send((id, event.clone())).is_err() {
                        break;
                    }
                    // pTerminal delta: upstream requested an immediate repaint for
                    // every event, so one background tab printing output pinned the
                    // whole app at frame rate — and every frame deep-clones the
                    // *visible* terminal's grid in `sync()`. Off-screen terminals now
                    // only ask for a lazy repaint; that still wakes the app loop often
                    // enough to drain this channel (which is unbounded and carries
                    // owned payloads) and to notice the child exiting.
                    if visible.load(Ordering::Relaxed) {
                        app_context.request_repaint();
                    } else {
                        app_context.request_repaint_after(HIDDEN_REPAINT_INTERVAL);
                    }
                    if let Event::Exit = event {
                        break;
                    }
                }
            })?;
        Ok(Self {
            notifier,
            #[cfg(test)]
            sent: Default::default(),
        })
    }

    /// Bytes for the child's stdin.
    pub(super) fn write<I: Into<Cow<'static, [u8]>>>(&self, input: I) {
        let input = input.into();
        #[cfg(test)]
        self.sent.lock().unwrap().extend_from_slice(&input);
        self.notifier.notify(input);
    }

    #[cfg(test)]
    pub(super) fn take_sent(&self) -> Vec<u8> {
        std::mem::take(&mut self.sent.lock().unwrap())
    }

    /// Tells the child its window changed (SIGWINCH / ConPTY resize).
    pub(super) fn resize(&mut self, size: WindowSize) {
        self.notifier.on_resize(size);
    }
}

impl Drop for PtyTransport {
    fn drop(&mut self) {
        let _ = self.notifier.0.send(Msg::Shutdown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::term::{test::TermSize, Config};
    use alacritty_terminal::vte::ansi::Processor;

    /// What the terminal writes back when a program prints `query`.
    fn answers(query: &str) -> String {
        let (proxy, events) = event_channel();
        let mut term = Term::new(Config::default(), &TermSize::new(80, 24), proxy);
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new().advance(&mut term, query.as_bytes());
        let theme = TerminalTheme::default();
        let bytes: Vec<u8> = events.try_iter().filter_map(|e| query_reply(&e, &theme)).flatten().collect();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn queries_programs_send_are_answered() {
        assert_eq!(answers("\x1b[c"), "\x1b[?6c");
        assert_eq!(answers("ab\x1b[6n"), "\x1b[1;3R");
        assert_eq!(answers("\x1b[?2004h\x1b[?2004$p"), "\x1b[?2004;1$y");
    }

    #[test]
    fn colour_queries_report_the_colours_on_screen() {
        assert_eq!(answers("\x1b]11;?\x07"), "\x1b]11;rgb:1a1a/1d1d/2121\x07");
        assert_eq!(answers("\x1b]10;?\x07"), "\x1b]10;rgb:d8d8/d8d8/d8d8\x07");
        assert_eq!(answers("\x1b]4;1;?\x07"), "\x1b]4;1;rgb:acac/4242/4242\x07");
    }

    #[test]
    fn plain_output_is_not_answered() {
        assert_eq!(answers("hello\r\n\x1b[31mred"), "");
    }
}
