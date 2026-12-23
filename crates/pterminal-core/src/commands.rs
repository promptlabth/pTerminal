//! CLI entry point for `pterminal resume --id <sid> [--dir <path>]`.
//!
//! A user (or, in practice, Claude Code's `SessionStart` hook re-invoking the
//! CLI on `claude --resume`) runs `pterminal resume` from a shell. We can't
//! just spawn a second GUI window pointed at the session: if pTerminal is
//! already running we want the *existing* window to pick up the resumed tab.
//! So the CLI writes a small "command file" describing the request and either
//! (a) finds that another process holds the instance lock ([`claim`]) and
//! lets it notice the file on its own (Task 2's startup/poll drain), or (b)
//! falls through to a normal GUI launch, which will drain the file itself
//! once it starts. A plain second launch does the same with a request to come
//! to the front ([`take_focus_request`]).
//!
//! Command files live in `commands_dir()` (`<state base>/commands/`) as
//! `resume-<millis>-<pid>.json`, one per invocation — plain enough that a
//! background poll can glob `*.json`, parse, and delete without any locking.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A parsed `pterminal resume` invocation, ready to be written to a command
/// file for the (running or about-to-start) GUI process to pick up.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResumeCmd {
    #[serde(default)]
    pub provider: crate::provider::AgentProvider,
    pub session_id: String,
    pub dir: PathBuf,
    /// The workspace to resume INTO (its `repo_path`), created if none matches.
    /// `None` → the workspace IS `dir` (the original behaviour). When set, the
    /// tab lives in this workspace but runs in `dir` (as its `cwd_override`),
    /// so a script can resume several sessions into ONE workspace each rooted
    /// at its own dir. `#[serde(default)]` for commands written before the flag.
    #[serde(default)]
    pub workspace: Option<PathBuf>,
}

fn usage() -> String {
    "usage: pterminal resume --id <session-id> [--dir <path>] [--workspace <path>] [--provider claude|codex]".to_string()
}

/// Session ids are UUID-shaped (hyphens + hex): an allowlist of ASCII
/// alphanumerics and `-` only. The id ends up embedded in a filename
/// (`write_command`) and later a resumed command line (Task 2/3), so only
/// safe characters are permitted. This allowlist is stricter than strictly
/// necessary but simple and safe.
fn is_valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Parses `std::env::args()`-shaped argv (`args[0]` is the program name).
///
/// `None` means "no subcommand" — the caller should launch the GUI normally.
/// `Some(Err(usage))` means bad input — the caller should print it and exit
/// non-zero. `Some(Ok(cmd))` is a fully-validated resume request.
pub fn parse_args(args: &[String]) -> Option<Result<ResumeCmd, String>> {
    let sub = args.get(1)?;
    if sub != "resume" {
        // Any other args[1] is a usage error, not "no subcommand": this
        // reserves the whole `pterminal <word>` namespace for future
        // subcommands instead of silently launching the GUI on a typo.
        return Some(Err(usage()));
    }

    // `--provider` defaults to the same provider a saved tab without the
    // field deserialises to (`AgentProvider::default()`), so an old-style
    // `pterminal resume --id ...` keeps meaning what it always did.
    let mut provider = crate::provider::AgentProvider::default();
    let mut id: Option<String> = None;
    let mut dir: Option<PathBuf> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--provider" => {
                provider = match args.get(i + 1).and_then(|v| crate::provider::AgentProvider::from_cli_name(v)) {
                    Some(p) => p,
                    None => return Some(Err(usage())),
                };
                i += 2;
            }
            "--id" => {
                let Some(v) = args.get(i + 1) else { return Some(Err(usage())) };
                id = Some(v.clone());
                i += 2;
            }
            "--dir" => {
                let Some(v) = args.get(i + 1) else { return Some(Err(usage())) };
                dir = Some(PathBuf::from(v));
                i += 2;
            }
            "--workspace" => {
                let Some(v) = args.get(i + 1) else { return Some(Err(usage())) };
                workspace = Some(PathBuf::from(v));
                i += 2;
            }
            other => return Some(Err(format!("unknown flag: {other}\n{}", usage()))),
        }
    }

    let id = match id {
        Some(id) if is_valid_id(&id) => id,
        _ => return Some(Err(usage())),
    };

    let dir = match dir {
        Some(d) => {
            // Absolutize relative paths against the invoking process's cwd
            if d.is_absolute() {
                d
            } else {
                match std::env::current_dir() {
                    Ok(cwd) => cwd.join(d),
                    Err(e) => {
                        return Some(Err(format!("--dir is relative and could not determine current directory: {e}")));
                    }
                }
            }
        }
        None => match std::env::current_dir() {
            Ok(d) => d,
            Err(e) => {
                return Some(Err(format!("--dir not given and could not determine current directory: {e}")));
            }
        },
    };

    // Absolutize `--workspace` the same way as `--dir` (relative against the
    // invoking cwd), so the running instance matches it against stored
    // `repo_path`s unambiguously.
    let workspace = match workspace {
        None => None,
        Some(w) if w.is_absolute() => Some(w),
        Some(w) => match std::env::current_dir() {
            Ok(cwd) => Some(cwd.join(w)),
            Err(e) => {
                return Some(Err(format!("--workspace is relative and could not determine current directory: {e}")));
            }
        },
    };

    Some(Ok(ResumeCmd { provider, session_id: id, dir, workspace }))
}

