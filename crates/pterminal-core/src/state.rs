use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum SavedTabKind {
    Agent,
    Shell,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SavedTab {
    #[serde(default)]
    pub provider: crate::provider::AgentProvider,
    pub tab_id: u64,
    pub kind: SavedTabKind,
    pub title: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub worktree: Option<WorktreeInfo>,
    #[serde(default)]
    pub session_id: Option<String>,
    /// This tab's [`crate::provider::LaunchProfile`] when it has one — the
    /// extra args, env and settings-merge it is relaunched with on every
    /// resume. `#[serde(default)]` (→ `None`) so a `state.json` written before
    /// launch profiles existed still loads, and a plain tab stores nothing.
    #[serde(default)]
    pub launch_profile: Option<crate::provider::LaunchProfile>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Workspace {
    pub name: String,
    pub repo_path: PathBuf,
    #[serde(default)]
    pub is_git: bool,
    #[serde(default)]
    pub default_isolate: bool,
    #[serde(default)]
    pub kept_worktrees: Vec<WorktreeInfo>,
    #[serde(default)]
    pub saved_tabs: Vec<SavedTab>,
    #[serde(default)]
    pub active_tab: usize,
    #[serde(default)]
    pub msg_offset: u64,
    /// Paths of every editor tab open in this workspace, mirrored from
    /// live `EditorTab`s by `PtApp::persist` (Task 1: file editor tabs).
    /// `#[serde(default)]` so an old state.json without this field (saved
    /// before this feature existed) still loads — see
    /// `mvp_state_still_loads` below.
    #[serde(default)]
    pub saved_editors: Vec<PathBuf>,
    /// `true` for the single reserved "orchestrator" workspace
    /// (editor-orchestrator feature, Task 2) that `PtApp::ensure_orchestrator`
    /// auto-creates and pins at index 0 — `false` for every ordinary
    /// user-added workspace. `#[serde(default)]` so an old state.json
    /// written before this feature existed still loads with every
    /// workspace correctly defaulting to `false` — see
    /// `mvp_state_still_loads` below, same backward-compat convention as
    /// `saved_editors`.
    #[serde(default)]
    pub is_orchestrator: bool,
}

/// A message accepted from a `messages.jsonl` whose Enter has not been sent
/// to its tab yet. Saved, because the workspace's `msg_offset` has already
/// moved past it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct QueuedMessage {
    pub tab_id: u64,
    pub text: String,
    /// The text is in the tab's input box and waits for its Enter.
    #[serde(skip)]
    pub typed: bool,
    /// Earliest time to type it, so it does not run into the Enter of the
    /// message before it.
    #[serde(skip)]
    pub not_before: Option<std::time::Instant>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct AppState {
    #[serde(default)]
    pub workspaces: Vec<Workspace>,
    #[serde(default)]
    pub next_tab_id: u64,
    #[serde(default)]
    pub active_ws: usize,
    #[serde(default)]
    pub queued_messages: Vec<QueuedMessage>,
}

/// The state directory: `PTERMINAL_STATE_DIR` when set to an absolute path
/// (a second copy, or a test run, that must not touch the installed app's
/// files), else `<config dir>/pterminal`.
pub fn default_base() -> PathBuf {
    base_from(std::env::var_os("PTERMINAL_STATE_DIR"))
}

fn base_from(over: Option<std::ffi::OsString>) -> PathBuf {
    over.map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| dirs::config_dir().unwrap_or_else(std::env::temp_dir).join("pterminal"))
}

fn state_file(base: &Path) -> PathBuf { base.join("state.json") }

/// Where the optional launch-profiles seed file lives: next to `state.json`
/// under [`default_base`] (`~/.config/pterminal/launch-profiles.json`). It
/// maps an agent tab's absolute working directory to the
/// [`crate::provider::LaunchProfile`] a FRESH tab opened there should carry
/// (`by_cwd`), so a Discord bot session started in its own directory
/// automatically gets its channel plugin, its private `DISCORD_STATE_DIR` and
/// its settings with no per-tab UI. Once a tab is open the profile is
/// persisted on its [`SavedTab`], so a later edit to this file affects only
/// newly-opened tabs, never resumed ones.
pub fn launch_profiles_file(base: &Path) -> PathBuf { base.join("launch-profiles.json") }

#[derive(serde::Deserialize, Default)]
struct LaunchProfiles {
    #[serde(default)]
    by_cwd: std::collections::BTreeMap<PathBuf, crate::provider::LaunchProfile>,
}

/// The seeded profile for a fresh agent tab at `cwd`, from
/// [`launch_profiles_file`]. `Ok(None)` when the file is absent or holds no
/// (non-empty) entry for this exact directory; `Err` when the file EXISTS but
/// cannot be read or parsed — a bot tab launching without its profile (wrong
/// `DISCORD_STATE_DIR` → the wrong bot, someone else's DMs) is exactly the
/// misconfiguration to fail a spawn loudly on, not swallow.
pub fn launch_profile_for_cwd(
    base: &Path,
    cwd: &Path,
) -> anyhow::Result<Option<crate::provider::LaunchProfile>> {
    let file = launch_profiles_file(base);
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow::anyhow!("reading {}: {e}", file.display())),
    };
    let profiles: LaunchProfiles = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("parsing {}: {e}", file.display()))?;
    Ok(profiles.by_cwd.get(cwd).filter(|p| !p.is_empty()).cloned())
}

