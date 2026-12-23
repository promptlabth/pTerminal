//! `crash.log`: what a panic was, kept on disk because the release build has
//! no console to print it to. Nothing is ever sent anywhere.

use std::io::Write;
use std::path::{Path, PathBuf};

/// A log that has reached this size starts over with the next panic.
const MAX_LOG: u64 = 256 * 1024;

/// Name of threads whose panics are caught and shown where they happened (a
/// diagram that cannot be drawn), so they are neither logged nor announced.
pub const CONTAINED_THREAD: &str = "contained";

fn log_file(base: &Path) -> PathBuf {
    base.join("crash.log")
}

/// Appends every panic to `base`'s crash log, then runs the hook that was
/// installed before. Call it before anything that can panic.
pub fn install(base: PathBuf, version: &'static str) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() != Some(CONTAINED_THREAD) {
            record(&base, version, info);
        }
        previous(info);
    }));
}

/// A panic in here would abort the process, so every failure is ignored; and
/// it takes no lock of our own, since the panicking thread may hold any.
fn record(base: &Path, version: &str, info: &std::panic::PanicHookInfo) {
    let thread = std::thread::current();
    let entry = format!(
        "pTerminal {version} at {}\nthread: {}\nlocation: {}\nmessage: {}\n{}\n\n",
        crate::remote::utc_now(),
        thread.name().unwrap_or("unnamed"),
        info.location().map(|l| l.to_string()).unwrap_or_default(),
        info.payload_as_str().unwrap_or("(not text)"),
        std::backtrace::Backtrace::force_capture(),
    );
    let file = log_file(base);
    let full = std::fs::metadata(&file).is_ok_and(|m| m.len() >= MAX_LOG);
    let _ = std::fs::create_dir_all(base);
    let opened = if full {
        std::fs::File::create(&file)
    } else {
        std::fs::OpenOptions::new().create(true).append(true).open(&file)
    };
    if let Ok(mut f) = opened {
        let _ = f.write_all(&entry.as_bytes()[..entry.len().min(MAX_LOG as usize)]);
    }
}

/// A notice for the user when the log has changed since the last call.
pub fn notice(base: &Path) -> Option<String> {
    let file = log_file(base);
    let meta = std::fs::metadata(&file).ok()?;
    let state = format!("{} {:?}", meta.len(), meta.modified().ok());
    let seen = base.join("crash.seen");
    if std::fs::read_to_string(&seen).is_ok_and(|s| s == state) {
        return None;
    }
    let _ = std::fs::write(&seen, state);
    Some(format!(
        "pTerminal hit an internal error in an earlier session.\nDetails are in {}\nNothing was sent anywhere.",
        file.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// One test, because the panic hook belongs to the whole process.
    #[test]
    fn a_panic_is_logged_once_announced_once_and_passed_on() {
        static PASSED_ON: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("not-created-yet");
        assert_eq!(notice(&base), None);

        std::panic::set_hook(Box::new(|info| {
            if info.payload_as_str() == Some("boom 42") {
                PASSED_ON.fetch_add(1, Ordering::SeqCst);
            }
        }));
        install(base.clone(), "1.2.3");
        let boom = || {
            let t = std::thread::Builder::new().name("crasher".into()).spawn(|| panic!("boom {}", 42));
            assert!(t.unwrap().join().is_err());
        };
        let contained = std::thread::Builder::new().name(CONTAINED_THREAD.into()).spawn(|| panic!("contained"));
        assert!(contained.unwrap().join().is_err());
        assert_eq!(notice(&base), None, "a contained panic is not announced");
        boom();
        assert_eq!(PASSED_ON.load(Ordering::SeqCst), 1);
        let log = std::fs::read_to_string(base.join("crash.log")).unwrap();
        for part in ["pTerminal 1.2.3 at 20", "thread: crasher", "crash.rs:", "message: boom 42", "   0: "] {
            assert!(log.contains(part), "missing {part:?} in:\n{log}");
        }
        assert!(notice(&base).unwrap().contains("crash.log"));
        assert_eq!(notice(&base), None, "announced once");

        std::fs::write(base.join("crash.log"), vec![b'x'; MAX_LOG as usize]).unwrap();
        boom();
        let _ = std::panic::take_hook();
        let log = std::fs::read_to_string(base.join("crash.log")).unwrap();
        assert!((log.len() as u64) < MAX_LOG && log.contains("boom 42"), "a full log starts over");
        assert!(notice(&base).is_some(), "a new crash is announced again");
    }
}
