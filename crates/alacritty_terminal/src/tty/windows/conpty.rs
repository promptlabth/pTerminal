use log::{info, warn};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{Error, Result};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::{mem, ptr};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, S_OK};
use windows_sys::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LoadLibraryExW,
};
use windows_sys::core::{HRESULT, PWSTR};
use windows_sys::{s, w};

use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, EXTENDED_STARTUPINFO_PRESENT,
    InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, UpdateProcThreadAttribute,
};

use crate::event::{OnResize, WindowSize};
use crate::tty::Options;
use crate::tty::windows::blocking::{UnblockedReader, UnblockedWriter};
use crate::tty::windows::child::ChildExitWatcher;
use crate::tty::windows::{Pty, cmdline, win32_string};

const PIPE_CAPACITY: usize = crate::event_loop::READ_BUFFER_SIZE;

/// Load the pseudoconsole API from conpty.dll if possible, otherwise use the
/// standard Windows API.
///
/// The conpty.dll from the Windows Terminal project
/// supports loading OpenConsole.exe, which offers many improvements and
/// bugfixes compared to the standard conpty that ships with Windows.
///
/// The conpty.dll and OpenConsole.exe files will be searched in PATH and in
/// the directory where Alacritty's executable is located.
type CreatePseudoConsoleFn =
    unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;
type ResizePseudoConsoleFn = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type ClosePseudoConsoleFn = unsafe extern "system" fn(HPCON);

struct ConptyApi {
    create: CreatePseudoConsoleFn,
    resize: ResizePseudoConsoleFn,
    close: ClosePseudoConsoleFn,
    /// pTerminal delta: `CreatePseudoConsole` flags this implementation is
    /// known to accept.
    flags: u32,
}

/// pTerminal delta: `PSEUDOCONSOLE_GLYPH_WIDTH_GRAPHEMES` from the Windows
/// Terminal project's `conpty.h` (MIT). Makes ConPTY measure text by grapheme
/// cluster: a cluster's width is the sum of its codepoints' widths capped at
/// 2, and VS16 counts as 2. That is the measurement modern TUIs assume (an
/// emoji with VS16, a ZWJ family or a skin-tone emoji is one 2-cell
/// cluster), and the grid mirrors it in `Term::input` so the two never
/// disagree about where a cell is. Only the Windows Terminal `conpty.dll`
/// knows this flag; the inbox ConPTY gets 0.
const PSEUDOCONSOLE_GLYPH_WIDTH_GRAPHEMES: u32 = 0x08;

/// pTerminal delta: set once a pseudoconsole has been created through the
/// app-directory `conpty.dll`, so the app and its tests can tell which ConPTY
/// is in use (see [`using_conpty_dll`]).
static USED_CONPTY_DLL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// pTerminal delta: whether the last pseudoconsole was created through the
/// `conpty.dll` shipped next to the executable rather than the inbox ConPTY.
/// `false` until the first terminal is spawned.
pub fn using_conpty_dll() -> bool {
    USED_CONPTY_DLL.load(std::sync::atomic::Ordering::Relaxed)
}

impl ConptyApi {
    fn new() -> Self {
        match Self::load_conpty() {
            Some(conpty) => {
                info!("Using conpty.dll for pseudoconsole");
                USED_CONPTY_DLL.store(true, std::sync::atomic::Ordering::Relaxed);
                conpty
            },
            None => {
                USED_CONPTY_DLL.store(false, std::sync::atomic::Ordering::Relaxed);
                // Cannot load conpty.dll - use the standard Windows API.
                info!("Using Windows API for pseudoconsole");
                Self {
                    create: CreatePseudoConsole,
                    resize: ResizePseudoConsole,
                    close: ClosePseudoConsole,
                    flags: 0,
                }
            },
        }
    }

    /// Try loading ConptyApi from conpty.dll library.
    fn load_conpty() -> Option<Self> {
        type LoadedFn = unsafe extern "system" fn() -> isize;
        unsafe {
            // pTerminal delta: only ever load the conpty.dll shipped next to
            // the executable — never one found through the current directory
            // or PATH, which is both a DLL-planting risk and a way to pick up
            // a version whose behaviour pTerminal was not tested against.
            let hmodule = LoadLibraryExW(
                w!("conpty.dll"),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_APPLICATION_DIR,
            );
            if hmodule.is_null() {
                return None;
            }
            let create_fn = GetProcAddress(hmodule, s!("CreatePseudoConsole"))?;
            let resize_fn = GetProcAddress(hmodule, s!("ResizePseudoConsole"))?;
            let close_fn = GetProcAddress(hmodule, s!("ClosePseudoConsole"))?;

            Some(Self {
                create: mem::transmute::<LoadedFn, CreatePseudoConsoleFn>(create_fn),
                resize: mem::transmute::<LoadedFn, ResizePseudoConsoleFn>(resize_fn),
                close: mem::transmute::<LoadedFn, ClosePseudoConsoleFn>(close_fn),
                flags: PSEUDOCONSOLE_GLYPH_WIDTH_GRAPHEMES,
            })
        }
    }
}

