//! The provider abstraction: everything pTerminal does differently for
//! Claude Code versus Codex CLI lives behind [`AgentProvider`]'s methods, so
//! the rest of the app asks "does this tab's provider do X?" instead of
//! matching on the variant.
//!
//! Wave 2 (A3) pulled the `tab.provider == AgentProvider::…` conditionals
//! that had spread across `app.rs`, `term.rs`, `ui.rs`, `dialogs.rs` and
//! `resume.rs` behind this one type. Each of those branches was a place a
//! third provider would have to be threaded through by hand, and two of
//! them (`term::spawn_agent` and `Tab::respawn`) had already grown their
//! own copy of the Codex command-line build. Nothing here changes what
//! either provider does — the argv, the hook setup and every UI gate are
//! byte-for-byte what the inline branches produced (pinned by the tests at
//! the bottom, which were derived from the old code's output).
//!
//! Only three things outside this file may still name a variant: serde
//! (the on-disk `"claude"`/`"codex"` form), the two UI lists that offer
//! every provider (they iterate [`AgentProvider::ALL`]), and the
//! `pterminal resume --provider` parser ([`AgentProvider::from_cli_name`]).
//!
//! CLI-specific launch behavior: Codex runs directly, avoiding cmd.exe's
//! interpretation of prompts and TOML overrides as shell commands. Claude is
//! an npm shim on Windows and cannot be exec'd directly, so it runs through
//! `cmd.exe /c`.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::hooks::{self, AgentStatus, HookSetup};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentProvider {
    #[default]
    Claude,
    Codex,
}

/// The two coordination paths every agent tab carries so its provider can
/// rebuild the launch command line later (`Tab::respawn`) without the app
/// re-deriving them from the workspace. Provider-neutral on purpose: Claude
/// receives these through its per-tab settings file (`HookSetup`, named in
/// argv as `--settings`) rather than as bare arguments, but the tab keeps
/// them regardless of provider so the field never has to change shape when
/// a tab's provider does. `Default` (both `None`) for shells and dead
/// placeholders. Not persisted — `state::SavedTab` never carried them, and
/// a resumed tab recomputes them at spawn time exactly like a fresh one
/// (`dialogs::open_tab` / `PtApp::resume_saved_tabs`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentContext {
    /// The main checkout's `.pterminal/shared.md` (`shared_ctx::ensure_shared_md`),
    /// always the MAIN repo's even for a worktree tab.
    pub shared_md: Option<PathBuf>,
    /// The per-agent README (`shared_ctx::write_agent_readme`, or the
    /// orchestrator variant). Its parent directory is what Codex gets as a
    /// writable root (see `codex_args`) so a worktree agent can still append
    /// messages.
    pub agent_readme: Option<PathBuf>,
}

/// A per-tab launch profile: the extra argv, environment and settings-merge
/// a specific agent tab is always launched with, so a Discord-channel bot
/// keeps its OWN bot-state directory, channel plugin and auto-mode settings
/// across every fresh spawn, restart and resume. Persisted on
/// [`crate::state::SavedTab`] (unlike [`AgentContext`], which is recomputed)
/// because it is the user's intent for the tab, not something derivable from
/// the workspace. `Default` (all empty / `None`) means "no profile",
/// indistinguishable at launch from a plain tab.
///
/// The three parts exist because a Discord bot needs all three and each
/// rides a different launch channel: `--channels <plugin>` is a bare CLI arg
/// (`extra_args`), the bot's private state dir is an environment variable
/// (`env`, read by the Discord plugin, never an arg), and its extra Claude
/// settings must fold into the ONE `--settings` file pTerminal already
/// passes (`merge_settings`) rather than become a second, conflicting one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchProfile {
    /// Extra arguments inserted into a Claude launch right after the per-tab
    /// `--settings <file>` pair and before the prompt / `--resume` — e.g.
    /// `["--channels", "plugin:discord@claude-plugins-official"]`. Claude
    /// only: Codex launches ignore them (channels/settings are Claude-Code
    /// concepts), so a profile on a Codex tab changes only its `env`.
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Environment variables set on the child, on TOP of the inherited
    /// environment (nothing is cleared) — e.g. `DISCORD_STATE_DIR` so a bot
    /// tab uses its own Discord state directory and never the default shared
    /// one. Ordered pairs (not a map) so `state.json` and the argv/env tests
    /// stay deterministic.
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// A settings JSON file whose contents are deep-merged UNDER pTerminal's
    /// own per-tab hook settings before the single `--settings` file is
    /// written ([`crate::hooks::write_tab_settings`]). Lets a tab carry extra
    /// Claude settings (e.g. `autoMode`) without a second, conflicting
    /// `--settings` argument; pTerminal's `hooks` win on any key both define.
    #[serde(default)]
    pub merge_settings: Option<PathBuf>,
    /// When `true`, the cwd seed (`state::launch_profile_for_cwd`) hands this
    /// profile to a tab ONLY when it is a resume / session transfer (the spawn
    /// carries a `resume_session`), never to a brand-new blank tab opened at
    /// that directory. The guard for a profile keyed on a *shared* directory
    /// like `/home/isaman`: the intended session (resumed by id) gets the
    /// profile, but a stray fresh agent tab opened in the home dir does not
    /// inherit its channels/chrome/bot. A profile already saved on a tab (in
    /// `state::SavedTab`) is always reused on resume regardless of this flag —
    /// it only gates the first, cwd-seeded acquisition.
    #[serde(default)]
    pub resume_only: bool,
}

impl LaunchProfile {
    /// Whether this profile would change a launch at all — the `Default`
    /// value (ignoring `resume_only`, a gate that does nothing on its own).
    /// Used to store `None` rather than an empty profile on a plain tab so
    /// `state.json` stays clean.
    pub fn is_empty(&self) -> bool {
        self.extra_args.is_empty() && self.env.is_empty() && self.merge_settings.is_none()
    }

