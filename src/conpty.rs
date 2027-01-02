//! A program in a Windows pseudo console (ConPTY).
//!
//! The base is the backend of pytty (`crates/pytty-pty/src/conpty.rs`), cut to what a holder
//! needs. Batch files are refused: cmd.exe would read their arguments as commands.
//!
//! The console comes from the package of Microsoft in `tyttyy-conpty\\<version>` next to this
//! program, and without it from Windows (ADR 0006).

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::{FreeLibrary, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

/// The version and the SHA-256 of the package, which `scripts/fetch-conpty.sh` reads too.
const PACKAGE: &str = include_str!("../third_party/conpty/package");

/// `PSEUDOCONSOLE_GLYPH_WIDTH_GRAPHEMES` of microsoft/terminal: widths are those of grapheme
/// clusters. Older versions of Windows gave this bit another meaning.
const GRAPHEME_WIDTHS: u32 = 0x8;

type CreateFn = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> i32;
type ResizeFn = unsafe extern "system" fn(HPCON, COORD) -> i32;
type CloseFn = unsafe extern "system" fn(HPCON);

/// One source of pseudo consoles. A console works only with the functions that made it.
#[derive(Clone, Copy)]
struct Api {
    create: CreateFn,
    resize: ResizeFn,
    close: CloseFn,
    flags: u32,
}

const WINDOWS: Api = Api {
    create: CreatePseudoConsole,
    resize: ResizePseudoConsole,
    close: ClosePseudoConsole,
    flags: 0,
};

/// The version of the package that this program was built for. It uses no other one.
fn package_version() -> &'static str {
    PACKAGE
        .lines()
        .find_map(|line| line.strip_prefix("version="))
        .expect("third_party/conpty/package has a version")
}

/// Loads the package from the folder next to this program.
fn load_package() -> io::Result<Api> {
    let exe = crate::paths::own_exe()?;
    let folder = exe.with_file_name("tyttyy-conpty").join(package_version());
    let dll = folder.join("conpty.dll");
    // Without OpenConsole.exe the DLL loads, and then uses another console host.
    for file in [&dll, &folder.join("OpenConsole.exe")] {
        if !file.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} is not there", file.display()),
            ));
        }
    }
    let name: Vec<u16> = dll.as_os_str().encode_wide().chain([0]).collect();
    // The flags keep the working directory and `PATH` out of the search for other DLLs.
    // SAFETY: an absolute path that ends with NUL.
    let module = unsafe {
        LoadLibraryExW(
            name.as_ptr(),
            ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        let err = io::Error::last_os_error();
        return Err(io::Error::new(
            err.kind(),
            format!("{}: {err}", dll.display()),
        ));
    }
    // SAFETY: the module is open, and stays open when it has all the functions. They have
    // these types in `conpty-static.h` of microsoft/terminal.
    let api = unsafe {
        let create = GetProcAddress(module, c"ConptyCreatePseudoConsole".as_ptr().cast());
        let resize = GetProcAddress(module, c"ConptyResizePseudoConsole".as_ptr().cast());
        let close = GetProcAddress(module, c"ConptyClosePseudoConsole".as_ptr().cast());
        match (create, resize, close) {
            (Some(create), Some(resize), Some(close)) => Some(Api {
                create: std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateFn>(
                    create,
                ),
                resize: std::mem::transmute::<unsafe extern "system" fn() -> isize, ResizeFn>(
                    resize,
                ),
                close: std::mem::transmute::<unsafe extern "system" fn() -> isize, CloseFn>(close),
                flags: GRAPHEME_WIDTHS,
            }),
            _ => {
                FreeLibrary(module);
                None
            }
        }
    };
    api.ok_or_else(|| io::Error::other(format!("{} has other functions", dll.display())))
}

/// The pseudo console. Closing it ends the programs in it and then the output.
pub struct Console {
    handle: HPCON,
    api: Api,
}

// SAFETY: an HPCON is an opaque handle that each thread may use.
unsafe impl Send for Console {}
// SAFETY: as above.
unsafe impl Sync for Console {}

impl Console {
    /// The console of the package, or that of Windows when the package does not work.
    fn open(size: COORD, input: HANDLE, output: HANDLE) -> io::Result<Self> {
        load_package()
            .and_then(|api| Self::create(api, size, input, output))
            .or_else(|err| {
                // In a holder this goes to `holder.log`.
                eprintln!("tyttyy: uses the ConPTY of Windows: {err}");
                Self::create(WINDOWS, size, input, output)
            })
    }

    fn create(api: Api, size: COORD, input: HANDLE, output: HANDLE) -> io::Result<Self> {
        let mut handle: HPCON = 0;
        // SAFETY: valid pipe handles and out pointer.
        check_hresult(unsafe { (api.create)(size, input, output, api.flags, &mut handle) })?;
        Ok(Self { handle, api })
    }