fn prev_file(base: &Path) -> PathBuf { base.join("state.json.prev") }

/// Reads `state.json`. The second value tells the user what went wrong.
///
/// `state.json.prev` is the last file that loaded without a fault, and what
/// is used when `state.json` cannot be. A damaged file is kept as
/// `state.json.bak`.
pub fn load(base: &Path) -> (AppState, Option<String>) {
    let file = state_file(base);
    let bytes = match std::fs::read(&file) {
        Ok(b) => b,
        // FINDING 2: distinguish NotFound (first-run) from other read errors
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (AppState::default(), None),
        Err(e) => {
            let (state, using) = load_prev(base);
            return (state, Some(format!("could not read state.json ({e}, file left in place); {using}")));
        }
    };
    match parse(&bytes) {
        Ok((s, 0)) => {
            let _ = copy_over(base, &file, &prev_file(base));
            (s, None)
        }
        Ok((s, dropped)) => {
            let kept = match std::fs::copy(&file, base.join("state.json.bak")) {
                Ok(_) => "the original is in state.json.bak".to_string(),
                Err(e) => format!("could not back up the original ({e})"),
            };
            (s, Some(format!("{dropped} unreadable workspace(s) in state.json skipped; {kept}")))
        }
        Err(e) => {
            // FINDING 1: check rename result and report backup failures
            let kept = match std::fs::rename(&file, base.join("state.json.bak")) {
                Ok(_) => "backed up to state.json.bak".to_string(),
                Err(e) => format!("failed to back up ({e}), corrupt file left in place"),
            };
            let (state, using) = load_prev(base);
            (state, Some(format!("state.json was corrupt ({e}); {kept}, {using}")))
        }
    }
}

/// The state in `state.json.prev`, or an empty one, and which it was. A good
/// one is put back as `state.json`: without that file the next launch would
/// look like a first run.
fn load_prev(base: &Path) -> (AppState, &'static str) {
    let prev = prev_file(base);
    match std::fs::read(&prev).ok().and_then(|b| parse(&b).ok()) {
        Some((s, _)) => {
            if !state_file(base).exists() {
                let _ = copy_over(base, &prev, &state_file(base));
            }
            (s, "using the last good copy")
        }
        None => (AppState::default(), "starting fresh"),
    }
}

/// Copies through a temporary file, so `to` is never half written.
fn copy_over(base: &Path, from: &Path, to: &Path) -> std::io::Result<()> {
    let tmp = base.join("state.json.copy");
    std::fs::copy(from, &tmp)?;
    std::fs::rename(&tmp, to)
}

/// Parses a state document. A workspace that does not parse is left out and
/// counted, so that it cannot take the others with it.
fn parse(bytes: &[u8]) -> serde_json::Result<(AppState, usize)> {
    let mut doc: serde_json::Value = serde_json::from_slice(bytes)?;
    let entries = match doc.get_mut("workspaces") {
        Some(serde_json::Value::Array(list)) => std::mem::take(list),
        _ => vec![],
    };
    let mut state: AppState = serde_json::from_value(doc)?;
    let saved_active = state.active_ws;
    let mut dropped = 0;
    for (i, entry) in entries.into_iter().enumerate() {
        match serde_json::from_value(entry) {
            Ok(ws) => state.workspaces.push(ws),
            Err(_) => {
                dropped += 1;
                if i < saved_active {
                    state.active_ws -= 1;
                }
            }
        }
    }
    Ok((state, dropped))
}

