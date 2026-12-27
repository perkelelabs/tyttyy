//! A `tyttyy` with administrator rights, such as one started over SSH. No ordinary program of
//! the user may reach its sessions, or it would get those rights without UAC: they have a
//! directory of their own.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
    LookupAccountSidW, OWNER_SECURITY_INFORMATION, SECURITY_ATTRIBUTES, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TOKEN_USER, TokenIntegrityLevel, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, READ_CONTROL,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows_sys::Win32::System::SystemServices::SECURITY_MANDATORY_HIGH_RID;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_Profile, FOLDERID_ProgramData, FOLDERID_ProgramFiles,
    FOLDERID_RoamingAppData, FOLDERID_System, SHGetKnownFolderPath,
};
use windows_sys::core::{GUID, PWSTR};

/// Administrators own it. They and SYSTEM get in, and nothing is inherited from above. The
/// entry for the owner takes from a user who owns a file in there the right to change that.
const SDDL: &str = "O:BAD:P(A;OICI;RC;;;OW)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)";

/// The token of this process, closed on drop.
struct Token(HANDLE);

impl Token {
    fn open() -> io::Result<Self> {
        let mut token = null_mut();
        // SAFETY: the pseudo handle of the process is valid, and `token` receives the handle.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(token))
    }

    /// The information of one class, in a buffer with the alignment of a pointer.
    fn information(&self, class: i32) -> io::Result<Vec<usize>> {
        let mut buffer = vec![0usize; 32];
        let size = (buffer.len() * size_of::<usize>()) as u32;
        let mut used = 0;
        // SAFETY: the buffer has `size` bytes.
        let ok = unsafe {
            GetTokenInformation(self.0, class, buffer.as_mut_ptr().cast(), size, &mut used)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(buffer)
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: the handle is open and closed only here.
        unsafe { CloseHandle(self.0) };
    }
}

/// Has this process administrator rights: the integrity level High or above, which UAC gives.
/// An error counts as yes: that is the careful side.
pub fn is_elevated() -> bool {
    let check = || -> io::Result<bool> {
        let buffer = Token::open()?.information(TokenIntegrityLevel)?;
        // SAFETY: the buffer holds a TOKEN_MANDATORY_LABEL and the SID that it points to.
        let level = unsafe {
            let label = &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
            // The level is the last part of the SID.
            let count = *GetSidSubAuthorityCount(label.Label.Sid);
            *GetSidSubAuthority(label.Label.Sid, u32::from(count) - 1)
        };
        Ok(level >= SECURITY_MANDATORY_HIGH_RID as u32)
    };
    check().unwrap_or(true)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// # Safety
///
/// `text` points to UTF-16 that ends with NUL.
unsafe fn read(text: PWSTR) -> OsString {
    let mut len = 0;
    // SAFETY: by the contract of the function.
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: the `len` units before the NUL.
    OsString::from_wide(unsafe { std::slice::from_raw_parts(text, len) })
}

/// A folder of Windows, asked from the system: the environment can be changed by the user.
pub fn known_folder(id: &GUID) -> io::Result<PathBuf> {
    let mut path: PWSTR = null_mut();
    // SAFETY: `path` receives a string that CoTaskMemFree takes back, also after a failure.
    let result = unsafe { SHGetKnownFolderPath(id, 0, null_mut(), &mut path) };
    let folder = if result >= 0 && !path.is_null() {
        // SAFETY: the call succeeded.
        Ok(PathBuf::from(unsafe { read(path) }))
    } else {
        Err(io::Error::other("Windows does not know the folder"))
    };
    // SAFETY: from SHGetKnownFolderPath, or null.
    unsafe { CoTaskMemFree(path.cast()) };
    folder
}

fn user_sid() -> io::Result<String> {
    let buffer = Token::open()?.information(TokenUser)?;
    // SAFETY: the buffer holds a TOKEN_USER and the SID that it points to.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut text: PWSTR = null_mut();
    // SAFETY: the SID is valid, and `text` receives a string for LocalFree.
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded.
    let sid = unsafe { read(text) };
    // SAFETY: from ConvertSidToStringSidW.
    unsafe { LocalFree(text.cast()) };
    Ok(sid.to_string_lossy().into_owned())
}

/// The folder of Windows, which the environment has no say in.
fn windows_folder() -> io::Result<PathBuf> {
    let mut path = [0u16; 261];
    // SAFETY: the buffer has the length that is given.
    let len = unsafe { GetSystemWindowsDirectoryW(path.as_mut_ptr(), path.len() as u32) };
    match path.get(..len as usize) {
        Some(path) if !path.is_empty() => Ok(OsString::from_wide(path).into()),
        _ => Err(io::Error::other("Windows does not say where it is")),
    }
}

/// The variables of the machine, which only administrators can change, without those of the user.
fn machine_environment() -> io::Result<Vec<(OsString, OsString)>> {
    let mut block = null_mut();
    // SAFETY: `block` receives memory for DestroyEnvironmentBlock. No token: only the machine.
    if unsafe { CreateEnvironmentBlock(&mut block, null_mut(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut variables = Vec::new();
    let mut next = block.cast::<u16>();
    // SAFETY: strings that end with NUL each, and an empty one at the end.
    while unsafe { *next } != 0 {
        // SAFETY: as above.
        let text = unsafe { read(next) };
        let units: Vec<u16> = text.encode_wide().collect();
        // SAFETY: the next string is after the NUL.
        next = unsafe { next.add(units.len() + 1) };
        // A name can begin with `=`.
        if let Some(at) = units.iter().skip(1).position(|&c| c == u16::from(b'=')) {
            let (name, value) = (&units[..at + 1], &units[at + 2..]);
            variables.push((OsString::from_wide(name), OsString::from_wide(value)));
        }
    }
    // SAFETY: from CreateEnvironmentBlock.
    unsafe { DestroyEnvironmentBlock(block) };
    Ok(variables)
}

/// The name of the user and of their domain or machine.
fn user_name() -> io::Result<(OsString, OsString)> {
    let buffer = Token::open()?.information(TokenUser)?;
    // SAFETY: the buffer holds a TOKEN_USER and the SID that it points to.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let (mut name, mut domain) = ([0u16; 257], [0u16; 257]);
    let (mut name_len, mut domain_len) = (name.len() as u32, domain.len() as u32);
    let mut kind = 0;
    // SAFETY: the SID is valid and each buffer has the length that is given.
    let found = unsafe {
        LookupAccountSidW(
            std::ptr::null(),
            user.User.Sid,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        )
    };
    if found == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        OsString::from_wide(&name[..name_len as usize]),
        OsString::from_wide(&domain[..domain_len as usize]),
    ))
}

/// Gives this process, and so all that it starts, an environment that ordinary programs of the
/// user have no part in. The user can set any variable for every program, also for one with
/// administrator rights, and some make programs load code. So nothing is kept: the variables
/// are those of the machine and what the system says about the user.
pub fn clean_environment() -> io::Result<()> {
    // Windows takes these two from this process and builds others of the machine from them,
    // such as `Path` and `ComSpec`: they must be right before it is asked.
    let windows = windows_folder()?;
    if let Some(std::path::Component::Prefix(drive)) = windows.components().next() {
        // SAFETY: always sound on Windows.
        unsafe { std::env::set_var("SystemDrive", drive.as_os_str()) };
    }
    // SAFETY: as above.
    unsafe { std::env::set_var("SystemRoot", &windows) };
    let machine = machine_environment()?;
    for (key, _) in std::env::vars_os() {
        // The tests, which may run over SSH, set variables of `tyttyy`.
        let of_test = cfg!(debug_assertions) && key.to_string_lossy().starts_with("TYTTYY_");
        // Windows keeps the folder of each drive in names such as `=C:`.
        if !of_test && !key.to_string_lossy().starts_with('=') {
            // SAFETY: always sound on Windows.
            unsafe { std::env::remove_var(key) };
        }
    }
    let set = |key: &str, value: OsString| {
        // SAFETY: always sound on Windows.
        unsafe { std::env::set_var(key, value) };
    };
    for (key, value) in machine {
        // SAFETY: as above.
        unsafe { std::env::set_var(key, value) };
    }
    let (name, domain) = user_name()?;
    set("USERNAME", name);
    set("USERDOMAIN", domain);
    let profile = known_folder(&FOLDERID_Profile)?;
    if let Some(std::path::Component::Prefix(drive)) = profile.components().next() {
        let home = profile.strip_prefix(drive.as_os_str()).unwrap_or(&profile);
        set("HOMEDRIVE", drive.as_os_str().into());
        set("HOMEPATH", home.into());
    }
    set("USERPROFILE", profile.into());
    set("APPDATA", known_folder(&FOLDERID_RoamingAppData)?.into());
    set("LOCALAPPDATA", known_folder(&FOLDERID_LocalAppData)?.into());
    // Windows PowerShell puts the modules in the documents of the user first when it finds the
    // value of the machine, or none. It leaves this one as it is: the order is another.
    let mut modules = known_folder(&FOLDERID_System)?
        .join(r"WindowsPowerShell\v1.0\Modules")
        .into_os_string();
    modules.push(";");
    modules.push(known_folder(&FOLDERID_ProgramFiles)?.join(r"WindowsPowerShell\Modules"));
    set("PSModulePath", modules);
    Ok(())
}

/// The state directory of the sessions with administrator rights, made when it is not there.
pub fn state_dir() -> io::Result<PathBuf> {
    // Short: the path of a socket has at most 108 bytes. One for each user (FNV-1a).
    let user = user_sid()?
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        });
    let dir = known_folder(&FOLDERID_ProgramData)?.join(format!("tyttyy-{user:016x}"));
    ensure_protected(&dir)?;
    Ok(dir)
}

fn ensure_protected(dir: &Path) -> io::Result<()> {
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut descriptor = null_mut();
    let sddl = wide(SDDL);
    // SAFETY: the string ends with NUL, and `descriptor` receives memory for LocalFree.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    };
    if converted == 0 {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: the path ends with NUL and the attributes hold a valid descriptor.
    let made = unsafe { CreateDirectoryW(path.as_ptr(), &attributes) };
    let error = io::Error::last_os_error();
    // SAFETY: from the conversion above.
    unsafe { LocalFree(descriptor) };
    if made == 0 && error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
        return Err(error);
    }
    // Any user can make a directory in ProgramData, so one that is there may be a trap.
    let found = protection(dir)?;
    let trusted = found.starts_with("O:BAD:P")
        && found.split('(').skip(1).all(|entry| {
            [";;OW)", ";;BA)", ";;SY)"]
                .iter()
                .any(|who| entry.ends_with(who))
        });
    if trusted {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{} is not protected as it must be ({found}): remove it",
            dir.display()
        )))
    }
}