    /// Whether this is the console of the package. It counts the width of a grapheme cluster, not
    /// of each code point.
    pub fn is_package(&self) -> bool {
        self.api.flags & GRAPHEME_WIDTHS != 0
    }

    pub fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
        // SAFETY: the handle is open as long as `self` lives.
        check_hresult(unsafe { (self.api.resize)(self.handle, coord(rows, cols)) })
    }
}

impl Drop for Console {
    /// Waits for conhost on older Windows, which needs somebody to read the output
    /// meanwhile: never drop this on the thread that reads.
    fn drop(&mut self) {
        // SAFETY: the handle is closed exactly once.
        unsafe { (self.api.close)(self.handle) };
    }
}

/// The program that the console started.
pub struct Process {
    handle: OwnedHandle,
    pub pid: u32,
}

impl Process {
    /// The exit code, when the program has ended.
    pub fn try_wait(&self) -> io::Result<Option<u32>> {
        // SAFETY: the handle is open.
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => self.wait().map(Some),
            WAIT_TIMEOUT => Ok(None),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// Waits for the end of the program and gives its exit code.
    pub fn wait(&self) -> io::Result<u32> {
        let handle = self.handle.as_raw_handle();
        let mut code = 0;
        // SAFETY: the handle is open.
        unsafe {
            if WaitForSingleObject(handle, INFINITE) != WAIT_OBJECT_0
                || GetExitCodeProcess(handle, &mut code) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(code)
    }

    /// Ends this process. Programs that it started end when the console closes.
    pub fn kill(&self) -> io::Result<()> {
        // SAFETY: the handle is open.
        if unsafe { TerminateProcess(self.handle.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

pub struct Spawned {
    pub console: Console,
    pub process: Process,
    pub input: File,
    pub output: File,
}

/// Starts `command` (the shell of the user when it is empty) in a new pseudo console.
/// `env` changes the environment of this process for the program.
pub fn spawn(
    command: &[String],
    cwd: Option<&Path>,
    env: &[(String, String)],
    rows: u16,
    cols: u16,
) -> io::Result<Spawned> {
    let mut line = match command.first() {
        Some(program) => {
            refuse_batch(program)?;
            command_line(command.iter().map(OsStr::new))?
        }
        None => {
            let shell = default_shell();
            let mut line = vec![shell.as_os_str()];
            // With administrator rights no profile, and no AutoRun of cmd: ordinary programs
            // of the user can write them.
            if crate::elevated::is_elevated() {
                let cmd = shell.to_string_lossy().ends_with("cmd.exe");
                line.push(OsStr::new(if cmd { "/d" } else { "-NoProfile" }));
            }
            command_line(line.into_iter())?
        }
    };
    let environment = environment_block(env);
    let cwd: Option<Vec<u16>> = cwd.map(|dir| dir.as_os_str().encode_wide().chain([0]).collect());

    let (input_read, input_write) = pipe()?;
    let (output_read, output_write) = pipe()?;
    let console = Console::open(
        coord(rows, cols),
        input_read.as_raw_handle(),
        output_write.as_raw_handle(),
    )?;
    // The console holds its own duplicates of these ends.
    drop((input_read, output_write));

    let process = start(&mut line, &environment, cwd.as_deref(), console.handle)?;
    Ok(Spawned {
        console,
        process,
        input: File::from(input_write),
        output: File::from(output_read),
    })
}

fn start(
    line: &mut [u16],
    environment: &[u16],
    cwd: Option<&[u16]>,
    hpcon: HPCON,
) -> io::Result<Process> {
    let mut size = 0;
    // SAFETY: a size query, which fails by design and reports the size.
    unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size) };
    // usize elements, for the alignment of the list.
    let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
    let attributes = buffer.as_mut_ptr().cast();
    // SAFETY: the buffer has the size and outlives the list.
    if unsafe { InitializeProcThreadAttributeList(attributes, 1, 0, &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = (|| {
        // SAFETY: this attribute takes the HPCON value itself.
        if unsafe {
            UpdateProcThreadAttribute(
                attributes,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                hpcon as *const c_void,
                size_of::<HPCON>(),
                ptr::null_mut(),
                ptr::null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a struct of numbers and pointers, for which zero is valid.
        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        // No std handles, so the program cannot get ours in place of those of the console.
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.lpAttributeList = attributes;
        // SAFETY: as above.
        let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the buffers end with NUL and live for the call.
        if unsafe {
            CreateProcessW(
                ptr::null(),
                line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                environment.as_ptr().cast(),
                cwd.map_or(ptr::null(), <[u16]>::as_ptr),
                &startup.StartupInfo,
                &mut info,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both handles are new and ours.
        unsafe {
            drop(OwnedHandle::from_raw_handle(info.hThread));
            Ok(Process {
                handle: OwnedHandle::from_raw_handle(info.hProcess),
                pid: info.dwProcessId,
            })
        }
    })();
    // SAFETY: initialized above.
    unsafe { DeleteProcThreadAttributeList(attributes) };
    result
}

fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut read, mut write): (HANDLE, HANDLE) = (ptr::null_mut(), ptr::null_mut());
    // SAFETY: valid out pointers; the returned values own the handles.
    unsafe {
        if CreatePipe(&mut read, &mut write, ptr::null(), 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            OwnedHandle::from_raw_handle(read),
            OwnedHandle::from_raw_handle(write),
        ))
    }
}

fn check_hresult(result: i32) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::other(format!("ConPTY: HRESULT {result:#010x}")));
    }
    Ok(())
}

fn coord(rows: u16, cols: u16) -> COORD {
    let clamp = |v: u16| i16::try_from(v.max(1)).unwrap_or(i16::MAX);
    COORD {
        X: clamp(cols),
        Y: clamp(rows),
    }
}

/// `pwsh` from `PATH`, else Windows PowerShell, else `cmd.exe`.
pub fn default_shell() -> OsString {
    if crate::elevated::is_elevated() {
        return system_shell();
    }
    let pwsh = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("pwsh.exe"))
            // An app execution alias is a link that `is_file` cannot open.
            .find(|file| file.symlink_metadata().is_ok_and(|m| !m.is_dir()))
    });
    let powershell = std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|file| file.is_file());
    pwsh.or(powershell)
        .map_or_else(|| "cmd.exe".into(), PathBuf::into_os_string)
}