/// RAII Pseudoconsole.
pub struct Conpty {
    pub handle: HPCON,
    api: ConptyApi,
}

impl Drop for Conpty {
    fn drop(&mut self) {
        // XXX: This will block until the conout pipe is drained. Will cause a deadlock if the
        // conout pipe has already been dropped by this point.
        //
        // See PR #3084 and https://docs.microsoft.com/en-us/windows/console/closepseudoconsole.
        unsafe { (self.api.close)(self.handle) }
    }
}

// The ConPTY handle can be sent between threads.
unsafe impl Send for Conpty {}

pub fn new(config: &Options, window_size: WindowSize) -> Result<Pty> {
    let api = ConptyApi::new();
    let mut pty_handle: HPCON = 0;

    // Passing 0 as the size parameter allows the "system default" buffer
    // size to be used. There may be small performance and memory advantages
    // to be gained by tuning this in the future, but it's likely a reasonable
    // start point.
    let (conout, conout_pty_handle) = miow::pipe::anonymous(0)?;
    let (conin_pty_handle, conin) = miow::pipe::anonymous(0)?;

    // Create the Pseudo Console, using the pipes.
    // pTerminal delta: pass the implementation's flags, and if a conpty.dll
    // ever rejects them fall back to the flag-free call rather than panic.
    let conin_raw = conin_pty_handle.as_raw_handle() as HANDLE;
    let conout_raw = conout_pty_handle.as_raw_handle() as HANDLE;
    let create = |flags: u32, out: &mut HPCON| unsafe {
        (api.create)(window_size.into(), conin_raw, conout_raw, flags, out as *mut _)
    };
    let mut result = create(api.flags, &mut pty_handle);
    if result != S_OK && api.flags != 0 {
        info!("CreatePseudoConsole rejected flags {:#x}; retrying without", api.flags);
        result = create(0, &mut pty_handle);
    }

    // pTerminal delta: upstream panicked here.
    if result != S_OK {
        return Err(Error::from_raw_os_error(result));
    }
    let conpty = Conpty { handle: pty_handle as HPCON, api };

    // pTerminal delta: upstream leaked these. The pseudoconsole has its own
    // duplicates; while ours stay open the reader thread never sees the end
    // of the output, so every closed terminal strands it.
    drop(conin_pty_handle);
    drop(conout_pty_handle);

    let mut success;

    // Prepare child process startup info.

    let mut size: usize = 0;

    let mut startup_info_ex: STARTUPINFOEXW = unsafe { mem::zeroed() };

    startup_info_ex.StartupInfo.lpTitle = std::ptr::null_mut() as PWSTR;

    startup_info_ex.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;

    // Setting this flag but leaving all the handles as default (null) ensures the
    // PTY process does not inherit any handles from this Alacritty process.
    startup_info_ex.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;

    // Create the appropriately sized thread attribute list.
    unsafe {
        let failure =
            InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size as *mut usize) > 0;

        // This call was expected to return false.
        if failure {
            return Err(Error::last_os_error());
        }
    }

    let mut attr_list: Box<[u8]> = vec![0; size].into_boxed_slice();

    // Set startup info's attribute list & initialize it
    //
    // Lint failure is spurious; it's because winapi's definition of PROC_THREAD_ATTRIBUTE_LIST
    // implies it is one pointer in size (32 or 64 bits) but really this is just a dummy value.
    // Casting a *mut u8 (pointer to 8 bit type) might therefore not be aligned correctly in
    // the compiler's eyes.
    #[allow(clippy::cast_ptr_alignment)]
    {
        startup_info_ex.lpAttributeList = attr_list.as_mut_ptr() as _;
    }

    unsafe {
        success = InitializeProcThreadAttributeList(
            startup_info_ex.lpAttributeList,
            1,
            0,
            &mut size as *mut usize,
        ) > 0;

        if !success {
            return Err(Error::last_os_error());
        }
    }

    // Set thread attribute list's Pseudo Console to the specified ConPTY.
    unsafe {
        success = UpdateProcThreadAttribute(
            startup_info_ex.lpAttributeList,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            pty_handle as *mut std::ffi::c_void,
            mem::size_of::<HPCON>(),
            ptr::null_mut(),
            ptr::null_mut(),
        ) > 0;

        if !success {
            return Err(Error::last_os_error());
        }
    }

    // Prepare child process creation arguments.
    let cmdline = win32_string(&cmdline(config));
    let cwd = config.working_directory.as_ref().map(win32_string);
    let mut creation_flags = EXTENDED_STARTUPINFO_PRESENT;
    let custom_env_block = convert_custom_env(&config.env);
    let custom_env_block_pointer = match &custom_env_block {
        Some(custom_env_block) => {
            creation_flags |= CREATE_UNICODE_ENVIRONMENT;
            custom_env_block.as_ptr() as *mut std::ffi::c_void
        },
        None => ptr::null_mut(),
    };

    let mut proc_info: PROCESS_INFORMATION = unsafe { mem::zeroed() };
    unsafe {
        success = CreateProcessW(
            ptr::null(),
            cmdline.as_ptr() as PWSTR,
            ptr::null_mut(),
            ptr::null_mut(),
            false as i32,
            creation_flags,
            custom_env_block_pointer,
            cwd.as_ref().map_or_else(ptr::null, |s| s.as_ptr()),
            &mut startup_info_ex.StartupInfo as *mut STARTUPINFOW,
            &mut proc_info as *mut PROCESS_INFORMATION,
        ) > 0;

        if !success {
            return Err(Error::last_os_error());
        }
    }

    // pTerminal delta: `ChildExitWatcher` closes `hProcess`; nothing needs
    // the thread handle.
    unsafe { CloseHandle(proc_info.hThread) };

    let conin = UnblockedWriter::new(conin, PIPE_CAPACITY);
    let conout = UnblockedReader::new(conout, PIPE_CAPACITY);

    let child_watcher = ChildExitWatcher::new(proc_info.hProcess)?;

    Ok(Pty::new(conpty, conout, conin, child_watcher))
}