    /// Whether the cwd seed should hand this profile to a spawn. Always true
    /// unless [`Self::resume_only`] is set and the spawn is a fresh one
    /// (`is_resume == false`). See `resume_only`.
    pub fn seeds_on(&self, is_resume: bool) -> bool {
        !self.resume_only || is_resume
    }
}

/// The inputs a provider needs to build one launch. Borrowed rather than
/// owned because both callers (`term::spawn_agent`, `Tab::respawn`) already
/// hold everything and the struct lives for one call.
pub struct LaunchSpec<'a> {
    pub tab_id: u64,
    /// The tab title — Codex is told its own name through
    /// `developer_instructions` so messages addressed `to: "<title>"` make
    /// sense to it; Claude learns it through the hook settings instead.
    pub title: &'a str,
    /// Ignored when `resume_session` is `Some` (both providers): a resumed
    /// session continues its own conversation, it does not get a new prompt.
    pub prompt: &'a str,
    pub resume_session: Option<&'a str>,
    pub context: &'a AgentContext,
    /// `hooks::pterm_hook_exe()` — `None` means the helper isn't beside the
    /// running executable. Both providers name it in their status-capture
    /// command: Codex in its `notify` argv, Claude in every hook command of
    /// its per-tab settings file (`hooks::HookSetup::hook_helper`).
    pub hook_helper: Option<&'a Path>,
    /// The directory the child will run in. Not part of any argv — it is
    /// where [`AgentProvider::launch`] looks for the pre-A4 per-checkout hook
    /// entries to strip (`hooks::forget_checkout_hooks`).
    pub cwd: &'a Path,
    /// This tab's [`LaunchProfile`] when it has one: its `extra_args` join the
    /// Claude argv and its `merge_settings` folds into the per-tab settings
    /// file. `env` is NOT applied here — it is set on the child at spawn time
    /// (`TabTerm::spawn_with_env`), outside the argv this type builds — so it
    /// is read from the profile by the spawn caller, not from this field.
    pub launch_profile: Option<&'a LaunchProfile>,
}

/// A resolved launch: what `TabTerm::spawn` runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
}