/// Where command files live for the real app: `<state base>/commands/`.
pub fn commands_dir() -> PathBuf {
    commands_dir_in(&crate::state::default_base())
}

fn commands_dir_in(base: &Path) -> PathBuf {
    base.join("commands")
}

/// Writes `cmd` as a new, uniquely-named JSON file in `commands_dir()` and
/// returns its path. Filenames only need to be unique per-process (a single
/// `pterminal resume` invocation writes exactly one file), so
/// millis-since-epoch + pid is enough without adding a lock or a counter.
pub fn write_command(cmd: &ResumeCmd) -> anyhow::Result<PathBuf> {
    write_command_in(cmd, &commands_dir())
}

fn write_command_in(cmd: &ResumeCmd, dir: &Path) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let pid = std::process::id();
    let path = dir.join(format!("resume-{millis}-{pid}.json"));
    std::fs::write(&path, serde_json::to_string_pretty(cmd)?)?;
    Ok(path)
}

/// Drains every `*.json` file in `commands_dir()`: parses each as a
/// [`ResumeCmd`], deletes it regardless of whether it parsed, and returns the
/// successfully-parsed commands plus a count of malformed files. A missing
/// directory (nothing has ever written a command) is not an error — it's
/// just an empty drain.
///
/// Consumed by Task 2's startup/poll drain (`PtApp::drain_resume_commands`
/// in `app.rs`, called from both `PtApp::new` and `drain_events`).
pub fn read_and_delete_commands() -> (Vec<ResumeCmd>, usize) {
    read_and_delete_commands_in(&commands_dir())
}

fn read_and_delete_commands_in(dir: &Path) -> (Vec<ResumeCmd>, usize) {
    let entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return (Vec::new(), 0), // missing dir => empty, not an error
    };

    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("json")))
        .collect();
    paths.sort();

    let mut cmds = Vec::new();
    let mut malformed = 0usize;
    for path in paths {
        match std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<ResumeCmd>(&t).ok()) {
            Some(cmd) => {
                // Re-validate the session id to ensure it meets security requirements
                if is_valid_id(&cmd.session_id) {
                    cmds.push(cmd);
                } else {
                    malformed += 1;
                }
            }
            None => malformed += 1,
        }
        let _ = std::fs::remove_file(&path);
    }
    (cmds, malformed)
}

/// Who owns the state directory, as far as [`claim`] could tell.
#[derive(Debug)]
pub enum Claim {
    /// This process. Keep the file until exit: closing it, or dying, is what
    /// releases the lock.
    Ours(std::fs::File),
    /// Another process, which has the request now.
    HandedOver,
    /// The file system has no locks, or the directory is not writable.
    Unknown,
}

