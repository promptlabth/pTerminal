//! Inter-agent message delivery and the per-workspace roster file, split
//! out of `app.rs` in A1 step 5: `deliver_messages` (reads a workspace's
//! `messages.jsonl` forward from its `msg_offset`, resolves each target
//! through `messages::resolve_target` and queues the text for the right
//! tab), the per-frame follow-ups `drain_events` calls —
//! `retry_partial_deliveries` for a trailing half-written line,
//! `type_queued_messages`, which types the next message into a tab's PTY, and
//! `flush_pending_submit` for the deferred Enter that makes a delivery
//! actually submit — and `maintain_roster`, which keeps every workspace's
//! `.pterminal/agents.json` in step with its live agent tabs.
//!
//! **When a message waits.** A tab's messages stay queued, in order, while
//! the tab needs an answer from the user (the Enter could approve a
//! permission dialog) and while the user has unsent text in it (the message
//! would be glued onto it); both are checked again right before the Enter.
//! The first wait has no limit. The second ends [`DRAFT_HOLD`] after the
//! last keystroke, because "unsent text" is a guess (`pterminal_term::Draft`)
//! that can be wrong.
//!
//! Owns `message_queue`, `pending_submit`, `partial_pending` and `roster_written`, and is
//! the only writer of `Workspace::msg_offset` (advanced, then
//! `persist`ed, once per consumed batch — see `PERSIST_DEBOUNCE` for why
//! a burst of those persists is cheap). It writes into tabs' PTYs
//! (`TabTerm::write_input`) and sets `error` for undeliverable or
//! malformed messages; it reads `workspaces` to build the egui-free view
//! `resolve_target` needs and asks `orchestrator_index` (orchestrator.rs)
//! where the reserved workspace is. It must not spawn, respawn or close
//! tabs, and must not touch the watcher: which workspace's file changed
//! is `drain_events`' (events.rs) business, and it calls in here with the
//! index.

use crate::app::PtApp;
use crate::hooks::AgentStatus;
use crate::messages;
use crate::shared_ctx;
use crate::state::QueuedMessage;
use crate::term::{Tab, TabKind};
use eframe::egui;
use std::time::Instant;

/// How long after a delivered message's text is typed into a tab's PTY the
/// deferred Enter is sent, and the repaint cadence used to get there. Long
/// enough to land in its own PTY write burst (so `claude` sees a keystroke,
/// not part of a paste), short enough to feel instant. See
/// [`PtApp::pending_submit`].
pub(crate) const SUBMIT_DELAY: std::time::Duration = std::time::Duration::from_millis(150);

/// How long after the user's last keystroke their unsent text holds messages
/// back: long enough to think in the middle of a sentence, short enough that
/// a wrong guess about the draft only delays a message.
pub(crate) const DRAFT_HOLD: std::time::Duration = std::time::Duration::from_secs(120);

fn draft_holds(since: Option<Instant>, now: Instant) -> bool {
    since.is_some_and(|t| now.saturating_duration_since(t) < DRAFT_HOLD)
}

/// What `tab`'s messages are waiting for, or `None` when one can be typed.
pub(crate) fn hold_reason(tab: &Tab) -> Option<&'static str> {
    if tab.status == AgentStatus::NeedsYou {
        Some("you answer the agent")
    } else if draft_holds(tab.term.draft().since(), Instant::now()) {
        Some("you send or clear what you typed")
    } else {
        None
    }
}

/// How many of `tab_id`'s messages are waiting, not counting one whose Enter
/// is merely [`SUBMIT_DELAY`] away.
pub(crate) fn held_count(queue: &[QueuedMessage], pending: &[(u64, Instant)], tab_id: u64) -> usize {
    let now = Instant::now();
    let submitting = pending.iter().any(|&(id, due)| id == tab_id && due > now);
    queue.iter().filter(|m| m.tab_id == tab_id && !(m.typed && submitting)).count()
}

fn can_receive(tab: &Tab) -> bool {
    tab.missing_dir.is_none() && tab.status != AgentStatus::Exited && tab.term.exited().is_none()
}

impl PtApp {
    fn queue_message(&mut self, tab_id: u64, text: String) {
        self.message_queue.push(QueuedMessage { tab_id, text, typed: false, not_before: None });
    }

    /// Types the next queued message into every tab that can take one and
    /// queues its Enter. A message for an exited tab waits for a restart; one
    /// for a closed tab is dropped with a notice.
    pub(crate) fn type_queued_messages(&mut self) {
        if self.message_queue.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut seen = std::collections::HashSet::new();
        let mut closed = std::collections::HashSet::new();
        for m in &mut self.message_queue {
            if !seen.insert(m.tab_id) || self.pending_submit.iter().any(|(id, _)| *id == m.tab_id) {
                continue;
            }
            // Typed but no Enter pending: the child it was typed into is gone.
            m.typed = false;
            let Some(tab) = self.workspaces.iter_mut().flat_map(|w| &mut w.tabs).find(|t| t.id == m.tab_id) else {
                closed.insert(m.tab_id);
                continue;
            };
            if !can_receive(tab) || hold_reason(tab).is_some() || m.not_before.is_some_and(|t| t > now) {
                continue;
            }
            tab.term.write_input(&m.text);
            m.typed = true;
            self.pending_submit.push((m.tab_id, Instant::now() + SUBMIT_DELAY));
        }
        if !closed.is_empty() {
            let before = self.message_queue.len();
            self.message_queue.retain(|m| !closed.contains(&m.tab_id));
            let dropped = before - self.message_queue.len();
            self.error.get_or_insert(format!("{dropped} held message(s) dropped: the agent's tab was closed"));
            self.persist();
        }
    }

    /// The message in `tab_id`'s input box has been sent. The next one waits
    /// [`SUBMIT_DELAY`], or its text would share a burst with this Enter.
    fn message_sent(&mut self, tab_id: u64) {
        let Some(i) = self.message_queue.iter().position(|m| m.tab_id == tab_id && m.typed) else { return };
        self.message_queue.remove(i);
        self.delay_messages(tab_id);
        self.persist();
    }

    fn delay_messages(&mut self, tab_id: u64) {
        let settled = Instant::now() + SUBMIT_DELAY;
        for m in self.message_queue.iter_mut().filter(|m| m.tab_id == tab_id) {
            m.not_before = Some(settled);
        }
    }