impl AgentProvider {
    /// Every provider, in menu order. The new-tab dialog and the
    /// orchestrator context menu iterate this instead of spelling the
    /// variants, so adding a provider here adds it to both lists.
    pub const ALL: [AgentProvider; 2] = [AgentProvider::Claude, AgentProvider::Codex];

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex CLI",
        }
    }

    /// The `pterminal resume --provider <name>` spelling — the same
    /// lowercase names serde writes to `state.json`, so the CLI and the
    /// saved state can never disagree about what a provider is called.
    pub fn from_cli_name(name: &str) -> Option<Self> {
        match name {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    /// The launch for a fresh spawn, a resume, or a restart: writes whatever
    /// per-tab file the provider's status capture needs, then returns the
    /// program and argv `TabTerm::spawn` runs. **A launch plan has the same
    /// shape for every provider (A4):** anything the child must be told is
    /// in argv, and anything argv points at is a per-tab file under
    /// `hooks::events_dir()` written here, first. Codex has always worked
    /// this way — its `notify` command rides in `-c notify=[...]` and names
    /// the tab's events file. Claude now does too: its hooks live in
    /// `hooks::tab_settings_file(tab_id)` (`hooks::write_tab_settings`),
    /// which [`Self::launch_args`] hands to Claude Code as
    /// `--settings <path>`. Nothing is written into the checkout any more;
    /// the old per-checkout `.claude/settings.local.json` routing is gone
    /// (its two failure modes are on `write_tab_settings`' doc comment),
    /// and the entries an older pTerminal left in `cwd`'s file are stripped
    /// on the way past (`hooks::forget_checkout_hooks`).
    ///
    /// Split as "side effects here, argv in the pure [`Self::launch_args`]"
    /// rather than one method returning extra args from the write, so the
    /// argv tests can pin the exact command line without touching disk and
    /// `spawn_agent` has one call to make instead of a prepare-then-launch
    /// pair it could get out of order. Fallible for Codex because its
    /// executable has to be found on PATH; for Claude because of the two
    /// file operations (`cmd.exe` itself is always there).
    pub fn launch(self, spec: &LaunchSpec) -> anyhow::Result<Launch> {
        let program = match self {
            Self::Claude => {
                hooks::forget_checkout_hooks(spec.cwd)?;
                hooks::write_tab_settings(&HookSetup {
                    tab_id: spec.tab_id,
                    shared_md: spec.context.shared_md.as_deref(),
                    agent_readme: spec.context.agent_readme.as_deref(),
                    agent_name: spec.title,
                    hook_helper: spec.hook_helper,
                    merge_settings: spec.launch_profile.and_then(|p| p.merge_settings.as_deref()),
                })?;
                crate::platform::npm_cli("claude").program
            }
            Self::Codex => codex_executable()?.to_string_lossy().into_owned(),
        };
        Ok(Launch { program, args: self.launch_args(spec) })
    }

    /// The "Restart" launch (`Tab::respawn`): the same provider, tab id,
    /// title, coordination paths and cwd, **no prompt**, and `--resume`
    /// (Claude) / `codex resume` (Codex) of `resume_session` when the tab
    /// already knows its session id. A restart is "bring the session back",
    /// not a re-run of whatever prompt the tab originally opened with — and
    /// "the session" means the conversation the dead child was in the middle
    /// of. Before this change a restart always launched a bare fresh
    /// session, so a child that crashed mid-task (exit code `-1073740791`,
    /// `STATUS_STACK_BUFFER_OVERRUN`, Node's fast-fail — seen live) came
    /// back with no memory of the task; the user had to find the session id
    /// by hand. With no known id (the child died before its `SessionStart`
    /// hook ever reported one) this degrades to the old fresh launch.
    /// Expressed as an empty-prompt [`Self::launch`] so it is exactly the
    /// resume-on-launch argv `resume_saved_tabs` builds for the same tab.
    /// Going through `launch` also rewrites Claude's per-tab settings file —
    /// same content as at first spawn (same id, title and paths), so that is
    /// a no-op in effect, and it means a restart never depends on a `%TEMP%`
    /// file surviving.
    pub fn relaunch(
        self,
        tab_id: u64,
        title: &str,
        context: &AgentContext,
        hook_helper: Option<&Path>,
        cwd: &Path,
        resume_session: Option<&str>,
        launch_profile: Option<&LaunchProfile>,
    ) -> anyhow::Result<Launch> {
        self.launch(&relaunch_spec(tab_id, title, context, hook_helper, cwd, resume_session, launch_profile))
    }

    /// The argv half of [`relaunch`](Self::relaunch), with no side effects
    /// and no program resolution — the same split [`launch_args`]
    /// (Self::launch_args) is to [`launch`](Self::launch). Exists so the
    /// "relaunch is launch with an empty prompt and the known session"
    /// invariant can be pinned for BOTH providers on a machine with no Codex install: the
    /// v0.1.26 release run failed on exactly that, `relaunch` resolving
    /// `codex.exe` on a CI runner that has none. Both `relaunch` and this go
    /// through [`relaunch_spec`], so they cannot drift apart.
    pub fn relaunch_args(
        self,
        tab_id: u64,
        title: &str,
        context: &AgentContext,
        hook_helper: Option<&Path>,
        cwd: &Path,
        resume_session: Option<&str>,
        launch_profile: Option<&LaunchProfile>,
    ) -> Vec<String> {
        self.launch_args(&relaunch_spec(tab_id, title, context, hook_helper, cwd, resume_session, launch_profile))
    }

    /// Pure argv half of [`Self::launch`]: no disk access, only path
    /// arithmetic (`hooks::tab_settings_file`, `hooks::events_file` are
    /// functions of the tab id).
    pub fn launch_args(self, spec: &LaunchSpec) -> Vec<String> {
        let extra_args = spec.launch_profile.map(|p| p.extra_args.as_slice()).unwrap_or(&[]);
        match self {
            Self::Claude => claude_args(&hooks::tab_settings_file(spec.tab_id), spec.prompt, spec.resume_session, extra_args),
            Self::Codex => codex_args(
                spec.tab_id,
                spec.title,
                spec.context.shared_md.as_deref(),
                spec.context.agent_readme.as_deref(),
                spec.prompt,
                spec.resume_session,
                spec.hook_helper,
            ),
        }
    }

    /// Whether the one-click context handoff (`PtApp::start_handoff`) is
    /// offered. It asks the session to write a file with the `Write` tool
    /// and completes on the next `Stop` hook event — both Claude Code
    /// mechanics; Codex has neither the hook nor a guaranteed tool by that
    /// name, so the button is hidden for it.
    pub fn supports_handoff(self) -> bool {
        match self {
            Self::Claude => true,
            Self::Codex => false,
        }
    }

    /// Whether the status bar shows the `ctx Nk/Mk` context-window readout.
    /// It is read from Claude Code's transcript JSONL (`Tab::transcript_path`,
    /// delivered by hook events) — Codex reports no transcript path and its
    /// token usage isn't displayed (README), so the readout is Claude-only.
    pub fn supports_context_readout(self) -> bool {
        match self {
            Self::Claude => true,
            Self::Codex => false,
        }
    }

    /// The status to force when the user presses Enter in this provider's
    /// terminal (the terminal itself, `ui.rs`, and the deferred
    /// message-submit Enter in `PtApp::drain_events`). Codex only reports
    /// turn COMPLETION through `notify`, never turn start, so without this a
    /// Codex tab would keep showing the previous turn's "idle" all the way
    /// through the next turn; resetting to `Unknown` on Enter is the
    /// honest reading. Claude's `UserPromptSubmit` hook already flips it to
    /// `Working`, so `None` — nothing to do.
    pub fn status_on_enter(self) -> Option<AgentStatus> {
        match self {
            Self::Claude => None,
            Self::Codex => Some(AgentStatus::Unknown),
        }
    }

    /// An extra line for the tab-strip hover card explaining what the
    /// status marker can and can't mean for this provider. Codex has no
    /// approval or subagent events, so its marker never shows "needs you"
    /// or a child row — worth saying where the user is already looking.
    pub fn hover_note(self) -> Option<&'static str> {
        match self {
            Self::Claude => None,
            Self::Codex => Some(
                "Status reflects turn completion; approval and subagent tracking are unavailable.",
            ),
        }
    }
}

/// Claude's argv, run through `cmd.exe` (it is an npm shim on Windows and
/// cannot be exec'd directly). Moved from `term::agent_args` in A3;
/// A4 added `--settings <settings>` (the tab's hook file, see
/// `hooks::write_tab_settings`) right after the program name, ahead of the
/// positional prompt. The rest is unchanged: `--resume <sid>` when
/// resuming, else the prompt as one argument with `"` stripped (cmd's
/// quoting would otherwise split it).
/// The one definition of what a Restart launches: the tab's own identity and
/// context, an empty prompt, and the tab's known session id as the resume
/// target (`None` → a fresh session; see `Tab::respawn` for why a restart is
/// "bring the session back", never a re-run of the original prompt). Shared
/// by `relaunch` and `relaunch_args`.
fn relaunch_spec<'a>(
    tab_id: u64,
    title: &'a str,
    context: &'a AgentContext,
    hook_helper: Option<&'a Path>,
    cwd: &'a Path,
    resume_session: Option<&'a str>,
    launch_profile: Option<&'a LaunchProfile>,
) -> LaunchSpec<'a> {
    LaunchSpec { tab_id, title, prompt: "", resume_session, context, hook_helper, cwd, launch_profile }
}