/// How long [`claim`] waits: a relaunch by the updater can overlap with the
/// old process still closing its tabs.
pub const CLAIM_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Takes the lock that makes this the only window on `base`. While another
/// process holds it, `request` (a command file; a request to come to the
/// front when `None`) waits there for that process to take. An owner that is
/// closing takes nothing and frees the lock instead, so both are watched.
pub fn claim(base: &Path, request: Option<PathBuf>, wait: std::time::Duration) -> Claim {
    let deadline = std::time::Instant::now() + wait;
    let mut request = request;
    loop {
        match try_instance_lock(base) {
            Ok(file) => return Claim::Ours(file),
            Err(std::fs::TryLockError::Error(_)) => return Claim::Unknown,
            Err(std::fs::TryLockError::WouldBlock) => {}
        }
        if request.is_none() {
            request = write_focus_request(base).ok();
        }
        let taken = request.as_ref().is_some_and(|r| !r.exists());
        if taken || std::time::Instant::now() >= deadline {
            return Claim::HandedOver;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn try_instance_lock(base: &Path) -> Result<std::fs::File, std::fs::TryLockError> {
    let open = || {
        std::fs::create_dir_all(base)?;
        std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(base.join("instance.lock"))
    };
    // Not append: Windows refuses to lock a handle without write access.
    let file = open().map_err(std::fs::TryLockError::Error)?;
    file.try_lock()?;
    Ok(file)
}

/// Not `.json`: that is what [`read_and_delete_commands`] picks up.
fn focus_request_file(base: &Path) -> PathBuf {
    commands_dir_in(base).join("focus.request")
}

fn write_focus_request(base: &Path) -> std::io::Result<PathBuf> {
    let path = focus_request_file(base);
    std::fs::create_dir_all(commands_dir_in(base))?;
    std::fs::write(&path, "")?;
    Ok(path)
}

/// Whether a second launch has asked this window to come to the front since
/// the last call.
pub fn take_focus_request(base: &Path) -> bool {
    std::fs::remove_file(focus_request_file(base)).is_ok()
}

/// True if another `pterminal(.exe)` process (any pid other than our own) is
/// currently running. Used by the CLI branch, when [`claim`] cannot tell, to
/// decide whether to hand the resume request off to a running instance (and
/// exit) or fall through to launching the GUI itself. Follows resources.rs's sysinfo usage pattern.
pub fn another_instance_running() -> bool {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    let self_pid = std::process::id();
    sys.processes().iter().any(|(pid, proc)| {
        if pid.as_u32() == self_pid {
            return false;
        }
        let name = proc.name().to_string_lossy().to_lowercase();
        name == "pterminal" || name == "pterminal.exe"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_provider_selection_and_legacy_commands() {
        let args: Vec<String> = ["pterminal", "resume", "--provider", "codex", "--id", "abc-123"]
            .iter().map(|s| s.to_string()).collect();
        let cmd = parse_args(&args).unwrap().unwrap();
        assert_eq!(cmd.provider, crate::provider::AgentProvider::Codex);
        let json = serde_json::to_string(&cmd).unwrap();
        assert_eq!(serde_json::from_str::<ResumeCmd>(&json).unwrap(), cmd);
        let old: ResumeCmd = serde_json::from_str(r#"{"session_id":"abc-123","dir":"repo"}"#).unwrap();
        assert_eq!(old.provider, crate::provider::AgentProvider::Claude);
        let mut invalid = args;
        invalid[3] = "unknown".into();
        assert!(parse_args(&invalid).unwrap().is_err());
    }
    use std::path::{Path, PathBuf};

    // ---- claim ----

    #[test]
    fn a_second_instance_hands_its_request_to_the_first() {
        let base = tempfile::tempdir().unwrap();
        let long = std::time::Duration::from_secs(20);
        let Claim::Ours(first) = claim(base.path(), None, long) else { panic!("must be free") };
        assert!(!take_focus_request(base.path()), "nobody asked yet");

        // The first window takes the request when its watcher reports it.
        let dir = base.path().to_path_buf();
        let window = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + long;
            while !take_focus_request(&dir) {
                assert!(std::time::Instant::now() < deadline, "no request arrived");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        assert!(matches!(claim(base.path(), None, long), Claim::HandedOver));
        window.join().unwrap();

        // It hangs: give up, but leave the resume command for it.
        let cmd = ResumeCmd {
            provider: Default::default(),
            session_id: "abc-123".into(),
            dir: base.path().into(),
            workspace: None,
        };
        let file = write_command_in(&cmd, &commands_dir_in(base.path())).unwrap();
        let short = std::time::Duration::from_millis(100);
        assert!(matches!(claim(base.path(), Some(file.clone()), short), Claim::HandedOver));
        assert!(file.exists());
        assert!(!take_focus_request(base.path()), "a resume command is the whole request");
        drop(first);
    }

    #[test]
    fn a_relaunch_waits_for_the_old_process_to_let_go() {
        let base = tempfile::tempdir().unwrap();
        let Claim::Ours(old) = claim(base.path(), None, CLAIM_WAIT) else { panic!("must be free") };
        let closing = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(old);
        });
        assert!(matches!(claim(base.path(), None, std::time::Duration::from_secs(20)), Claim::Ours(_)));
        closing.join().unwrap();
    }

    #[test]
    fn no_lock_support_does_not_stop_the_launch() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("instance.lock")).unwrap();
        assert!(matches!(claim(base.path(), None, CLAIM_WAIT), Claim::Unknown));
    }

    // ---- parse_args ----

    #[test]
    fn no_subcommand_returns_none() {
        let args = vec!["pterminal".to_string()];
        assert!(parse_args(&args).is_none());
    }

    #[test]
    fn resume_with_id_defaults_dir_to_cwd() {
        let args = vec!["pterminal".into(), "resume".into(), "--id".into(), "abc123".into()];
        let cmd = parse_args(&args).expect("Some").expect("Ok");
        assert_eq!(cmd.session_id, "abc123");
        assert_eq!(cmd.dir, std::env::current_dir().unwrap());
    }

    // An absolute path on the platform under test (`C:\…` is relative on Unix).
    const SOME_PATH: &str = if cfg!(windows) { "C:\\some\\path" } else { "/some/path" };
    const OTHER_PATH: &str = if cfg!(windows) { "C:\\team\\ws" } else { "/team/ws" };
    const ABSOLUTE_PATH: &str = if cfg!(windows) { "C:\\absolute\\path" } else { "/absolute/path" };

    #[test]
    fn resume_with_dir_uses_given_dir() {
        let args = vec![
            "pterminal".into(), "resume".into(),
            "--id".into(), "abc123".into(),
            "--dir".into(), SOME_PATH.into(),
        ];
        let cmd = parse_args(&args).expect("Some").expect("Ok");
        assert_eq!(cmd.dir, PathBuf::from(SOME_PATH));
        assert_eq!(cmd.workspace, None, "no --workspace → None (workspace is the dir)");
    }

    #[test]
    fn resume_with_workspace_is_parsed_separately_from_dir() {
        let args = vec![
            "pterminal".into(), "resume".into(),
            "--id".into(), "abc123".into(),
            "--dir".into(), SOME_PATH.into(),
            "--workspace".into(), OTHER_PATH.into(),
        ];
        let cmd = parse_args(&args).expect("Some").expect("Ok");
        assert_eq!(cmd.dir, PathBuf::from(SOME_PATH));
        assert_eq!(cmd.workspace, Some(PathBuf::from(OTHER_PATH)), "the tab's dir and its workspace are independent");
    }

    #[test]
    fn missing_id_is_error() {
        let args = vec!["pterminal".into(), "resume".into()];
        assert!(parse_args(&args).expect("Some").is_err());
    }

    #[test]
    fn empty_id_is_error() {
        let args = vec!["pterminal".into(), "resume".into(), "--id".into(), "".into()];
        assert!(parse_args(&args).expect("Some").is_err());
    }

    #[test]
    fn id_with_forward_slash_is_error() {
        let args = vec!["pterminal".into(), "resume".into(), "--id".into(), "a/b".into()];
        assert!(parse_args(&args).expect("Some").is_err());
    }

    #[test]
    fn id_with_backslash_is_error() {
        let args = vec!["pterminal".into(), "resume".into(), "--id".into(), "a\\b".into()];
        assert!(parse_args(&args).expect("Some").is_err());
    }

    #[test]
    fn id_with_dot_is_error() {
        let args = vec!["pterminal".into(), "resume".into(), "--id".into(), "a.b".into()];
        assert!(parse_args(&args).expect("Some").is_err());
    }

    #[test]
    fn id_with_dotdot_is_error() {
        let args = vec!["pterminal".into(), "resume".into(), "--id".into(), "..".into()];
        assert!(parse_args(&args).expect("Some").is_err());
    }

    #[test]
    fn id_with_ampersand_is_error() {
        let args = vec!["pterminal".into(), "resume".into(), "--id".into(), "abc&calc".into()];
        assert!(parse_args(&args).expect("Some").is_err());
    }

    #[test]
    fn id_with_space_is_error() {
        let args = vec!["pterminal".into(), "resume".into(), "--id".into(), "abc calc".into()];
        assert!(parse_args(&args).expect("Some").is_err());
    }

    #[test]
    fn id_with_quote_is_error() {
        let args = vec!["pterminal".into(), "resume".into(), "--id".into(), "abc\"def".into()];
        assert!(parse_args(&args).expect("Some").is_err());
    }

    #[test]
    fn valid_uuid_like_id_is_accepted() {
        let args = vec!["pterminal".into(), "resume".into(), "--id".into(), "550e8400-e29b-41d4-a716-446655440000".into()];
        let cmd = parse_args(&args).expect("Some").expect("Ok");
        assert_eq!(cmd.session_id, "550e8400-e29b-41d4-a716-446655440000");
    }

    #[test]
    fn relative_dir_is_absolutized() {
        let args = vec![
            "pterminal".into(), "resume".into(),
            "--id".into(), "abc123".into(),
            "--dir".into(), "subdir".into(),
        ];
        let cmd = parse_args(&args).expect("Some").expect("Ok");
        let expected = std::env::current_dir().unwrap().join("subdir");
        assert_eq!(cmd.dir, expected);
        assert!(cmd.dir.is_absolute());
    }

    #[test]
    fn absolute_dir_is_unchanged() {
        let args = vec![
            "pterminal".into(), "resume".into(),
            "--id".into(), "abc123".into(),
            "--dir".into(), ABSOLUTE_PATH.into(),
        ];
        let cmd = parse_args(&args).expect("Some").expect("Ok");
        assert_eq!(cmd.dir, PathBuf::from(ABSOLUTE_PATH));
    }

    #[test]
    fn unknown_subcommand_is_error() {
        let args = vec!["pterminal".into(), "bogus".into()];
        assert!(parse_args(&args).expect("Some").is_err());
    }

    #[test]
    fn unknown_flag_is_error() {
        let args = vec![
            "pterminal".into(), "resume".into(),
            "--id".into(), "abc".into(),
            "--weird".into(),
        ];
        assert!(parse_args(&args).expect("Some").is_err());
    }

    #[test]
    fn dangling_id_flag_with_no_value_is_error() {
        let args = vec!["pterminal".into(), "resume".into(), "--id".into()];
        assert!(parse_args(&args).expect("Some").is_err());
    }

    // ---- commands_dir_in ----

    #[test]
    fn commands_dir_in_appends_commands_subdir() {
        let base = Path::new("C:\\fake\\base");
        assert_eq!(commands_dir_in(base), base.join("commands"));
    }

    // ---- write_command_in / read_and_delete_commands_in round trip ----

    #[test]
    fn write_then_drain_round_trip_counts_good_and_malformed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("commands");

        let cmd1 = ResumeCmd { provider: crate::provider::AgentProvider::Claude, session_id: "aaa111".into(), dir: PathBuf::from("C:\\repo1"), workspace: None };
        write_command_in(&cmd1, &dir).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let cmd2 = ResumeCmd { provider: crate::provider::AgentProvider::Claude, session_id: "bbb222".into(), dir: PathBuf::from("C:\\repo2"), workspace: None };
        write_command_in(&cmd2, &dir).unwrap();

        std::fs::write(dir.join("resume-malformed.json"), "not valid json {{{").unwrap();

        let (cmds, malformed) = read_and_delete_commands_in(&dir);
        assert_eq!(cmds.len(), 2, "{cmds:?}");
        assert_eq!(malformed, 1);
        assert!(cmds.iter().any(|c| c.session_id == "aaa111"));
        assert!(cmds.iter().any(|c| c.session_id == "bbb222"));

        let remaining: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert!(remaining.is_empty(), "commands dir should be empty after drain");
    }

    #[test]
    fn read_and_delete_missing_dir_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("does-not-exist");
        let (cmds, malformed) = read_and_delete_commands_in(&dir);
        assert!(cmds.is_empty());
        assert_eq!(malformed, 0);
    }

    #[test]
    fn drain_rejects_invalid_session_id() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("commands");

        // Write a valid command
        let cmd_valid = ResumeCmd { provider: crate::provider::AgentProvider::Claude, session_id: "valid-id-123".into(), dir: PathBuf::from("C:\\repo1"), workspace: None };
        write_command_in(&cmd_valid, &dir).unwrap();

        // Write a command with an invalid session id (contains `&`)
        let cmd_invalid = ResumeCmd { provider: crate::provider::AgentProvider::Claude, session_id: "invalid&id".into(), dir: PathBuf::from("C:\\repo2"), workspace: None };
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let pid = std::process::id();
        let invalid_path = dir.join(format!("resume-{millis}-{pid}-invalid.json"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&invalid_path, serde_json::to_string_pretty(&cmd_invalid).unwrap()).unwrap();

        let (cmds, malformed) = read_and_delete_commands_in(&dir);
        assert_eq!(cmds.len(), 1, "should have exactly one valid command");
        assert_eq!(cmds[0].session_id, "valid-id-123");
        assert_eq!(malformed, 1, "should count the invalid session id as malformed");
    }
}