    /// The user pressed Enter in `tab_id`. When it did not answer a dialog
    /// (`answering`) and a message was waiting in the input box, that Enter
    /// sent the message, and ours would be one too many.
    pub(crate) fn user_pressed_enter(&mut self, tab_id: u64, answering: bool) {
        self.delay_messages(tab_id);
        let now = Instant::now();
        if answering {
            for (_, due) in self.pending_submit.iter_mut().filter(|(id, _)| *id == tab_id) {
                *due = (*due).max(now + SUBMIT_DELAY);
            }
            return;
        }
        let before = self.pending_submit.len();
        self.pending_submit.retain(|&(id, due)| id != tab_id || due > now);
        if self.pending_submit.len() != before {
            self.message_sent(tab_id);
        }
    }

    /// Step 7 (continued): retries delivery for every workspace whose last
    /// `deliver_messages` call left a trailing partial line unconsumed
    /// (`partial_pending`), even without a fresh watcher event this frame.
    /// Called once per frame by `drain_events`, right after the watcher
    /// events and before the PID claim — the slot the block occupied
    /// inline before A1 step 5 extracted it; see the comment at that call.
    pub(crate) fn retry_partial_deliveries(&mut self) {
        if !self.partial_pending.is_empty() {
            let pending: Vec<usize> = self.partial_pending.iter().copied().collect();
            for ws_idx in pending {
                self.deliver_messages(ws_idx);
            }
        }
    }