/// Writes `state.json` **atomically**: serialize to `state.json.tmp`, flush
/// it all the way to the filesystem, then rename it over the real file.
///
/// **Task P5 (debounced persistence) forced this.** This used to be a bare
/// `std::fs::write(state_file(base), ...)`, which is
/// open-with-`CREATE|TRUNCATE` followed by a write: for the whole span
/// between those two steps `state.json` exists on disk as a **zero-byte or
/// half-written file**. If the process dies in that window — and pTerminal
/// dies that way routinely, agents crash it and users kill it — the next
/// launch's [`load`] hits `serde_json::from_str` on a truncated document,
/// takes the "corrupt" branch, renames the file to `state.json.bak` and
/// starts with `AppState::default()`. That is not "lose the last message
/// offset", it is **lose every workspace, every saved tab and every session
/// id**, and it is silently unrecoverable unless the user knows to go
/// looking for the `.bak`.
///
/// That window was always there, but P5 changed its weight in two ways and
/// both point the same direction. The debounce means each surviving write
/// now carries a whole burst's worth of accumulated change rather than one
/// message's, so a torn write destroys more; and the guaranteed shutdown
/// flush (`PtApp::flush_persist`, called from `on_exit`) puts
/// a write *exactly* at the moment the process is being torn down, which is
/// the worst possible moment to be mid-truncate. Debouncing a write that can
/// tear would have traded a small, bounded loss for a rare, total one — so
/// the write had to stop being able to tear first. This is the one change
/// outside `app.rs`/`ui.rs` that P5 required.
///
/// Mechanics, and why each step is load-bearing:
/// - `File::sync_all` before the rename. Without it NTFS can journal and
///   commit the rename while the temp file's data is still only in the page
///   cache, publishing a correctly-*named* but empty `state.json` on a power
///   loss — the same corrupt-and-reset outcome by a different route.
///   **Measured on this machine** (200 forced writes of a one-workspace
///   state, warm): 2173 µs/write with `sync_all`, 959 µs without, against
///   281–347 µs for the old non-atomic `fs::write`. Durability here is
///   affordable *because of* the debounce and not otherwise: at the old
///   call rate, fsyncing a 50-message burst would have cost ~110 ms of
///   blocking IO in one frame. At the debounced rate — at most one write per
///   `persist::PERSIST_DEBOUNCE`, i.e. ≤4/s — it is ~0.9% duty and the
///   burst total drops from 14.05 ms (50 × 281 µs, all in a single frame) to
///   4.3 ms across two frames.
/// - `std::fs::rename` over an existing destination. This is a
///   replace-in-place on Windows (std lowers it to `MoveFileExW` with
///   `MOVEFILE_REPLACE_EXISTING`) and on POSIX, so a reader either sees the
///   entire old document or the entire new one, never a splice of the two.
/// - Failure leaves the *previous* `state.json` untouched and intact; the
///   temp file is cleaned up best-effort so a full disk doesn't leave litter
///   next to it. The caller (`PtApp::persist_now`) surfaces the error and
///   keeps the state dirty, so the next flush retries.
pub fn save(base: &Path, s: &AppState) -> anyhow::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(base)?;
    let json = serde_json::to_string_pretty(s)?;
    let tmp = base.join("state.json.tmp");
    // Scoped so the handle is closed before the rename — Windows refuses to
    // rename a file that still has an open handle in some sharing modes.
    let write = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()
    })();
    if let Err(e) = write {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp, state_file(base)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The task's core guarantee at the persistence layer: a tab's
    /// `launch_profile` survives `save` → `load` of `state.json` byte-for-byte,
    /// so a resume relaunches the bot with the SAME args/env/settings.
    #[test]
    fn launch_profile_survives_save_load() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let profile = crate::provider::LaunchProfile {
            extra_args: vec!["--channels".into(), "plugin:discord@x".into()],
            env: vec![("DISCORD_STATE_DIR".into(), "/home/x/.claude/channels/discord-zero".into())],
            merge_settings: Some("/home/x/.claude/zero-settings.json".into()),
            resume_only: false,
        };
        let st = AppState {
            workspaces: vec![Workspace {
                name: "ws".into(),
                repo_path: "/home/x/zero".into(),
                is_git: false,
                default_isolate: false,
                kept_worktrees: vec![],
                saved_tabs: vec![SavedTab {
                    provider: crate::provider::AgentProvider::Claude,
                    tab_id: 1,
                    kind: SavedTabKind::Agent,
                    title: "zero".into(),
                    cwd: "/home/x/zero".into(),
                    worktree: None,
                    session_id: Some("sid-1".into()),
                    launch_profile: Some(profile.clone()),
                }],
                active_tab: 0,
                msg_offset: 0,
                saved_editors: vec![],
                is_orchestrator: false,
            }],
            next_tab_id: 2,
            active_ws: 0,
            queued_messages: vec![],
        };
        save(base, &st).unwrap();
        let (loaded, err) = load(base);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(loaded.workspaces[0].saved_tabs[0].launch_profile, Some(profile));
    }

    #[test]
    fn launch_profile_for_cwd_loads_matches_and_fails_loud() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        // No file at all → no profile, no error.
        assert_eq!(launch_profile_for_cwd(base, Path::new("/home/x")).unwrap(), None);
        // A file with an entry for the exact cwd → that profile.
        std::fs::write(
            launch_profiles_file(base),
            r#"{"by_cwd":{"/home/x/zero":{"extra_args":["--channels","p"],
               "env":[["DISCORD_STATE_DIR","/home/x/.claude/channels/discord-zero"]]}}}"#,
        )
        .unwrap();
        let p = launch_profile_for_cwd(base, Path::new("/home/x/zero")).unwrap().unwrap();
        assert_eq!(p.extra_args, ["--channels", "p"]);
        assert_eq!(p.env, [("DISCORD_STATE_DIR".to_string(), "/home/x/.claude/channels/discord-zero".to_string())]);
        // A directory with no entry → None.
        assert_eq!(launch_profile_for_cwd(base, Path::new("/home/x/other")).unwrap(), None);
        // A present-but-malformed file → Err (never a silent empty profile).
        std::fs::write(launch_profiles_file(base), "{not json").unwrap();
        assert!(launch_profile_for_cwd(base, Path::new("/home/x/zero")).is_err());
    }

    #[test]
    fn saved_provider_is_backward_compatible_and_round_trips() {
        let mut tab: SavedTab = serde_json::from_str(
            r#"{"tab_id":1,"kind":"Agent","title":"agent","cwd":"repo"}"#
        ).unwrap();
        assert_eq!(tab.provider, crate::provider::AgentProvider::Claude);
        tab.provider = crate::provider::AgentProvider::Codex;
        tab.session_id = Some("codex-session-123".into());
        assert_eq!(serde_json::from_str::<SavedTab>(&serde_json::to_string(&tab).unwrap()).unwrap(), tab);
    }

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let s = AppState {
            workspaces: vec![Workspace {
                name: "projectx".into(),
                repo_path: "D:\\projectx".into(),
                is_git: true,
                default_isolate: true,
                kept_worktrees: vec![WorktreeInfo { path: "D:\\projectx-wt\\fix".into(), branch: "pt/fix".into() }],
                saved_tabs: vec![
                    SavedTab {
                        provider: crate::provider::AgentProvider::Claude,
                        tab_id: 1,
                        kind: SavedTabKind::Agent,
                        title: "agent-1".into(),
                        cwd: "D:\\projectx".into(),
                        worktree: Some(WorktreeInfo { path: "D:\\projectx-wt\\fix".into(), branch: "pt/fix".into() }),
                        session_id: Some("session-123".into()),
                        launch_profile: None,
                    },
                    SavedTab {
                        provider: crate::provider::AgentProvider::Claude,
                        tab_id: 2,
                        kind: SavedTabKind::Shell,
                        title: "shell-1".into(),
                        cwd: "D:\\projectx".into(),
                        worktree: None,
                        session_id: None,
                        launch_profile: None,
                    },
                ],
                active_tab: 0,
                msg_offset: 42,
                saved_editors: vec!["D:\\projectx\\README.md".into(), "D:\\projectx\\src\\main.rs".into()],
                is_orchestrator: false,
            }],
            next_tab_id: 7,
            active_ws: 0,
            queued_messages: vec![QueuedMessage { tab_id: 1, text: "hi".into(), typed: false, not_before: None }],
        };
        save(dir.path(), &s).unwrap();
        let (loaded, msg) = load(dir.path());
        assert_eq!(loaded, s);
        assert!(msg.is_none());
    }

    /// Task P5: `save` must publish via a temp file + rename, and must not
    /// leave that temp file behind — a stray `state.json.tmp` sitting next to
    /// the real file after every write would be visible litter in the user's
    /// config directory, and (worse) a half-written one left by a crashed
    /// save could be mistaken for a recovery artifact later.
    #[test]
    fn save_leaves_no_temp_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let s = AppState { next_tab_id: 3, ..Default::default() };
        save(dir.path(), &s).unwrap();
        save(dir.path(), &s).unwrap(); // and again, over an existing file
        assert!(dir.path().join("state.json").exists());
        assert!(
            !dir.path().join("state.json.tmp").exists(),
            "the temp file must be renamed away, not left next to state.json"
        );
        assert_eq!(load(dir.path()).0, s);
    }

    /// The point of the atomic rename: a *failing* save must leave the
    /// previous `state.json` exactly as it was. Before this change `save`
    /// was `fs::write`, i.e. truncate-then-write — anything that went wrong
    /// after the truncate left a zero-length or half-written document, which
    /// [`load`] then treats as corrupt and replaces with
    /// `AppState::default()`, silently discarding every workspace and saved
    /// tab.
    ///
    /// The failure is manufactured by making the temp path unusable: a
    /// DIRECTORY named `state.json.tmp` cannot be opened with
    /// `File::create`, so the save fails at exactly the step that used to
    /// destroy the old file.
    #[test]
    fn a_failed_save_leaves_the_previous_state_intact() {
        let dir = tempfile::tempdir().unwrap();
        let good = AppState { next_tab_id: 42, ..Default::default() };
        save(dir.path(), &good).unwrap();

        std::fs::create_dir(dir.path().join("state.json.tmp")).unwrap();
        let doomed = AppState { next_tab_id: 99, ..Default::default() };
        assert!(save(dir.path(), &doomed).is_err(), "the save must fail, not silently pass");

        let (loaded, msg) = load(dir.path());
        assert!(msg.is_none(), "the old state.json must still parse cleanly: {msg:?}");
        assert_eq!(loaded, good, "a failed save must not disturb the previous state");
    }

    #[test]
    fn state_dir_override_must_be_absolute() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(base_from(Some(dir.path().into())), dir.path());
        let usual = base_from(None);
        assert!(usual.ends_with("pterminal"));
        assert_eq!(base_from(Some("relative".into())), usual);
        assert_eq!(base_from(Some("".into())), usual);
    }

    #[test]
    fn missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let (loaded, msg) = load(dir.path());
        assert_eq!(loaded, AppState::default());
        assert!(msg.is_none());
    }

    #[test]
    fn corrupt_file_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state.json"), "{not json").unwrap();
        let (loaded, msg) = load(dir.path());
        assert_eq!(loaded, AppState::default());
        assert!(msg.is_some());
        assert!(dir.path().join("state.json.bak").exists());
        assert!(!dir.path().join("state.json").exists());
    }

    fn three_workspaces() -> AppState {
        let names = ["a", "b", "c"].map(|n| format!(r#"{{"name":"{n}","repo_path":"/{n}"}}"#)).join(",");
        parse(format!(r#"{{"workspaces":[{names}],"next_tab_id":7,"active_ws":2}}"#).as_bytes()).unwrap().0
    }

    #[test]
    fn a_corrupt_file_falls_back_to_the_last_one_that_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let good = three_workspaces();
        save(dir.path(), &good).unwrap();
        assert_eq!(load(dir.path()), (good.clone(), None));

        for torn in [&b"{not json"[..], b"", b"\0\0\0\0", b"\xff\xfe"] {
            std::fs::write(dir.path().join("state.json"), torn).unwrap();
            let (loaded, msg) = load(dir.path());
            assert_eq!(loaded, good, "{torn:?}");
            assert!(msg.unwrap().contains("last good copy"), "{torn:?}");
            assert_eq!(std::fs::read(dir.path().join("state.json.bak")).unwrap(), torn);
            // Killed before the first save: the next launch still has it.
            assert_eq!(load(dir.path()), (good.clone(), None));
        }
    }

    #[test]
    fn one_malformed_workspace_does_not_drop_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let good = three_workspaces();
        save(dir.path(), &good).unwrap();
        load(dir.path());

        let file = dir.path().join("state.json");
        let mut doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        doc["workspaces"][1]["saved_tabs"] = serde_json::json!("not a list");
        let damaged = doc.to_string();
        std::fs::write(&file, &damaged).unwrap();

        let (loaded, msg) = load(dir.path());
        let names: Vec<_> = loaded.workspaces.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["a", "c"]);
        assert_eq!(loaded.active_ws, 1, "still on c");
        assert_eq!(loaded.next_tab_id, 7);
        assert!(msg.unwrap().starts_with("1 unreadable workspace"));
        assert_eq!(std::fs::read_to_string(dir.path().join("state.json.bak")).unwrap(), damaged);
        let prev = std::fs::read(prev_file(dir.path())).unwrap();
        assert_eq!(parse(&prev).unwrap(), (good, 0), "a damaged file is not the last good one");
    }

    #[test]
    fn read_error_not_found_is_default() {
        // Test that non-NotFound read errors (like is-a-directory) return default + message
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("state.json")).unwrap();
        let (loaded, msg) = load(dir.path());
        assert_eq!(loaded, AppState::default());
        assert!(msg.is_some());
        // Directory should still exist (not touched by load)
        assert!(dir.path().join("state.json").is_dir());
    }

    #[test]
    fn mvp_state_still_loads() {
        // Backward compatibility: old MVP state.json without new fields should load with defaults
        let dir = tempfile::tempdir().unwrap();
        let mvp_json = r#"{
  "workspaces": [
    {
      "name": "old-project",
      "repo_path": "D:\\old-project",
      "is_git": true,
      "default_isolate": false,
      "kept_worktrees": []
    }
  ],
  "next_tab_id": 5
}"#;
        std::fs::write(dir.path().join("state.json"), mvp_json).unwrap();
        let (loaded, msg) = load(dir.path());
        assert!(msg.is_none());
        assert_eq!(loaded.next_tab_id, 5);
        assert_eq!(loaded.active_ws, 0); // default
        assert_eq!(loaded.workspaces.len(), 1);
        assert_eq!(loaded.workspaces[0].name, "old-project");
        assert_eq!(loaded.workspaces[0].saved_tabs, vec![]); // default
        assert_eq!(loaded.workspaces[0].active_tab, 0); // default
        assert_eq!(loaded.workspaces[0].msg_offset, 0); // default
        assert_eq!(loaded.workspaces[0].saved_editors, Vec::<PathBuf>::new()); // default
        assert!(!loaded.workspaces[0].is_orchestrator); // default (Task 2: editor-orchestrator)
    }

    /// Task 2 (editor-orchestrator): `is_orchestrator` must round-trip
    /// through save/load like every other `Workspace` field, and (via
    /// `#[serde(default)]`, exercised separately in `mvp_state_still_loads`
    /// above) default to `false` for old state.json files that predate this
    /// field entirely.
    #[test]
    fn is_orchestrator_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let s = AppState {
            workspaces: vec![Workspace {
                name: "orchestrator".into(),
                repo_path: "D:\\appdata\\pterminal\\orchestrator".into(),
                is_git: false,
                default_isolate: false,
                kept_worktrees: vec![],
                saved_tabs: vec![],
                active_tab: 0,
                msg_offset: 0,
                saved_editors: vec![],
                is_orchestrator: true,
            }],
            next_tab_id: 1,
            active_ws: 0,
            queued_messages: vec![],
        };
        save(dir.path(), &s).unwrap();
        let (loaded, msg) = load(dir.path());
        assert_eq!(loaded, s);
        assert!(msg.is_none());
        assert!(loaded.workspaces[0].is_orchestrator);
    }
}