/// Claude's argv after the npm prefix: `--settings <file>`, then the
/// profile's `extra_args` (empty for a plain tab), then either `--resume
/// <sid>` or the prompt. `extra_args` sits ahead of the prompt so a trailing
/// positional prompt stays last, and ahead of `--resume` for symmetry — both
/// are flags Claude accepts in any order.
pub fn claude_args(settings: &Path, prompt: &str, resume: Option<&str>, extra_args: &[String]) -> Vec<String> {
    // `cmd.exe /c claude` on Windows (npm shim), `claude` itself elsewhere:
    // the program comes from `platform::npm_cli`, these are what follow it.
    let mut args: Vec<String> = crate::platform::npm_cli("claude").args;
    args.extend(["--settings".into(), settings.to_string_lossy().into_owned()]);
    args.extend(extra_args.iter().cloned());
    match resume {
        Some(sid) => {
            args.push("--resume".into());
            args.push(sid.into());
        }
        None => {
            let prompt = prompt.replace('"', "");
            if !prompt.is_empty() {
                args.push(prompt);
            }
        }
    }
    args
}

pub fn codex_executable() -> anyhow::Result<PathBuf> {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    find_codex(std::env::split_paths(&paths)).ok_or_else(|| anyhow::anyhow!(
        "Codex CLI was not found. Install Codex CLI and put codex.exe or its npm installation on PATH."
    ))
}

fn find_codex(paths: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    for dir in paths {
        let native = dir.join(crate::platform::codex_exe_name());
        if native.is_file() {
            return Some(native);
        }
        // Both the older bundled-vendor and current optional npm platform
        // package layouts. Never search outside the Codex package itself.
        // npm's shims: `codex.cmd`/`codex.ps1` on Windows, a `codex` symlink elsewhere
        if dir.join("codex.cmd").is_file() || dir.join("codex.ps1").is_file() || (cfg!(unix) && dir.join("codex").is_file()) {
            if let Some(exe) = find_native(&dir.join("node_modules/@openai/codex"), 9) {
                return Some(exe);
            }
        }
    }
    None
}

fn find_native(dir: &Path, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let ty = entry.file_type().ok()?;
        if ty.is_file() && entry.file_name().to_string_lossy() == crate::platform::codex_exe_name() {
            return Some(entry.path());
        }
        if ty.is_dir() {
            if let Some(exe) = find_native(&entry.path(), depth - 1) {
                return Some(exe);
            }
        }
    }
    None
}