// Windows environment variables are case-insensitive, and the caller is responsible for
// deduplicating environment variables, so do that here while converting.
//
// https://learn.microsoft.com/en-us/previous-versions/troubleshoot/windows/win32/createprocess-cannot-eliminate-duplicate-variables#environment-variables
fn convert_custom_env(custom_env: &HashMap<String, String>) -> Option<Vec<u16>> {
    // Windows inherits parent's env when no `lpEnvironment` parameter is specified.
    if custom_env.is_empty() {
        return None;
    }

    let mut converted_block = Vec::new();
    let mut all_env_keys = HashSet::new();
    for (custom_key, custom_value) in custom_env {
        let custom_key_os = OsStr::new(custom_key);
        if all_env_keys.insert(custom_key_os.to_ascii_uppercase()) {
            add_windows_env_key_value_to_block(
                &mut converted_block,
                custom_key_os,
                OsStr::new(&custom_value),
            );
        } else {
            warn!(
                "Omitting environment variable pair with duplicate key: \
                 '{custom_key}={custom_value}'"
            );
        }
    }

    // Pull the current process environment after, to avoid overwriting the user provided one.
    for (inherited_key, inherited_value) in std::env::vars_os() {
        if all_env_keys.insert(inherited_key.to_ascii_uppercase()) {
            add_windows_env_key_value_to_block(
                &mut converted_block,
                &inherited_key,
                &inherited_value,
            );
        }
    }

    converted_block.push(0);
    Some(converted_block)
}

// According to the `lpEnvironment` parameter description:
// https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessa#parameters
//
// > An environment block consists of a null-terminated block of null-terminated strings. Each
// string is in the following form:
// >
// > name=value\0
fn add_windows_env_key_value_to_block(block: &mut Vec<u16>, key: &OsStr, value: &OsStr) {
    block.extend(key.encode_wide());
    block.push('=' as u16);
    block.extend(value.encode_wide());
    block.push(0);
}

impl OnResize for Conpty {
    fn on_resize(&mut self, window_size: WindowSize) {
        let result = unsafe { (self.api.resize)(self.handle, window_size.into()) };
        // pTerminal delta: upstream panicked, which killed the PTY thread and
        // froze the terminal without ever reporting an exit.
        if result != S_OK {
            warn!("ResizePseudoConsole failed: {result:#x}");
        }
    }
}

impl From<WindowSize> for COORD {
    fn from(window_size: WindowSize) -> Self {
        let lines = window_size.num_lines;
        let columns = window_size.num_cols;
        COORD { X: columns as i16, Y: lines as i16 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tty::Shell;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    fn size(num_lines: u16, num_cols: u16) -> WindowSize {
        WindowSize { num_lines, num_cols, cell_width: 8, cell_height: 16 }
    }

    fn cmd(args: &[&str]) -> Options {
        Options {
            shell: Some(Shell::new("cmd.exe".into(), args.iter().map(|a| a.to_string()).collect())),
            ..Options::default()
        }
    }

    fn handle_count() -> u32 {
        let mut n = 0;
        assert_ne!(unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) }, 0);
        n
    }

    /// Closing a terminal gives back every handle opening it took: the
    /// console-side pipe ends and the child's process and thread handles.
    #[test]
    fn a_closed_terminal_leaks_no_handles() {
        const ROUNDS: u32 = 30;
        // The first terminal loads DLLs and starts the wait-thread pool.
        drop(new(&cmd(&["/c", "exit"]), size(24, 80)).unwrap());
        let before = handle_count();
        for _ in 0..ROUNDS {
            drop(new(&cmd(&["/c", "exit"]), size(24, 80)).unwrap());
        }
        // Reader and writer threads wind down asynchronously.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut after = handle_count();
        while after >= before + ROUNDS && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
            after = handle_count();
        }
        eprintln!("handles before {before}, after {ROUNDS} terminals {after}");
        assert!(after < before + ROUNDS, "{before} handles grew to {after}");
    }

    #[test]
    fn a_console_that_cannot_be_created_is_an_error_not_a_panic() {
        assert!(new(&cmd(&["/c", "exit"]), size(0, 0)).is_err());
    }
}