    /// FINAL-REVIEW FINDING 1: writes the deferred submit Enter for every
    /// `pending_submit` entry whose `due` has passed — as its own PTY burst,
    /// which is the whole point (see [`PtApp::pending_submit`]'s docs) —
    /// keeps an entry waiting when [`hold_reason`] appeared since the text
    /// was typed, drops entries whose tab is gone or exited, and keeps the app awake
    /// until the queue drains. Called once per frame by `drain_events`,
    /// and it MUST stay after the poll loop there: `exited()`/`status` have
    /// to be this frame's values so an Enter is never written into a child
    /// that died in the meantime. That ordering invariant is documented at
    /// the call site, which is the one place it can be enforced.
    pub(crate) fn flush_pending_submit(&mut self, ctx: &egui::Context) {
        if !self.pending_submit.is_empty() {
            let now = std::time::Instant::now();
            let mut still_pending: Vec<(u64, std::time::Instant)> = Vec::new();
            let mut sent: Vec<u64> = Vec::new();
            for (tab_id, due) in std::mem::take(&mut self.pending_submit) {
                if due > now {
                    still_pending.push((tab_id, due));
                    continue;
                }
                // Tab ids are unique app-wide (one `next_tab_id` counter), so
                // the first match in any workspace is the right one. A tab
                // that has been closed, or whose child has exited, silently
                // drops its pending Enter — there is nothing left to submit
                // to, and writing into a dead PTY is a no-op at best.
                for ws in &mut self.workspaces {
                    if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if can_receive(tab) {
                            if hold_reason(tab).is_some() {
                                still_pending.push((tab_id, due));
                                break;
                            }
                            tab.term.write_input("\r");
                            sent.push(tab_id);
                            // Same rule as a hand-typed Enter in `ui.rs`:
                            // a provider that only reports turn completion
                            // (Codex) can't flip itself to Working, so the
                            // stale pre-submit status is reset here instead.
                            if let Some(status) = tab.provider.status_on_enter() {
                                tab.status = status;
                            }
                        }
                        break;
                    }
                }
            }
            self.pending_submit = still_pending;
            for tab_id in sent {
                self.message_sent(tab_id);
            }
            // Keep the app awake until the queue drains: `update`'s heartbeat
            // is 500 ms, which would stretch a 150 ms submit delay more than
            // three-fold and make delivery feel (and, for a mid-task agent,
            // behave) laggy.
            if let Some(soonest) =
                // A held entry is overdue and must not cause a repaint loop.
                self.pending_submit.iter().filter(|(_, due)| *due > now).map(|(_, due)| *due - now).min()
            {
                ctx.request_repaint_after(soonest);
            }
        }
    }

    /// Step 6: writes `.pterminal/agents.json` for every workspace whose
    /// live agent-tab roster (name/status/dir) has actually changed since
    /// the last write, so `README-agents.md`'s promise to other agents
    /// ("other agents currently working on this repo are listed at
    /// <agents.json>") stays honest without hammering disk every frame.
    /// `self.roster_written` is the debounce: the built JSON is compared
    /// against the last string written for that workspace index, and disk
    /// is only touched on a real difference.
    ///
    /// Errors (can't create `.pterminal/`, can't write the file) are
    /// skipped silently for this cycle rather than surfaced through
    /// `self.error` — a transient/locked-file failure here would otherwise
    /// spam the error dialog every frame until it clears, for a file no
    /// human is looking at directly. The next frame tries again.
    pub(crate) fn maintain_roster(&mut self) {
        use std::hash::{Hash, Hasher};
        for (ws_idx, ws) in self.workspaces.iter().enumerate() {
            // Fingerprint the roster's inputs WITHOUT allocating: the JSON
            // (clones + serde pretty-print per workspace) is only built when
            // this hash differs from the last successful write's.
            let mut h = std::collections::hash_map::DefaultHasher::new();
            ws.meta.repo_path.hash(&mut h);
            for t in ws.tabs.iter().filter(|t| t.kind == TabKind::Agent) {
                t.title.hash(&mut h);
                messages::status_str(t.status).hash(&mut h);
                t.cwd.hash(&mut h);
            }
            let fingerprint = h.finish();
            if self.roster_written.get(&ws_idx) == Some(&fingerprint) {
                continue;
            }
            let entries: Vec<messages::RosterEntry> = ws
                .tabs
                .iter()
                .filter(|t| t.kind == TabKind::Agent)
                .map(|t| messages::RosterEntry {
                    name: t.title.clone(),
                    status: messages::status_str(t.status).to_string(),
                    dir: t.cwd.clone(),
                })
                .collect();
            let json = messages::roster_json(&entries);
            let path = shared_ctx::agents_json_path(&ws.meta.repo_path);
            let Some(parent) = path.parent() else { continue };
            if std::fs::create_dir_all(parent).is_err() {
                continue;
            }
            if std::fs::write(&path, &json).is_ok() {
                self.roster_written.insert(ws_idx, fingerprint);
            }
        }
    }

    /// Step 7: delivers every message newly appended to workspace
    /// `ws_idx`'s `messages.jsonl` since `ws.meta.msg_offset`: queues each
    /// for its target agent tab and types whatever can be typed right away
    /// ([`PtApp::type_queued_messages`]). The queue is saved together with
    /// the offset, so a held message survives a restart. Called from three places: a filesystem-watcher
    /// event on that workspace's `messages.jsonl`, the heartbeat retry for a
    /// workspace with a known trailing partial line (`self.partial_pending`),
    /// and once per workspace at app startup (`PtApp::new`) so messages
    /// written entirely while the app was closed still flow — the watcher
    /// can't report those, since it only sees events while it's running.
    ///
    /// **Task 4 (cross-workspace message routing).** `ws_idx` being the
    /// orchestrator's own workspace is what selects cross-workspace routing:
    /// every message's `to` goes through `messages::resolve_target` against
    /// a fresh, egui-free view of every OTHER workspace's live agent tabs
    /// (`(tab_index, title, is_exited)` triples) — `Deliver` queues the
    /// submit exactly like same-workspace delivery always has; `Orchestrator`
    /// (the orchestrator addressing its own reserved name, a self-loop) and
    /// `Ambiguous`/`Unknown` are all undeliverable. `ws_idx` being any OTHER
    /// (real) workspace now ALSO goes through `resolve_target` (Task 1: see
    /// below), unified on the same egui-free view — `to == "orchestrator"`
    /// resolves to `TargetResolution::Orchestrator` and is delivered into
    /// the orchestrator's own reserved-titled tab (looked up via
    /// `orchestrator_index`) exactly as it always was.
    ///
    /// **Task 1 (broadcast routing).** Both branches now pass a `sender` to
    /// `resolve_target`: the orchestrator branch uses `Sender::Orchestrator`;
    /// the real-workspace branch uses `Sender::Workspace { index: ws_idx,
    /// from: m.from.clone() }` — PER MESSAGE, since `from` (used to
    /// self-exclude the sender's own tab from a bare `all`) is a property of
    /// the message, not the workspace. `to == "all"` or `to == "<ws>/*"` can
    /// resolve to `TargetResolution::Broadcast(targets)`: every `(ws_index,
    /// tab_index)` in `targets` gets the text (prefixed `[broadcast from
    /// <from>]`, distinct from direct delivery's `[message from <from>]`)
    /// and a queued submit, same two-step dance as a single `Deliver`. An
    /// EMPTY `targets` (no matching agents, or a `/*` naming an unknown
    /// workspace) is informational, not an error path each message still
    /// distinctly failed at — it surfaces through the same one-banner-per-
    /// call `undeliverable` mechanism as everything else, worded "(no
    /// matching agents)", and the offset still advances (the line parsed
    /// fine; it just reached nobody).
    ///
    /// An unknown, ambiguous, exited, empty-broadcast, or self-addressed
    /// target, and any malformed lines in the batch, each surface through
    /// `self.error`, once per call — combined into one message if both
    /// occurred, since only one error can be shown at a time.
    ///
    /// **Final-review finding 1:** the text is written WITHOUT a trailing
    /// `\r`; the Enter is queued on `self.pending_submit` and written by
    /// `drain_events` `SUBMIT_DELAY` later, as its own PTY burst. See
    /// `pending_submit`'s docs for why.
    ///
    /// **Final-review finding 2:** a dead placeholder tab
    /// (`missing_dir.is_some()`, `term::spawn_dead_tab`) is NOT a delivery
    /// target. Its "terminal" is a diagnostic `cmd.exe` that has already
    /// exited, and its `status` is `Unknown` rather than `Exited` for the
    /// whole window between resume and the first `drain_events` poll — so
    /// startup delivery (`PtApp::new` calls this for every workspace before
    /// any frame has run) used to match the placeholder, type the message
    /// into a dead diagnostic process, and consume it from `messages.jsonl`
    /// forever, with no error shown. Excluding placeholders (here, and from
    /// the cross-workspace resolver view built below) sends those messages
    /// down the undeliverable-banner branch instead, where the user at least
    /// learns the message never landed.
    pub(crate) fn deliver_messages(&mut self, ws_idx: usize) {
        let Some(ws) = self.workspaces.get(ws_idx) else { return };
        let path = shared_ctx::messages_path(&ws.meta.repo_path);
        let offset = ws.meta.msg_offset;
        let is_orchestrator = ws.meta.is_orchestrator;
        let Ok(batch) = messages::read_new(&path, offset) else {
            return; // transient IO error; the next event/heartbeat retries
        };

        // `undeliverable` holds the fully-formatted "'<to>' (<reason>)"
        // fragment for the FIRST offending message in this batch — same
        // one-error-per-call convention the pre-Task-4 code used, just with
        // the reason now varying by which way resolution failed.
        let mut undeliverable: Option<String> = None;

        // A fresh, egui-free snapshot of every workspace's live
        // (non-placeholder) agent tabs, keyed by their REAL index in
        // `self.workspaces` — exactly the minimal shape
        // `messages::resolve_target` needs. Built once per call, from an
        // immutable borrow that ends before the delivery loop below needs
        // `&mut self.workspaces`. Shared by both branches (Task 1: the
        // real-workspace branch now needs the same cross-workspace-shaped
        // view as the orchestrator branch, to resolve its own-workspace
        // `all`/`<ws>/*`/bare-name targets and the reserved `orchestrator`
        // name uniformly through `resolve_target`).
        let agent_lists: Vec<(usize, &str, Vec<(usize, &str, bool)>)> = self
            .workspaces
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let agents = w
                    .tabs
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.kind == TabKind::Agent && t.missing_dir.is_none())
                    .map(|(ti, t)| (ti, t.title.as_str(), t.status == AgentStatus::Exited))
                    .collect();
                (i, w.meta.name.as_str(), agents)
            })
            .collect();
        let views: Vec<messages::WsAgents> = agent_lists
            .iter()
            .map(|(i, name, agents)| messages::WsAgents { ws_index: *i, name, agents: agents.as_slice() })
            .collect();

        let resolutions: Vec<messages::TargetResolution> = batch
            .messages
            .iter()
            .map(|m| {
                let sender = if is_orchestrator {
                    messages::Sender::Orchestrator
                } else {
                    messages::Sender::Workspace { index: ws_idx, from: m.from.clone() }
                };
                messages::resolve_target(&m.to, &views, ws_idx, &sender)
            })
            .collect();

        for (m, resolution) in batch.messages.iter().zip(resolutions.iter()) {
            // The delivery prefix names the sender: the orchestrator's
            // reserved name when this is the orchestrator's own outbox, the
            // message's `from` field otherwise.
            let from_label: &str = if is_orchestrator { "orchestrator" } else { &m.from };
            match resolution {
                messages::TargetResolution::Deliver { ws_index, tab_index } => {
                    let tab_id = self.workspaces[*ws_index].tabs[*tab_index].id;
                    self.queue_message(tab_id, format!("[message from {from_label}] {}", messages::flatten(&m.text)));
                }
                messages::TargetResolution::Orchestrator => {
                    if is_orchestrator {
                        // Self-loop: the orchestrator addressing its own
                        // reserved name from its own outbox. Never delivered.
                        undeliverable
                            .get_or_insert_with(|| format!("'{}' (cannot message itself)", m.to));
                    } else {
                        let orch_idx = self.orchestrator_index();
                        let target = orch_idx.and_then(|oi| self.workspaces.get(oi)).and_then(|orch_ws| {
                            orch_ws.tabs.iter().find(|t| {
                                t.kind == TabKind::Agent
                                    && t.title == "orchestrator"
                                    && t.status != AgentStatus::Exited
                                    && t.missing_dir.is_none() // finding 2: never a placeholder
                            })
                        });
                        match target {
                            Some(tab) => {
                                let tab_id = tab.id;
                                self.queue_message(
                                    tab_id,
                                    format!("[message from {from_label}] {}", messages::flatten(&m.text)),
                                );
                            }
                            None => {
                                undeliverable.get_or_insert_with(|| format!("'{}' (no such running agent)", m.to));
                            }
                        }
                    }
                }
                messages::TargetResolution::Ambiguous => {
                    undeliverable
                        .get_or_insert_with(|| format!("'{}' (ambiguous — multiple agents match)", m.to));
                }
                messages::TargetResolution::Unknown => {
                    undeliverable.get_or_insert_with(|| format!("'{}' (no such running agent)", m.to));
                }
                messages::TargetResolution::Broadcast(targets) => {
                    if targets.is_empty() {
                        undeliverable.get_or_insert_with(|| format!("'{}' (no matching agents)", m.to));
                    } else {
                        for &(ws_index, tab_index) in targets {
                            let tab_id = self.workspaces[ws_index].tabs[tab_index].id;
                            self.queue_message(
                                tab_id,
                                format!("[broadcast from {from_label}] {}", messages::flatten(&m.text)),
                            );
                        }
                    }
                }
            }
        }

        self.type_queued_messages();

        let mut error_parts: Vec<String> = Vec::new();
        if let Some(reason) = undeliverable {
            error_parts.push(format!("undeliverable message to {reason}"));
        }
        if batch.malformed > 0 {
            error_parts.push(format!("{} malformed message(s) in messages.jsonl skipped", batch.malformed));
        }
        if !error_parts.is_empty() {
            self.error = Some(error_parts.join("; "));
        }

        if batch.new_offset != offset {
            self.workspaces[ws_idx].meta.msg_offset = batch.new_offset;
            self.persist();
        }

        // Heartbeat catch-up bookkeeping (see this fn's docs): a trailing
        // partial line remains unconsumed exactly when the file is longer
        // than what `read_new` reported consuming.
        let file_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(batch.new_offset);
        if file_len > batch.new_offset {
            self.partial_pending.insert(ws_idx);
        } else {
            self.partial_pending.remove(&ws_idx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state;
    use crate::term;
    use crate::test_support::{
        agent_tab, app_with_tabs, bare_app, drain_to_exit, exit_and_drain, flush_pending_submit,
        seed_message, seed_message_from, ws_with_name,
    };
    use std::path::PathBuf;

    /// FINAL-REVIEW FINDING 2 regression test. A dead placeholder tab keeps
    /// the saved tab's title and `AgentStatus::Unknown` (not `Exited` — that
    /// only gets set once `drain_events` has polled its already-finished
    /// diagnostic child, which at startup has not happened yet), so the old
    /// target filter matched it: the message got typed into a dead `cmd.exe`
    /// and consumed from `messages.jsonl` forever, silently. It must reach
    /// the undeliverable banner instead.
    #[test]
    fn messages_to_a_dead_placeholder_are_undeliverable_not_swallowed() {
        let ctx = eframe::egui::Context::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().to_path_buf();
        seed_message(&repo, "my-agent");

        let saved = state::SavedTab {
            provider: crate::provider::AgentProvider::Claude,
            tab_id: 90_310,
            kind: state::SavedTabKind::Agent,
            title: "my-agent".to_string(),
            cwd: PathBuf::from("D:\\pterminal-test-missing-dir-does-not-exist"),
            worktree: None,
            session_id: Some("sess-x".to_string()),
            launch_profile: None,
        };
        let placeholder =
            term::spawn_dead_tab(&ctx, &saved, &repo, "saved directory missing".to_string())
                .expect("spawn placeholder");
        let mut app = app_with_tabs(dir.path().to_path_buf(), repo, vec![placeholder]);

        app.deliver_messages(0);

        assert!(
            app.pending_submit.is_empty(),
            "nothing may be typed into a placeholder's dead diagnostic process",
        );
        let err = app.error.clone().unwrap_or_default();
        assert!(err.contains("undeliverable message to 'my-agent'"), "{err}");

        drain_to_exit(&mut app.workspaces[0].tabs[0].term);
    }

    /// FINAL-REVIEW FINDING 1 regression test: delivery must leave the Enter
    /// on `pending_submit` rather than writing it in the same `write_input`
    /// as the text (one PTY burst, which `claude` classifies as a paste and
    /// inserts instead of submitting), `drain_events` must not flush it early,
    /// and while it is queued the app must ask to be woken well before
    /// `update`'s 500 ms heartbeat.
    ///
    /// Uses `spawn_shell` and then flips `kind`/`title`, rather than a real
    /// agent tab: `deliver_messages` only looks at `kind`/`title`/`status`/
    /// `missing_dir`, and a genuine agent tab would launch real `claude`
    /// (which `app::tests`' other helper documents as impossible to end
    /// deterministically from a test).
    ///
    #[test]
    fn delivery_queues_the_submit_enter_instead_of_writing_it_inline() {
        use std::time::{Duration, Instant};

        let ctx = eframe::egui::Context::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().to_path_buf();
        seed_message(&repo, "target");

        let mut tab = term::spawn_shell(&ctx, 90_320, dir.path()).expect("spawn shell");
        tab.kind = TabKind::Agent;
        tab.title = "target".to_string();
        let tab_id = tab.id;
        let mut app = app_with_tabs(dir.path().to_path_buf(), repo, vec![tab]);

        // No assertion below depends on how fast the machine runs: a slow CI
        // runner used to spend more than the old 50 ms tolerance inside
        // `deliver_messages`, or more than `SUBMIT_DELAY` before the first
        // drain, which flushed the Enter "early".
        let before = Instant::now();
        app.deliver_messages(0);
        let after = Instant::now();

        assert_eq!(app.pending_submit.len(), 1, "the Enter must be queued, not written with the text");
        assert_eq!(app.pending_submit[0].0, tab_id);
        let due = app.pending_submit[0].1;
        assert!(
            due >= before + SUBMIT_DELAY && due <= after + SUBMIT_DELAY,
            "the Enter must be due SUBMIT_DELAY after the text, not in the text's own burst",
        );

        // Re-armed far out, so this drain cannot reach the due time however
        // slowly it runs.
        let far = Duration::from_secs(5);
        app.pending_submit[0].1 = Instant::now() + far;
        app.drain_events(&eframe::egui::Context::default());
        assert_eq!(app.pending_submit.len(), 1, "a drain must NOT flush a not-yet-due Enter");

        // A queued Enter schedules its own wake-up at its due time rather than
        // waiting for `update`'s 500 ms heartbeat. Observed on a fresh context
        // that only `flush_pending_submit` touches, so no other repaint request
        // (the persist debounce in `drain_events`, the terminal's PTY thread)
        // can mask it.
        let repaint_ctx = eframe::egui::Context::default();
        let seen: std::sync::Arc<std::sync::Mutex<Vec<Duration>>> = Default::default();
        let sink = std::sync::Arc::clone(&seen);
        repaint_ctx.set_request_repaint_callback(move |info| sink.lock().unwrap().push(info.delay));
        app.flush_pending_submit(&repaint_ctx);
        let delays: Vec<Duration> = seen.lock().unwrap().clone();
        assert!(
            delays.iter().any(|d| *d > far - Duration::from_secs(1) && *d <= far),
            "a queued Enter must schedule a wake-up for its due time: {delays:?}",
        );

        app.pending_submit[0].1 = Instant::now() - Duration::from_millis(1);
        app.drain_events(&eframe::egui::Context::default());
        assert!(app.pending_submit.is_empty(), "a due Enter must be flushed");

        // The delivered text was typed onto powershell's input line and the
        // flushed `\r` submitted it (an unknown command — harmless), so a
        // plain `exit` now ends the child.
        exit_and_drain(&mut app.workspaces[0].tabs[0].term);
    }

    /// FINAL-REVIEW FINDING 1, drop half: an Enter queued for a tab that has
    /// since exited (or been closed) must be discarded, not written into a
    /// dead PTY — and must not keep the queue, and therefore the 150 ms
    /// repaint loop, alive forever.
    #[test]
    fn a_queued_enter_for_a_gone_tab_is_dropped() {
        use std::time::{Duration, Instant};

        let ctx = eframe::egui::Context::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = app_with_tabs(dir.path().to_path_buf(), dir.path().to_path_buf(), vec![]);

        // 90_330 names no tab at all; 90_331 is a tab whose child has exited.
        let mut exited = term::spawn_shell(&ctx, 90_331, dir.path()).expect("spawn shell");
        exit_and_drain(&mut exited.term);
        app.workspaces[0].tabs.push(exited);

        let due = Instant::now() - Duration::from_millis(1);
        app.pending_submit = vec![(90_330, due), (90_331, due)];

        app.drain_events(&ctx);

        assert!(app.pending_submit.is_empty(), "due entries must always leave the queue");
    }

    // ---- holding messages back ----

    /// An app with one agent tab "target" (a shell), and `texts` waiting for
    /// it in the workspace's outbox.
    fn app_with_messages(
        ctx: &egui::Context, dir: &std::path::Path, id: u64, status: AgentStatus, texts: &[&str],
    ) -> PtApp {
        std::fs::create_dir_all(dir.join(".pterminal")).unwrap();
        let lines: String = texts
            .iter()
            .map(|t| format!("{{\"to\":\"target\",\"from\":\"a\",\"text\":\"{t}\"}}\n"))
            .collect();
        std::fs::write(shared_ctx::messages_path(dir), lines).unwrap();
        let tab = agent_tab(ctx, id, dir, "target", status);
        app_with_tabs(dir.to_path_buf(), dir.to_path_buf(), vec![tab])
    }

    fn drain_until(app: &mut PtApp, ctx: &egui::Context, what: &str, done: impl Fn(&PtApp) -> bool) {
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        while !done(app) {
            assert!(Instant::now() < deadline, "timed out: {what}");
            app.drain_events(ctx);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn held(app: &PtApp) -> usize {
        held_count(&app.message_queue, &app.pending_submit, app.workspaces[0].tabs[0].id)
    }

    #[test]
    fn messages_wait_in_order_while_the_agent_needs_an_answer() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_messages(&ctx, dir.path(), 90_340, AgentStatus::NeedsYou, &["first", "second"]);

        app.deliver_messages(0);
        app.drain_events(&ctx);
        assert!(app.pending_submit.is_empty(), "no Enter may be queued for a dialog");
        assert_eq!(held(&app), 2);
        assert!(app.workspaces[0].meta.msg_offset > 0);

        app.workspaces[0].tabs[0].status = AgentStatus::Idle;
        app.drain_events(&ctx);
        assert_eq!(app.pending_submit.len(), 1, "one message at a time");
        let typed: Vec<_> = app.message_queue.iter().map(|m| (m.text.as_str(), m.typed)).collect();
        assert_eq!(typed, [("[message from a] first", true), ("[message from a] second", false)]);
        drain_until(&mut app, &ctx, "both sent", |a| a.message_queue.is_empty() && a.pending_submit.is_empty());

        exit_and_drain(&mut app.workspaces[0].tabs[0].term);
    }

    #[test]
    fn messages_wait_while_the_user_has_unsent_text() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_messages(&ctx, dir.path(), 90_341, AgentStatus::Idle, &["ping"]);

        app.workspaces[0].tabs[0].term.paste_str("half a sen");
        app.deliver_messages(0);
        app.drain_events(&ctx);
        assert!(app.pending_submit.is_empty());
        assert_eq!(held(&app), 1);

        app.workspaces[0].tabs[0].term.paste_str("\r");
        app.user_pressed_enter(90_341, false);
        app.drain_events(&ctx);
        assert!(app.pending_submit.is_empty(), "the text must not share a burst with the user's Enter");
        drain_until(&mut app, &ctx, "sending the draft releases the message", |a| a.message_queue.is_empty());

        exit_and_drain(&mut app.workspaces[0].tabs[0].term);
    }

    #[test]
    fn a_forgotten_draft_does_not_hold_messages_forever() {
        let now = Instant::now();
        assert!(draft_holds(Some(now), now));
        assert!(draft_holds(Some(now), now + DRAFT_HOLD / 2));
        assert!(!draft_holds(Some(now), now + DRAFT_HOLD));
        assert!(!draft_holds(None, now));
    }

    #[test]
    fn the_enter_is_checked_again_before_it_is_sent() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_messages(&ctx, dir.path(), 90_342, AgentStatus::Working, &["ping"]);
        app.deliver_messages(0);
        assert_eq!(app.pending_submit.len(), 1);
        let wait = || std::thread::sleep(SUBMIT_DELAY + std::time::Duration::from_millis(20));

        // A dialog opens between the text and its Enter.
        app.workspaces[0].tabs[0].status = AgentStatus::NeedsYou;
        wait();
        app.drain_events(&ctx);
        assert_eq!(app.pending_submit.len(), 1, "the Enter must wait");
        assert_eq!(held(&app), 1);

        // Answered, but now the user is typing behind the message.
        app.workspaces[0].tabs[0].status = AgentStatus::Working;
        app.user_pressed_enter(90_342, true);
        app.workspaces[0].tabs[0].term.paste_str("and also");
        wait();
        app.drain_events(&ctx);
        assert_eq!(app.pending_submit.len(), 1, "the Enter must wait");

        // Their own Enter sends both; ours would be a second one.
        app.workspaces[0].tabs[0].term.paste_str("\r");
        app.user_pressed_enter(90_342, false);
        assert!(app.pending_submit.is_empty() && app.message_queue.is_empty());

        exit_and_drain(&mut app.workspaces[0].tabs[0].term);
    }

    #[test]
    fn held_messages_survive_a_restart_and_closing_the_tab_reports_them() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_messages(&ctx, dir.path(), 90_343, AgentStatus::NeedsYou, &["ping"]);
        app.deliver_messages(0);
        app.flush_persist();
        exit_and_drain(&mut app.workspaces[0].tabs[0].term);

        let (saved, _) = state::load(dir.path());
        assert!(saved.workspaces[0].msg_offset > 0, "the outbox will not be read from the start again");
        let mut app = app_with_tabs(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            vec![agent_tab(&ctx, 90_343, dir.path(), "target", AgentStatus::Idle)],
        );
        app.message_queue = saved.queued_messages;
        app.drain_events(&ctx);
        assert_eq!(app.pending_submit.len(), 1, "the restored message must be delivered");
        flush_pending_submit(&mut app, &ctx);
        assert!(app.message_queue.is_empty());
        exit_and_drain(&mut app.workspaces[0].tabs[0].term);

        app.queue_message(90_343, "late".into());
        app.workspaces[0].tabs.clear();
        app.drain_events(&ctx);
        assert!(app.message_queue.is_empty());
        assert!(app.error.unwrap_or_default().contains("dropped"));
    }

    // ---- deliver_messages: cross-workspace routing (Task 4) ----
    //
    // Reuses the `agent_tab` idiom (spawn_shell, relabeled as an Agent tab)
    // that Task 3's status.md tests already established — `deliver_messages`
    // only looks at `kind`/`title`/`status`/`missing_dir`, never at what the
    // process actually is, so a real `powershell.exe` stands in for `claude`
    // without the "can't end a live `claude --resume` deterministically"
    // problem documented on `app_with_one_saved_shell_tab`.

    /// The orchestrator's own outbox, addressing a real workspace's agent
    /// explicitly by `"<workspace>/<agent>"`: must resolve and queue the
    /// submit exactly like same-workspace delivery already does, with no
    /// error raised.
    #[test]
    fn deliver_messages_from_orchestrator_routes_workspace_slash_agent_to_that_tab() {
        let ctx = eframe::egui::Context::default();
        let orch_dir = tempfile::tempdir().expect("tempdir");
        let alpha_dir = tempfile::tempdir().expect("tempdir");
        seed_message_from(orch_dir.path(), "alpha/builder", "orchestrator", "ping from orch");

        let mut orch_ws = ws_with_name(orch_dir.path().to_path_buf(), "orchestrator");
        orch_ws.meta.is_orchestrator = true;

        let mut alpha_ws = ws_with_name(alpha_dir.path().to_path_buf(), "alpha");
        let builder = agent_tab(&ctx, 90_700, alpha_dir.path(), "builder", AgentStatus::Working);
        let builder_id = builder.id;
        alpha_ws.tabs.push(builder);

        let mut app = bare_app(orch_dir.path().to_path_buf(), vec![orch_ws, alpha_ws], 0);

        app.deliver_messages(0);

        assert_eq!(app.pending_submit.len(), 1, "the builder tab must receive the queued Enter");
        assert_eq!(app.pending_submit[0].0, builder_id);
        assert!(app.error.is_none(), "a resolvable target must not raise an error banner");
        assert!(app.workspaces[0].meta.msg_offset > 0, "offset must advance on a successful parse pass");

        flush_pending_submit(&mut app, &ctx);
        exit_and_drain(&mut app.workspaces[1].tabs[0].term);
    }

    /// The orchestrator's own outbox, addressing an agent by its BARE name
    /// (no `workspace/` prefix): resolves so long as it is unique across
    /// every real workspace, exactly like `resolve_target`'s own unit tests.
    #[test]
    fn deliver_messages_from_orchestrator_routes_bare_unique_agent_name() {
        let ctx = eframe::egui::Context::default();
        let orch_dir = tempfile::tempdir().expect("tempdir");
        let alpha_dir = tempfile::tempdir().expect("tempdir");
        seed_message_from(orch_dir.path(), "builder", "orchestrator", "ping bare");

        let mut orch_ws = ws_with_name(orch_dir.path().to_path_buf(), "orchestrator");
        orch_ws.meta.is_orchestrator = true;

        let mut alpha_ws = ws_with_name(alpha_dir.path().to_path_buf(), "alpha");
        let builder = agent_tab(&ctx, 90_705, alpha_dir.path(), "builder", AgentStatus::Working);
        let builder_id = builder.id;
        alpha_ws.tabs.push(builder);

        let mut app = bare_app(orch_dir.path().to_path_buf(), vec![orch_ws, alpha_ws], 0);

        app.deliver_messages(0);

        assert_eq!(app.pending_submit.len(), 1);
        assert_eq!(app.pending_submit[0].0, builder_id);
        assert!(app.error.is_none());

        flush_pending_submit(&mut app, &ctx);
        exit_and_drain(&mut app.workspaces[1].tabs[0].term);
    }

    /// A bare name that matches a live, non-exited agent in TWO different
    /// real workspaces must resolve `Ambiguous`: delivered nowhere, and
    /// surfaced through the same one-error-banner-per-batch mechanism
    /// same-workspace delivery already uses for an unknown target.
    #[test]
    fn deliver_messages_from_orchestrator_ambiguous_bare_name_sets_error_and_delivers_nowhere() {
        let ctx = eframe::egui::Context::default();
        let orch_dir = tempfile::tempdir().expect("tempdir");
        let alpha_dir = tempfile::tempdir().expect("tempdir");
        let bravo_dir = tempfile::tempdir().expect("tempdir");
        seed_message_from(orch_dir.path(), "dup", "orchestrator", "who gets this?");

        let mut orch_ws = ws_with_name(orch_dir.path().to_path_buf(), "orchestrator");
        orch_ws.meta.is_orchestrator = true;

        let mut alpha_ws = ws_with_name(alpha_dir.path().to_path_buf(), "alpha");
        alpha_ws.tabs.push(agent_tab(&ctx, 90_710, alpha_dir.path(), "dup", AgentStatus::Working));
        let mut bravo_ws = ws_with_name(bravo_dir.path().to_path_buf(), "bravo");
        bravo_ws.tabs.push(agent_tab(&ctx, 90_711, bravo_dir.path(), "dup", AgentStatus::Working));

        let mut app = bare_app(orch_dir.path().to_path_buf(), vec![orch_ws, alpha_ws, bravo_ws], 0);

        app.deliver_messages(0);

        assert!(app.pending_submit.is_empty(), "an ambiguous target must never be delivered anywhere");
        let err = app.error.clone().unwrap_or_default();
        assert!(err.contains("dup"), "{err}");
        assert!(app.workspaces[0].meta.msg_offset > 0, "offset must still advance — the line parsed fine");

        exit_and_drain(&mut app.workspaces[1].tabs[0].term);
        exit_and_drain(&mut app.workspaces[2].tabs[0].term);
    }

    /// The orchestrator's own outbox, addressing a workspace/agent that does
    /// not exist: `Unknown` must also raise the error banner and deliver
    /// nowhere, same as `Ambiguous` above.
    #[test]
    fn deliver_messages_from_orchestrator_unknown_target_sets_error_and_delivers_nowhere() {
        let orch_dir = tempfile::tempdir().expect("tempdir");
        seed_message_from(orch_dir.path(), "nowhere/nobody", "orchestrator", "??");

        let mut orch_ws = ws_with_name(orch_dir.path().to_path_buf(), "orchestrator");
        orch_ws.meta.is_orchestrator = true;

        let mut app = bare_app(orch_dir.path().to_path_buf(), vec![orch_ws], 0);

        app.deliver_messages(0);

        assert!(app.pending_submit.is_empty());
        let err = app.error.clone().unwrap_or_default();
        assert!(err.contains("nowhere/nobody"), "{err}");
    }

    /// A real workspace's own outbox addressing the reserved name
    /// `"orchestrator"` must land in the orchestrator's own agent tab —
    /// the other half of the routing loop from the tests above.
    #[test]
    fn deliver_messages_from_real_workspace_to_orchestrator_delivers_into_orchestrator_tab() {
        let ctx = eframe::egui::Context::default();
        let orch_dir = tempfile::tempdir().expect("tempdir");
        let alpha_dir = tempfile::tempdir().expect("tempdir");

        let mut orch_ws = ws_with_name(orch_dir.path().to_path_buf(), "orchestrator");
        orch_ws.meta.is_orchestrator = true;
        let orch_tab = agent_tab(&ctx, 90_720, orch_dir.path(), "orchestrator", AgentStatus::Working);
        let orch_tab_id = orch_tab.id;
        orch_ws.tabs.push(orch_tab);

        let mut alpha_ws = ws_with_name(alpha_dir.path().to_path_buf(), "alpha");
        alpha_ws.tabs.push(agent_tab(&ctx, 90_721, alpha_dir.path(), "builder", AgentStatus::Working));
        seed_message_from(alpha_dir.path(), "orchestrator", "builder", "reply up");

        let mut app = bare_app(orch_dir.path().to_path_buf(), vec![orch_ws, alpha_ws], 0);

        app.deliver_messages(1); // alpha's own outbox, not the orchestrator's

        assert_eq!(app.pending_submit.len(), 1);
        assert_eq!(app.pending_submit[0].0, orch_tab_id, "must land in the orchestrator's own tab");
        assert!(app.error.is_none());

        flush_pending_submit(&mut app, &ctx);
        exit_and_drain(&mut app.workspaces[0].tabs[0].term);
        exit_and_drain(&mut app.workspaces[1].tabs[0].term);
    }

    /// The orchestrator addressing itself (`to: "orchestrator"` written to
    /// its OWN outbox) must never be delivered — a self-loop, explicitly
    /// ruled out by the task brief regardless of `resolve_target`'s
    /// `Orchestrator` variant existing for the other (real-workspace)
    /// direction.
    #[test]
    fn deliver_messages_orchestrator_addressing_itself_is_never_delivered() {
        let ctx = eframe::egui::Context::default();
        let orch_dir = tempfile::tempdir().expect("tempdir");
        seed_message_from(orch_dir.path(), "orchestrator", "orchestrator", "loop?");

        let mut orch_ws = ws_with_name(orch_dir.path().to_path_buf(), "orchestrator");
        orch_ws.meta.is_orchestrator = true;
        orch_ws.tabs.push(agent_tab(&ctx, 90_730, orch_dir.path(), "orchestrator", AgentStatus::Working));

        let mut app = bare_app(orch_dir.path().to_path_buf(), vec![orch_ws], 0);

        app.deliver_messages(0);

        assert!(app.pending_submit.is_empty(), "the orchestrator must never message itself");
        assert!(app.error.is_some());

        exit_and_drain(&mut app.workspaces[0].tabs[0].term);
    }

    // ---- deliver_messages: broadcast routing (Task 1) ----
    //
    // Same `agent_tab` idiom as the Task 4 tests above. These exercise the
    // wiring end to end (resolver + delivery + submit queue); the exhaustive
    // reach/exclusion rules themselves are `resolve_target`'s own unit tests
    // in `messages.rs` — these just prove `deliver_messages` plugs the
    // `Broadcast` variant in correctly on both branches.

    /// The orchestrator's own outbox, `to: "all"`, with two real workspaces
    /// each holding one live agent: both must receive the broadcast.
    #[test]
    fn deliver_messages_from_orchestrator_all_broadcasts_to_every_real_workspace_agent() {
        let ctx = eframe::egui::Context::default();
        let orch_dir = tempfile::tempdir().expect("tempdir");
        let alpha_dir = tempfile::tempdir().expect("tempdir");
        let bravo_dir = tempfile::tempdir().expect("tempdir");
        seed_message_from(orch_dir.path(), "all", "orchestrator", "hi all");

        let mut orch_ws = ws_with_name(orch_dir.path().to_path_buf(), "orchestrator");
        orch_ws.meta.is_orchestrator = true;

        let mut alpha_ws = ws_with_name(alpha_dir.path().to_path_buf(), "alpha");
        let builder = agent_tab(&ctx, 90_740, alpha_dir.path(), "builder", AgentStatus::Working);
        let builder_id = builder.id;
        alpha_ws.tabs.push(builder);

        let mut bravo_ws = ws_with_name(bravo_dir.path().to_path_buf(), "bravo");
        let solo = agent_tab(&ctx, 90_741, bravo_dir.path(), "solo", AgentStatus::Working);
        let solo_id = solo.id;
        bravo_ws.tabs.push(solo);

        let mut app = bare_app(orch_dir.path().to_path_buf(), vec![orch_ws, alpha_ws, bravo_ws], 0);

        app.deliver_messages(0);

        assert_eq!(app.pending_submit.len(), 2, "both real-workspace agents must receive the broadcast");
        let mut got_ids: Vec<u64> = app.pending_submit.iter().map(|(id, _)| *id).collect();
        got_ids.sort();
        let mut want_ids = vec![builder_id, solo_id];
        want_ids.sort();
        assert_eq!(got_ids, want_ids);
        assert!(app.error.is_none(), "a fully-delivered broadcast must not raise an error banner");

        flush_pending_submit(&mut app, &ctx);
        exit_and_drain(&mut app.workspaces[1].tabs[0].term);
        exit_and_drain(&mut app.workspaces[2].tabs[0].term);
    }

    /// A real workspace agent's own outbox, `to: "all"`: only its
    /// same-workspace peers receive it — never the sender's own tab (no
    /// self-echo), never another workspace.
    #[test]
    fn deliver_messages_from_workspace_all_broadcasts_to_same_workspace_peers_excluding_self() {
        let ctx = eframe::egui::Context::default();
        let orch_dir = tempfile::tempdir().expect("tempdir");
        let alpha_dir = tempfile::tempdir().expect("tempdir");
        let bravo_dir = tempfile::tempdir().expect("tempdir");
        seed_message_from(alpha_dir.path(), "all", "builder", "peers");

        let mut orch_ws = ws_with_name(orch_dir.path().to_path_buf(), "orchestrator");
        orch_ws.meta.is_orchestrator = true;

        let mut alpha_ws = ws_with_name(alpha_dir.path().to_path_buf(), "alpha");
        let builder = agent_tab(&ctx, 90_742, alpha_dir.path(), "builder", AgentStatus::Working);
        let builder_id = builder.id;
        alpha_ws.tabs.push(builder);
        let reviewer = agent_tab(&ctx, 90_743, alpha_dir.path(), "reviewer", AgentStatus::Working);
        let reviewer_id = reviewer.id;
        alpha_ws.tabs.push(reviewer);

        let mut bravo_ws = ws_with_name(bravo_dir.path().to_path_buf(), "bravo");
        let solo = agent_tab(&ctx, 90_744, bravo_dir.path(), "solo", AgentStatus::Working);
        bravo_ws.tabs.push(solo);

        let mut app = bare_app(orch_dir.path().to_path_buf(), vec![orch_ws, alpha_ws, bravo_ws], 0);

        app.deliver_messages(1); // alpha's own outbox

        assert_eq!(app.pending_submit.len(), 1, "only the one same-workspace peer must receive it");
        assert_eq!(app.pending_submit[0].0, reviewer_id, "must reach reviewer");
        assert_ne!(app.pending_submit[0].0, builder_id, "the sender must never receive its own broadcast");
        assert!(app.error.is_none());

        flush_pending_submit(&mut app, &ctx);
        exit_and_drain(&mut app.workspaces[1].tabs[0].term);
        exit_and_drain(&mut app.workspaces[1].tabs[1].term);
        exit_and_drain(&mut app.workspaces[2].tabs[0].term);
    }

    /// The orchestrator's own outbox, `to: "<ws>/*"`: only that named
    /// workspace's agents receive it, never any other real workspace.
    #[test]
    fn deliver_messages_ws_star_from_orchestrator_broadcasts_only_that_workspace() {
        let ctx = eframe::egui::Context::default();
        let orch_dir = tempfile::tempdir().expect("tempdir");
        let alpha_dir = tempfile::tempdir().expect("tempdir");
        let bravo_dir = tempfile::tempdir().expect("tempdir");
        seed_message_from(orch_dir.path(), "alpha/*", "orchestrator", "only alpha");

        let mut orch_ws = ws_with_name(orch_dir.path().to_path_buf(), "orchestrator");
        orch_ws.meta.is_orchestrator = true;

        let mut alpha_ws = ws_with_name(alpha_dir.path().to_path_buf(), "alpha");
        let builder = agent_tab(&ctx, 90_745, alpha_dir.path(), "builder", AgentStatus::Working);
        let builder_id = builder.id;
        alpha_ws.tabs.push(builder);

        let mut bravo_ws = ws_with_name(bravo_dir.path().to_path_buf(), "bravo");
        bravo_ws.tabs.push(agent_tab(&ctx, 90_746, bravo_dir.path(), "solo", AgentStatus::Working));

        let mut app = bare_app(orch_dir.path().to_path_buf(), vec![orch_ws, alpha_ws, bravo_ws], 0);

        app.deliver_messages(0);

        assert_eq!(app.pending_submit.len(), 1, "only alpha's agent must receive it");
        assert_eq!(app.pending_submit[0].0, builder_id);
        assert!(app.error.is_none());

        flush_pending_submit(&mut app, &ctx);
        exit_and_drain(&mut app.workspaces[1].tabs[0].term);
        exit_and_drain(&mut app.workspaces[2].tabs[0].term);
    }

    /// `to: "all"` with no other agents anywhere: an empty `Broadcast` must
    /// still surface the "no matching agents" banner, and the offset must
    /// still advance (the line parsed fine — it just reached nobody).
    #[test]
    fn deliver_messages_all_with_zero_other_agents_sets_no_matching_agents_undeliverable() {
        let orch_dir = tempfile::tempdir().expect("tempdir");
        seed_message_from(orch_dir.path(), "all", "orchestrator", "anybody?");

        let mut orch_ws = ws_with_name(orch_dir.path().to_path_buf(), "orchestrator");
        orch_ws.meta.is_orchestrator = true;

        let mut app = bare_app(orch_dir.path().to_path_buf(), vec![orch_ws], 0);

        app.deliver_messages(0);

        assert!(app.pending_submit.is_empty(), "an empty broadcast delivers nowhere");
        let err = app.error.clone().unwrap_or_default();
        assert!(err.contains("no matching agents"), "{err}");
        assert!(app.workspaces[0].meta.msg_offset > 0, "offset must still advance — the line parsed fine");
    }
}