pub fn codex_args(
    id: u64,
    title: &str,
    shared: Option<&Path>,
    readme: Option<&Path>,
    prompt: &str,
    resume: Option<&str>,
    helper: Option<&Path>,
) -> Vec<String> {
    let mut args = vec!["--no-alt-screen".into()];
    let mut context = format!("You are the pTerminal agent named {title}.\n");
    for path in [shared, readme].into_iter().flatten() {
        context.push_str(&format!(
            "Read {} for shared context and coordination instructions.\n",
            path.display()
        ));
    }
    // Isolated agents need to append messages in the main checkout. Grant
    // only the coordination directory, not the whole main working tree.
    //
    // As a CONFIG override, not `--add-dir`: Codex 0.157.1 made `--add-dir`
    // fatal whenever the effective sandbox does not allow extra writable
    // roots (e.g. the read-only default in a directory the user has not
    // trusted — every fresh worktree). The TUI printed "Error adding
    // directories: Ignoring --add-dir (...) because the effective
    // permissions do not allow additional writable roots" and exited 1, so
    // no isolated Codex tab could start at all. `sandbox_workspace_write.
    // writable_roots` is the same grant (it is what `--add-dir` populates),
    // consulted only in workspace-write mode and silently irrelevant
    // otherwise. Probed on 0.157.1 (`tab_term::tests::codex_writable_root_probe`):
    // `--add-dir` exits 1 within a second; this form and no grant at all both
    // leave the TUI running. Under read-only the agent falls back to the
    // per-command approval prompt for that write, exactly as before.
    if let Some(dir) = readme.and_then(Path::parent) {
        args.extend([
            "-c".into(),
            format!(
                "sandbox_workspace_write.writable_roots=[{}]",
                serde_json::to_string(&dir.to_string_lossy()).unwrap()
            ),
        ]);
    }
    args.extend([
        "-c".into(),
        format!(
            "developer_instructions={}",
            serde_json::to_string(&context).unwrap()
        ),
    ]);
    if let Some(helper) = helper {
        let command = serde_json::json!([helper, "CodexNotify", crate::hooks::events_file(id)]);
        args.extend(["-c".into(), format!("notify={command}")]);
    }
    if let Some(sid) = resume {
        args.extend(["resume".into(), sid.into()]);
    } else if !prompt.is_empty() {
        args.extend(["--".into(), prompt.into()]);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    #[ignore = "requires an installed Codex CLI; no login or model request"]
    fn installed_codex_accepts_launch_config() {
        use std::os::windows::process::CommandExt;
        let home = tempfile::tempdir().unwrap();
        let readme = home.path().join("README-agents.md");
        let mut args = codex_args(
            1,
            "agent \"quoted\" ไทย",
            Some(home.path()),
            Some(&readme),
            "",
            None,
            Some(Path::new("C:/Program Files/pTerminal/pterm_hook.exe")),
        );
        args.extend(["features".into(), "list".into()]);
        let output = std::process::Command::new(codex_executable().unwrap())
            .args(args)
            .env("CODEX_HOME", home.path())
            .creation_flags(0x08000000)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[test]
    fn codex_resume_and_prompt_are_separate() {
        let args = codex_args(1, "agent", None, None, "ignored", Some("abc-123"), None);
        assert_eq!(&args[args.len() - 2..], ["resume", "abc-123"]);
        assert!(!args.iter().any(|a| a == "ignored" || a == "--resume"));
        let prompt = "--flag \"quoted\" & echo %PATH% ไทย\nnext";
        let args = codex_args(1, "agent", None, None, prompt, None, None);
        assert_eq!(&args[args.len() - 2..], ["--", prompt]);
    }
    #[cfg(unix)]
    #[test]
    fn finds_codex_on_path_on_unix() {
        let root = tempfile::tempdir().unwrap();
        assert!(find_codex([root.path().into()]).is_none());
        std::fs::write(root.path().join("codex"), "").unwrap();
        assert_eq!(find_codex([root.path().into()]), Some(root.path().join("codex")));
    }

    #[cfg(windows)]
    #[test]
    fn finds_native_and_npm_installations() {
        let root = tempfile::tempdir().unwrap();
        assert!(find_codex([root.path().into()]).is_none());
        std::fs::write(root.path().join("codex.cmd"), "").unwrap();
        let bin = root.path().join("node_modules/@openai/codex/node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("codex.exe"), "").unwrap();
        assert_eq!(
            find_codex([root.path().into()]),
            Some(bin.join("codex.exe"))
        );
        std::fs::write(root.path().join("codex.exe"), "").unwrap();
        assert_eq!(
            find_codex([root.path().into()]),
            Some(root.path().join("codex.exe"))
        );
    }

    // --- Task 3 (relocated from term.rs in A3): the Claude argv -----------
    //
    // A4: every Claude argv gained `--settings <per-tab file>` right after
    // `claude`. `SETTINGS` stands in for that path so the rest of each
    // expectation still reads as the literal capture it was.

    /// The Claude argv after this platform's npm prefix (`/c claude` on
    /// Windows, nothing elsewhere), asserting the prefix is there.
    fn after_claude_prefix(args: &[String]) -> Vec<String> {
        let prefix = crate::platform::npm_cli("claude").args;
        assert!(args.starts_with(&prefix), "argv {args:?} lacks the npm prefix {prefix:?}");
        args[prefix.len()..].to_vec()
    }

    const SETTINGS: &str = "C:\\t\\pterminal\\tab-7.settings.json";

    #[test]
    fn claude_args_prompt_path_strips_quotes_unchanged() {
        let args = claude_args(Path::new(SETTINGS), "say \"hi\" now", None, &[]);
        assert_eq!(after_claude_prefix(&args), vec!["--settings", SETTINGS, "say hi now"]);
    }

    #[test]
    fn claude_args_empty_prompt_omits_trailing_arg() {
        let args = claude_args(Path::new(SETTINGS), "", None, &[]);
        assert_eq!(after_claude_prefix(&args), vec!["--settings", SETTINGS]);
    }

    #[test]
    fn claude_args_resume_ignores_prompt() {
        let args = claude_args(Path::new(SETTINGS), "ignored prompt entirely", Some("sess-123"), &[]);
        assert_eq!(after_claude_prefix(&args), vec!["--settings", SETTINGS, "--resume", "sess-123"]);
    }

    /// A profile's `extra_args` land right after the `--settings` pair and
    /// before the prompt (fresh) or `--resume <sid>` (resume) — the Discord
    /// bot case: `--channels <plugin>` always present, `--resume` still last.
    #[test]
    fn claude_args_extra_args_sit_after_settings_and_before_prompt_and_resume() {
        let extra = vec!["--channels".to_string(), "plugin:discord@x".to_string()];
        let fresh = claude_args(Path::new(SETTINGS), "go now", None, &extra);
        assert_eq!(
            after_claude_prefix(&fresh),
            vec!["--settings", SETTINGS, "--channels", "plugin:discord@x", "go now"]
        );
        let resumed = claude_args(Path::new(SETTINGS), "ignored", Some("sid-9"), &extra);
        assert_eq!(
            after_claude_prefix(&resumed),
            vec!["--settings", SETTINGS, "--channels", "plugin:discord@x", "--resume", "sid-9"]
        );
    }

    /// A profile threaded through `launch_args` reaches the Claude argv (the
    /// whole-launch path, not just the bare `claude_args`): `--channels` is
    /// present for a profiled tab and absent for a plain one.
    #[test]
    fn launch_args_apply_profile_extra_args_for_claude() {
        let dir = tempfile::tempdir().unwrap();
        let context = ctx();
        let profile = LaunchProfile {
            extra_args: vec!["--channels".into(), "plugin:discord@x".into()],
            ..Default::default()
        };
        let spec = LaunchSpec { launch_profile: Some(&profile), ..spec7(&context, "go", None, dir.path()) };
        let args = AgentProvider::Claude.launch_args(&spec);
        assert!(args.windows(2).any(|w| w == ["--channels", "plugin:discord@x"]), "{args:?}");
        let plain = spec7(&context, "go", None, dir.path());
        assert!(!AgentProvider::Claude.launch_args(&plain).iter().any(|a| a == "--channels"));
    }

    /// `resume_only` gates only the fresh cwd-seed: a resume gets the profile,
    /// a brand-new tab does not; a normal profile seeds on both.
    #[test]
    fn resume_only_profile_seeds_on_resume_but_not_fresh() {
        let guarded = LaunchProfile { resume_only: true, ..Default::default() };
        assert!(guarded.seeds_on(true), "resume must get it");
        assert!(!guarded.seeds_on(false), "a fresh tab must not");
        let normal = LaunchProfile::default();
        assert!(normal.seeds_on(true) && normal.seeds_on(false));
    }

    /// `resume_only` round-trips through serde and defaults to false for an
    /// older profile JSON that predates the field.
    #[test]
    fn resume_only_serde_default_false() {
        let p: LaunchProfile = serde_json::from_str(r#"{"extra_args":["--chrome"]}"#).unwrap();
        assert!(!p.resume_only);
        let p2: LaunchProfile = serde_json::from_str(r#"{"resume_only":true}"#).unwrap();
        assert!(p2.resume_only);
    }

    // --- A3: the abstraction ------------------------------------------------
    //
    // The argv expectations below are LITERAL captures of what the pre-A3
    // inline branches (`term::spawn_agent`, `Tab::respawn`) produced for the
    // same inputs, printed from the old code before it was moved. They pin
    // the refactor as byte-for-byte behaviour-preserving; if one of these
    // ever needs to change, that is a launch-behaviour change, not a tidy-up.
    //
    // A4 was such a change, made deliberately: the Claude expectations gained
    // `--settings <hooks::tab_settings_file(7)>` and nothing else. Codex's
    // are untouched.

    // The fixture paths are absolute on the platform under test: a `D:\\`
    // path has no parent on Unix, which would change the argv for reasons
    // that have nothing to do with the launch logic. Windows keeps the
    // original literals.
    const REPO_DOT_PTERMINAL: &str = if cfg!(windows) { "D:\\repo\\.pterminal" } else { "/repo/.pterminal" };

    fn ctx() -> AgentContext {
        let dir = Path::new(REPO_DOT_PTERMINAL);
        AgentContext {
            shared_md: Some(dir.join("shared.md")),
            agent_readme: Some(dir.join("README-agents.md")),
        }
    }

    const HELPER: &str = if cfg!(windows) { "C:\\Program Files\\pTerminal\\pterm_hook.exe" } else { "/opt/pTerminal/pterm_hook" };

    /// A `LaunchSpec` for tab 7 with every field the argv tests vary
    /// defaulted; `cwd` is a fresh temp dir so a Claude `launch` (which
    /// strips old hook entries there) never looks at a real checkout.
    fn spec7<'a>(context: &'a AgentContext, prompt: &'a str, resume: Option<&'a str>, cwd: &'a Path) -> LaunchSpec<'a> {
        LaunchSpec {
            tab_id: 7,
            title: "fix \"login\"",
            prompt,
            resume_session: resume,
            context,
            hook_helper: Some(Path::new(HELPER)),
            cwd,
            launch_profile: None,
        }
    }

    /// The Codex `notify` override, exactly as the old code serialised it:
    /// a JSON array with backslashes doubled. The events-file half depends
    /// on the machine's temp dir, so it is built from `hooks::events_file`
    /// with a plain `\`→`\\` doubling (not serde, so the test doesn't
    /// re-derive the value under test with the code under test).
    fn expected_notify(id: u64) -> String {
        let events = hooks::events_file(id).to_string_lossy().replace('\\', "\\\\");
        let helper = HELPER.replace('\\', "\\\\");
        format!("notify=[\"{helper}\",\"CodexNotify\",\"{events}\"]")
    }

    /// The `--settings` value for tab 7: the machine's temp dir plus the
    /// fixed `pterminal\tab-7.settings.json` tail, checked here so the argv
    /// tests below can use `hooks::tab_settings_file` without re-deriving
    /// the value under test with the code under test.
    fn expected_settings(id: u64) -> String {
        let path = hooks::tab_settings_file(id).to_string_lossy().into_owned();
        let sep = std::path::MAIN_SEPARATOR;
        let tail = format!("{sep}pterminal{sep}tab-{id}.settings.json");
        assert!(path.ends_with(&tail), "{path}");
        assert!(path.starts_with(&std::env::temp_dir().to_string_lossy().into_owned()), "{path}");
        path
    }

    #[cfg(windows)]
    const CODEX_DEV_INSTRUCTIONS: &str = "developer_instructions=\"You are the pTerminal agent named fix \\\"login\\\".\\nRead D:\\\\repo\\\\.pterminal\\\\shared.md for shared context and coordination instructions.\\nRead D:\\\\repo\\\\.pterminal\\\\README-agents.md for shared context and coordination instructions.\\n\"";
    #[cfg(not(windows))]
    const CODEX_DEV_INSTRUCTIONS: &str = "developer_instructions=\"You are the pTerminal agent named fix \\\"login\\\".\\nRead /repo/.pterminal/shared.md for shared context and coordination instructions.\\nRead /repo/.pterminal/README-agents.md for shared context and coordination instructions.\\n\"";
    const CODEX_WRITABLE_ROOTS: &str = if cfg!(windows) {
        "sandbox_workspace_write.writable_roots=[\"D:\\\\repo\\\\.pterminal\"]"
    } else {
        "sandbox_workspace_write.writable_roots=[\"/repo/.pterminal\"]"
    };

    #[test]
    fn claude_launch_fresh_with_prompt_matches_old_spawn_agent() {
        let dir = tempfile::tempdir().unwrap();
        let context = ctx();
        let launch = AgentProvider::Claude
            .launch(&spec7(&context, "do the thing \"quoted\"", None, dir.path()))
            .unwrap();
        assert_eq!(launch.program, crate::platform::npm_cli("claude").program);
        assert_eq!(
            after_claude_prefix(&launch.args),
            vec!["--settings".to_string(), expected_settings(7), "do the thing quoted".into()]
        );
    }

    #[test]
    fn claude_launch_resume_matches_old_spawn_agent() {
        let dir = tempfile::tempdir().unwrap();
        let context = ctx();
        let launch = AgentProvider::Claude
            .launch(&spec7(&context, "ignored", Some("sess-abc"), dir.path()))
            .unwrap();
        assert_eq!(launch.program, crate::platform::npm_cli("claude").program);
        assert_eq!(
            after_claude_prefix(&launch.args),
            vec!["--settings".to_string(), expected_settings(7), "--resume".into(), "sess-abc".into()]
        );
    }

    /// Respawn of a tab with no known session id is the bare `cmd /c claude`
    /// the old `Tab::respawn` hard-coded (plus A4's `--settings`): no
    /// prompt, no `--resume`.
    #[test]
    fn claude_relaunch_without_session_matches_old_respawn() {
        let dir = tempfile::tempdir().unwrap();
        let launch = AgentProvider::Claude
            .relaunch(7, "fix \"login\"", &ctx(), Some(Path::new(HELPER)), dir.path(), None, None)
            .unwrap();
        assert_eq!(launch.program, crate::platform::npm_cli("claude").program);
        assert_eq!(
            after_claude_prefix(&launch.args),
            vec!["--settings".to_string(), expected_settings(7)]
        );
    }

    /// Respawn of a tab that knows its session id continues that session
    /// (`--resume <sid>`, no prompt) — the fix for "Restart after the child
    /// crashed with -1073740791 started a brand-new conversation".
    #[test]
    fn claude_relaunch_with_session_resumes_it() {
        let dir = tempfile::tempdir().unwrap();
        let launch = AgentProvider::Claude
            .relaunch(7, "fix \"login\"", &ctx(), Some(Path::new(HELPER)), dir.path(), Some("sess-crashed"), None)
            .unwrap();
        assert_eq!(launch.program, crate::platform::npm_cli("claude").program);
        assert_eq!(
            after_claude_prefix(&launch.args),
            vec![
                "--settings".to_string(),
                expected_settings(7),
                "--resume".into(),
                "sess-crashed".into()
            ]
        );
    }

    #[test]
    fn codex_launch_fresh_with_prompt_matches_old_spawn_agent() {
        let context = ctx();
        assert_eq!(
            AgentProvider::Codex.launch_args(&spec7(&context, "do the thing \"quoted\"", None, Path::new("D:\\repo"))),
            vec![
                "--no-alt-screen".to_string(),
                "-c".into(),
                CODEX_WRITABLE_ROOTS.into(),
                "-c".into(),
                CODEX_DEV_INSTRUCTIONS.into(),
                "-c".into(),
                expected_notify(7),
                "--".into(),
                "do the thing \"quoted\"".into(),
            ]
        );
    }

    #[test]
    fn codex_launch_resume_matches_old_spawn_agent() {
        let context = ctx();
        assert_eq!(
            AgentProvider::Codex.launch_args(&spec7(&context, "ignored", Some("sess-abc"), Path::new("D:\\repo"))),
            vec![
                "--no-alt-screen".to_string(),
                "-c".into(),
                CODEX_WRITABLE_ROOTS.into(),
                "-c".into(),
                CODEX_DEV_INSTRUCTIONS.into(),
                "-c".into(),
                expected_notify(7),
                "resume".into(),
                "sess-abc".into(),
            ]
        );
    }

    /// Respawn keeps the stored coordination paths and the notify command
    /// (the old `respawn` passed `codex_shared`/`codex_readme` through) and
    /// drops the prompt; with no known session id it starts fresh.
    #[test]
    fn codex_relaunch_args_match_old_respawn() {
        let context = ctx();
        assert_eq!(
            AgentProvider::Codex.relaunch_args(7, "fix \"login\"", &context, Some(Path::new(HELPER)), Path::new("D:\\repo"), None, None),
            vec![
                "--no-alt-screen".to_string(),
                "-c".into(),
                CODEX_WRITABLE_ROOTS.into(),
                "-c".into(),
                CODEX_DEV_INSTRUCTIONS.into(),
                "-c".into(),
                expected_notify(7),
            ]
        );
    }

    /// A Codex restart with a captured session id is `codex resume <sid>`,
    /// the same shape `resume_saved_tabs` launches on app relaunch.
    #[test]
    fn codex_relaunch_args_with_session_resume_it() {
        let context = ctx();
        let args = AgentProvider::Codex.relaunch_args(
            7,
            "fix \"login\"",
            &context,
            Some(Path::new(HELPER)),
            Path::new("D:\\repo"),
            Some("abc-123"),
            None,
        );
        assert_eq!(&args[args.len() - 2..], ["resume", "abc-123"]);
        assert!(!args.iter().any(|a| a == "--"), "a resume carries no prompt");
    }

    /// A shell-like context (no paths, no helper): no writable root, no
    /// `notify`, just the instructions — the old `codex_args(7, "fix", None,
    /// None, "", None, None)` output.
    #[test]
    fn codex_launch_without_context_or_helper_matches_old_output() {
        let context = AgentContext::default();
        let spec = LaunchSpec {
            tab_id: 7,
            title: "fix",
            prompt: "",
            resume_session: None,
            context: &context,
            hook_helper: None,
            cwd: Path::new("D:\\repo"),
            launch_profile: None,
        };
        assert_eq!(
            AgentProvider::Codex.launch_args(&spec),
            vec![
                "--no-alt-screen".to_string(),
                "-c".into(),
                "developer_instructions=\"You are the pTerminal agent named fix.\\n\"".into(),
            ]
        );
    }

    /// `relaunch` is exactly `launch` with an empty prompt and the tab's
    /// known session id (or none) as the resume target — for both providers,
    /// so the two can never drift apart again.
    ///
    /// Compares the pure argv halves (`relaunch_args` vs `launch_args`), not
    /// `relaunch` itself: the Codex arm of `relaunch` resolves `codex.exe` on
    /// PATH, which made this test pass on the dev box and fail the v0.1.26
    /// release run on a CI runner with no Codex. `claude_relaunch` above
    /// still exercises the real `relaunch` path for the provider every
    /// machine has. `relaunch` and `relaunch_args` share `relaunch_spec`, so
    /// this comparison covers what `relaunch` actually sends.
    #[test]
    fn relaunch_is_launch_with_no_prompt_and_the_known_session() {
        let dir = tempfile::tempdir().unwrap();
        let context = ctx();
        for provider in AgentProvider::ALL {
            for resume in [None, Some("sess-xyz")] {
                let spec = spec7(&context, "", resume, dir.path());
                assert_eq!(
                    provider.relaunch_args(7, "fix \"login\"", &context, Some(Path::new(HELPER)), dir.path(), resume, None),
                    provider.launch_args(&spec),
                    "{provider:?} resume={resume:?}"
                );
            }
        }
    }

    #[test]
    fn capabilities_per_provider() {
        let c = AgentProvider::Claude;
        let x = AgentProvider::Codex;
        assert!(c.supports_handoff() && !x.supports_handoff());
        assert!(c.supports_context_readout() && !x.supports_context_readout());
        assert_eq!(c.status_on_enter(), None);
        assert_eq!(x.status_on_enter(), Some(AgentStatus::Unknown));
        assert_eq!(c.hover_note(), None);
        assert_eq!(
            x.hover_note(),
            Some("Status reflects turn completion; approval and subagent tracking are unavailable.")
        );
    }

    // --- A4: per-tab status capture -----------------------------------------

    /// A Claude launch writes the tab's settings file (the one argv names)
    /// with the launch's own title/paths/helper, and leaves the checkout
    /// alone: no `.claude/` appears in `cwd`.
    #[test]
    fn claude_launch_writes_the_per_tab_settings_it_names_and_not_the_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let context = ctx();
        let id = 990_107;
        let spec = LaunchSpec { tab_id: id, ..spec7(&context, "go", None, dir.path()) };
        let launch = AgentProvider::Claude.launch(&spec).unwrap();
        let named = PathBuf::from(&after_claude_prefix(&launch.args)[1]);
        assert_eq!(named, hooks::tab_settings_file(id));
        let text = std::fs::read_to_string(&named).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let inject = v["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str().unwrap();
        if cfg!(windows) {
            assert_eq!(
                inject,
                "cmd /c type \"D:\\repo\\.pterminal\\shared.md\" & echo. & type \"D:\\repo\\.pterminal\\README-agents.md\" & echo. & echo You are agent \"fix \"login\"\"."
            );
        } else {
            assert_eq!(
                inject,
                "cat '/repo/.pterminal/shared.md'; echo; cat '/repo/.pterminal/README-agents.md'; echo; echo You are agent \"fix \"login\"\"."
            );
        }
        let stop = v["hooks"]["Stop"][0]["hooks"][0]["command"].as_str().unwrap();
        if cfg!(windows) {
            assert_eq!(stop, format!("\"{HELPER}\" Stop \"{}\"", hooks::events_file(id).display()));
        } else {
            assert_eq!(stop, format!("'{HELPER}' Stop '{}'", hooks::events_file(id).display()));
        }
        assert!(!dir.path().join(".claude").exists(), "a launch must not write into the checkout");
        let _ = std::fs::remove_file(named);
    }

    /// The migration runs on every Claude launch: an older pTerminal's
    /// entries in `cwd`'s `settings.local.json` are gone afterwards, the
    /// user's own settings are not. Codex never opens the file (a Codex
    /// launch needs the executable, so only `launch_args` is exercised —
    /// which touches no file at all).
    #[test]
    fn claude_launch_strips_stale_checkout_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        let stale = format!(
            "{{\"hooks\":{{\"Stop\":[{{\"hooks\":[{{\"type\":\"command\",\"command\":{}}}]}}]}},\"permissions\":{{\"allow\":[\"Bash(npm:*)\"]}}}}",
            serde_json::to_string(&format!("\"{HELPER}\" Stop \"{}\"", hooks::events_file(3).display())).unwrap()
        );
        std::fs::write(claude.join("settings.local.json"), &stale).unwrap();
        let context = ctx();
        let id = 990_108;
        AgentProvider::Claude.launch(&LaunchSpec { tab_id: id, ..spec7(&context, "", None, dir.path()) }).unwrap();
        assert_eq!(
            std::fs::read_to_string(claude.join("settings.local.json")).unwrap(),
            "{\"permissions\":{\"allow\":[\"Bash(npm:*)\"]}}"
        );
        let _ = std::fs::remove_file(hooks::tab_settings_file(id));
    }

    #[test]
    fn all_lists_every_provider_once_and_cli_names_round_trip() {
        assert_eq!(AgentProvider::ALL, [AgentProvider::Claude, AgentProvider::Codex]);
        assert_eq!(AgentProvider::from_cli_name("claude"), Some(AgentProvider::Claude));
        assert_eq!(AgentProvider::from_cli_name("codex"), Some(AgentProvider::Codex));
        assert_eq!(AgentProvider::from_cli_name("Claude"), None, "case-sensitive like serde");
        assert_eq!(AgentProvider::from_cli_name(""), None);
        // The CLI spelling IS the serde spelling.
        for p in AgentProvider::ALL {
            let json = serde_json::to_string(&p).unwrap();
            assert_eq!(AgentProvider::from_cli_name(json.trim_matches('"')), Some(p));
        }
    }
}
