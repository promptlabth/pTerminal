#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod answers;
mod app;
mod editor;
mod delivery;
mod dialogs;
mod events;
mod handoff;
mod orchestrator;
mod persist;
mod remote_ui;
mod resume;
mod tabs;
mod term;
#[cfg(test)]
mod test_support;
mod ui;
mod watch;
mod workspace;

// A6: the egui-free modules live in the `pterminal-core` library crate (see
// its crate doc for what it owns). They are imported at this crate's root
// under their old names so every `crate::hooks::…` / `crate::state::…` path
// in the app modules resolves exactly as it did when they were `mod`s here —
// the module tree the app sees is unchanged, only where it is compiled moved.
use pterminal_core::{
    commands, git, history, hooks, messages, provider, resources, shared_ctx, state, update,
    watcher,
};

fn main() -> eframe::Result<()> {
    pterminal_core::crash::install(state::default_base(), app::APP_VERSION);

    // Shed the launching Claude session's identity BEFORE anything else (still
    // single-threaded, nothing has read the environment yet): pTerminal is not
    // a Claude session, and if a tab it spawns inherited CLAUDE_CODE_* /
    // CLAUDECODE / CLAUDE_PID it would attach to the launcher's session —
    // surfacing on its Remote Control and messaging socket instead of being an
    // independent root session. No-op when launched from a clean environment.
    pterminal_core::platform::scrub_inherited_session_env();
    pterminal_core::platform::accept_ctrl_c();

    let argv: Vec<String> = std::env::args().collect();
    // `pterminal remote …`: talk to another machine's pTerminal over the
    // tailnet (pterminal_core::remote). A CLI only; never starts the GUI.
    if argv.get(1).map(String::as_str) == Some("remote") {
        std::process::exit(pterminal_core::remote::cli(&argv[2..]));
    }
    let resume = match commands::parse_args(&argv) {
        Some(Err(usage)) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
        Some(Ok(cmd)) => {
            match commands::write_command(&cmd) {
                Ok(file) => Some((cmd.session_id, file)),
                Err(e) => {
                    eprintln!("failed to write resume command: {e}");
                    std::process::exit(2);
                }
            }
        }
        None => None, // no subcommand: normal GUI launch
    };
    // Two windows on one state directory would resume the same sessions and
    // overwrite each other's state.json.
    let request = resume.as_ref().map(|(_, file)| file.clone());
    let claim = commands::claim(&state::default_base(), request, commands::CLAIM_WAIT);
    let other_has_it = match &claim {
        commands::Claim::Ours(_) => false,
        commands::Claim::HandedOver => true,
        commands::Claim::Unknown => resume.is_some() && commands::another_instance_running(),
    };
    if other_has_it {
        if let Some((session_id, _)) = resume {
            println!("sent to running pTerminal (session {session_id})");
        }
        std::process::exit(0);
    }
    // No running instance: launch the GUI normally, holding `claim` until
    // `main` returns. Task 2's startup drain picks up the command file.

    // Window/taskbar icon at runtime. Raw 32x32 RGBA generated alongside
    // assets/icon.ico (see assets/) and embedded — no image decoder needed.
    let icon = eframe::egui::IconData {
        rgba: include_bytes!("../assets/icon_32.rgba").to_vec(),
        width: 32,
        height: 32,
    };
    let opts = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_title("pTerminal")
            .with_icon(icon),
        ..Default::default()
    };
    eframe::run_native(
        "pTerminal",
        opts,
        Box::new(|cc| Ok(Box::new(app::PtApp::new(cc)))),
    )
}