/// The shell for administrator rights, from places that only administrators can write to:
/// not from `PATH`. Not PowerShell 7 either: it always looks for modules in the documents of the
/// user first, also for the PSReadLine that it loads at the start. Windows PowerShell leaves
/// that out with the `PSModulePath` of `elevated::clean_environment`.
fn system_shell() -> OsString {
    use windows_sys::Win32::UI::Shell::FOLDERID_System;
    crate::elevated::known_folder(&FOLDERID_System)
        .map(|system| system.join(r"WindowsPowerShell\v1.0\powershell.exe"))
        .ok()
        .filter(|file| file.is_file())
        .map_or_else(
            || r"C:\Windows\System32\cmd.exe".into(),
            PathBuf::into_os_string,
        )
}

/// Windows drops dots and spaces at the end of a name, so `x.bat.` is a batch file too.
fn refuse_batch(program: &str) -> io::Result<()> {
    let name = program.trim_end_matches(['.', ' ']).to_ascii_lowercase();
    if name.ends_with(".bat") || name.ends_with(".cmd") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a batch file cannot start a session: start cmd.exe or PowerShell",
        ));
    }
    Ok(())
}

/// The quoting rules of the MSVC runtime, as `std` has them.
fn command_line<'a>(args: impl Iterator<Item = &'a OsStr>) -> io::Result<Vec<u16>> {
    let (quote, backslash) = (u16::from(b'"'), u16::from(b'\\'));
    let mut line = Vec::new();
    for (index, arg) in args.enumerate() {
        let units: Vec<u16> = arg.encode_wide().collect();
        if units.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an argument has a NUL character",
            ));
        }
        if index > 0 {
            line.push(u16::from(b' '));
        }
        let plain = !units.is_empty()
            && !units
                .iter()
                .any(|&c| c == u16::from(b' ') || c == u16::from(b'\t') || c == quote);
        if plain {
            line.extend(units);
            continue;
        }
        line.push(quote);
        let mut backslashes = 0;
        for c in units {
            if c == backslash {
                backslashes += 1;
            } else {
                if c == quote {
                    line.extend(std::iter::repeat_n(backslash, backslashes + 1));
                }
                backslashes = 0;
            }
            line.push(c);
        }
        line.extend(std::iter::repeat_n(backslash, backslashes));
        line.push(quote);
    }
    line.push(0);
    Ok(line)
}

/// The environment of this process with `changes`, in the form of `CreateProcessW`: sorted,
/// with names that ignore case, and two NULs at the end.
fn environment_block(changes: &[(String, String)]) -> Vec<u16> {
    let mut vars: BTreeMap<String, (OsString, OsString)> = std::env::vars_os()
        .map(|(key, value)| (key.to_string_lossy().to_uppercase(), (key, value)))
        .collect();
    for (key, value) in changes {
        vars.insert(key.to_uppercase(), (key.into(), value.into()));
    }
    let mut block = Vec::new();
    for (key, value) in vars.values() {
        block.extend(key.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}