/// The owner and the access list of a directory, in SDDL. A link is refused: its target can be
/// protected while the user who made it turns it elsewhere later. The check and the reading
/// use one handle, so nothing can be swapped between them.
fn protection(dir: &Path) -> io::Result<String> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    let handle = std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)?;
    let metadata = handle.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_dir() {
        return Err(io::Error::other(format!(
            "{} is a link or not a directory: remove it",
            dir.display()
        )));
    }
    let parts = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut descriptor = null_mut();
    // SAFETY: the handle is open, and `descriptor` receives memory for LocalFree.
    let error = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle(),
            SE_FILE_OBJECT,
            parts,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    let mut text: PWSTR = null_mut();
    // SAFETY: the descriptor is valid, and `text` receives a string for LocalFree.
    let converted = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            parts,
            &mut text,
            null_mut(),
        )
    };
    let result = if converted == 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: the call succeeded.
        Ok(unsafe { read(text) }.to_string_lossy().into_owned())
    };
    // SAFETY: from the calls above, or null.
    unsafe {
        LocalFree(text.cast());
        LocalFree(descriptor);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder for one test, removed on drop.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("tyttyy-{name}-{}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            // Removes a junction itself, not what it points to.
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn junction(link: &Path, target: &Path) {
        let made = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .args([link, target])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    #[test]
    fn a_link_to_a_directory_is_refused() {
        let folder = Folder::new("link");
        let (target, link) = (folder.0.join("target"), folder.0.join("link"));
        std::fs::create_dir(&target).unwrap();
        junction(&link, &target);
        protection(&target).unwrap();
        let error = protection(&link).unwrap_err().to_string();
        assert!(error.contains("is a link"), "{error}");
    }

    /// Only administrators can make a directory that administrators own.
    #[test]
    fn a_link_to_a_protected_directory_is_refused() {
        if !is_elevated() {
            return;
        }
        let folder = Folder::new("protected");
        let (target, link) = (folder.0.join("target"), folder.0.join("link"));
        ensure_protected(&target).unwrap();
        ensure_protected(&target).unwrap();
        junction(&link, &target);
        let error = ensure_protected(&link).unwrap_err().to_string();
        assert!(error.contains("is a link"), "{error}");
    }
}
