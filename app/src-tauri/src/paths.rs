//! Where Konak keeps its files. Environment overrides exist so the installer can be exercised on the
//! development machine without touching a real install (see `app/README.md`).

use std::path::PathBuf;

#[derive(Clone)]
pub struct Paths {
    /// Konak's data folder: state, logs, generated configs and the distro disk.
    pub home: PathBuf,
    pub distro: String,
    /// Folder with the bundled Windows binaries (caddy.exe, mdns-responder.exe).
    pub bin: PathBuf,
    /// Visible media folder the apps can read, under the user's profile.
    pub media: PathBuf,
    /// Visible photo library folder (Immich uploads), under the user's profile.
    pub photos: PathBuf,
    /// The content root: an app's content folder defaults to `<data>\<app default name>`.
    pub data: PathBuf,
}

impl Paths {
    pub fn new(resource_dir: PathBuf) -> Self {
        Self::from_env(resource_dir, &|k| std::env::var(k).ok())
    }

    /// For `--uninstall`: the dev overrides apply only with `KONAK_SKIP_ELEVATION=1`, so a stray
    /// `KONAK_DISTRO` or `KONAK_HOME` in the environment cannot point a real uninstall (which may
    /// unregister the distro and delete the home) at something else.
    pub fn for_uninstall(resource_dir: PathBuf) -> Self {
        Self::from_env(resource_dir, &uninstall_env(&|k| std::env::var(k).ok()))
    }

    fn from_env(resource_dir: PathBuf, var: &dyn Fn(&str) -> Option<String>) -> Self {
        let local = var("LOCALAPPDATA").unwrap_or_else(|| ".".into());
        let profile = var("USERPROFILE").unwrap_or_else(|| ".".into());
        let home = var("KONAK_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(&local).join("Konak"));
        let distro = var("KONAK_DISTRO").unwrap_or_else(|| "konak".into());
        let media = var("KONAK_MEDIA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(&profile).join("Konak").join("Media"));
        let photos = var("KONAK_PHOTOS").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(&profile).join("Konak").join("Photos"));
        let data = var("KONAK_DATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(&profile).join("Konak").join("Data"));
        Paths { home, distro, bin: plain(resource_dir).join("bin"), media, photos, data }
    }
    /// The Windows folder of a library (`catalog::LIBRARIES`).
    pub fn library(&self, library: &str) -> Option<&PathBuf> {
        match library {
            "media" => Some(&self.media),
            "photos" => Some(&self.photos),
            _ => None,
        }
    }
    pub fn state_file(&self) -> PathBuf { self.home.join("state.json") }
    pub fn records_dir(&self) -> PathBuf { self.home.join("records") }
    pub fn log_dir(&self) -> PathBuf { self.home.join("logs") }
    pub fn install_log(&self) -> PathBuf { self.log_dir().join("install.log") }
    pub fn distro_dir(&self) -> PathBuf { self.home.join("wsl") }
    pub fn caddyfile(&self) -> PathBuf { self.home.join("Caddyfile") }
    /// Caddy's data (certificates it issued, its intermediate) stays under the Konak home.
    pub fn caddy_storage(&self) -> PathBuf { self.home.join("caddy") }
    /// Static files Caddy serves on konak.local: the home page and the root certificate.
    pub fn site_dir(&self) -> PathBuf { self.home.join("site") }
    pub fn ca_dir(&self) -> PathBuf { self.home.join("ca") }
    pub fn ca_cert(&self) -> PathBuf { self.ca_dir().join("root.crt") }
    pub fn ca_key(&self) -> PathBuf { self.ca_dir().join("root.key") }
    /// Supervisor heartbeat, read by the MCP diagnose tool.
    pub fn supervisor_file(&self) -> PathBuf { self.home.join("supervisor.json") }
    pub fn caddy(&self) -> PathBuf { self.bin.join("caddy.exe") }
    pub fn mdns(&self) -> PathBuf { self.bin.join("mdns-responder.exe") }
}

/// Tauri's resource dir comes as a verbatim path (`\\?\C:\...`). Konak passes these paths to the
/// firewall rules, the process-image comparisons and PowerShell, which all expect the plain form.
fn plain(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p
    }
}

pub fn skip_elevation() -> bool {
    std::env::var("KONAK_SKIP_ELEVATION").is_ok_and(|v| v == "1")
}

const OVERRIDES: [&str; 5] = ["KONAK_HOME", "KONAK_DISTRO", "KONAK_MEDIA", "KONAK_PHOTOS", "KONAK_DATA"];

/// The environment as `--uninstall` sees it: without `KONAK_SKIP_ELEVATION=1`, the path overrides
/// read as unset.
fn uninstall_env<'a>(var: &'a dyn Fn(&str) -> Option<String>) -> impl Fn(&str) -> Option<String> + 'a {
    let dev = var("KONAK_SKIP_ELEVATION").as_deref() == Some("1");
    move |k| if !dev && OVERRIDES.contains(&k) { None } else { var(k) }
}

/// Marks folder `dir` case-sensitive (`FileCaseSensitiveInfo`, the per-folder flag WSL's drvfs
/// `case=dir` sets on the folders Linux makes), so `A` and `a` in it stay two files. Needs no admin
/// rights when the user may write the folder's attributes and delete its children; fails on a disk
/// that is not NTFS, or without WSL's file system support. A link or junction (a reparse point) is
/// refused, never followed: the flag never lands on a folder one was swapped in for.
pub fn set_case_sensitive(dir: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FileCaseSensitiveInfo, GetFileInformationByHandle, SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, OPEN_EXISTING,
    };
    /// FILE_CS_FLAG_CASE_SENSITIVE_DIR
    const CASE_SENSITIVE_DIR: u32 = 1;
    let fail = |e: std::io::Error| format!("{} could not be made case-sensitive: {e}", dir.display());
    if !dir.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is a NUL-terminated path; the handle is closed below.
    let h = unsafe { CreateFileW(wide.as_ptr(), FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, std::ptr::null_mut()) };
    if h == INVALID_HANDLE_VALUE {
        return Err(fail(std::io::Error::last_os_error()));
    }
    // What the handle is, not what the path was when it was looked at.
    // SAFETY: `attrs` is written by the call.
    let mut attrs: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let read = unsafe { GetFileInformationByHandle(h, &mut attrs) };
    let plain_folder = read != 0 && attrs.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 && attrs.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0;
    if !plain_folder {
        // SAFETY: `h` is the handle opened above.
        unsafe { CloseHandle(h) };
        return Err(format!("{} is a link or junction, not a plain folder", dir.display()));
    }
    let info = FILE_CASE_SENSITIVE_INFO { Flags: CASE_SENSITIVE_DIR };
    // SAFETY: `info` lives for the call and its size is passed.
    let ok = unsafe { SetFileInformationByHandle(h, FileCaseSensitiveInfo, (&raw const info).cast(), std::mem::size_of::<FILE_CASE_SENSITIVE_INFO>() as u32) };
    let err = std::io::Error::last_os_error();
    // SAFETY: `h` is the handle opened above.
    unsafe { CloseHandle(h) };
    if ok == 0 {
        return Err(fail(err));
    }
    Ok(())
}

/// Folder `p` opened and held: others may read and write in it but not rename or delete it (no
/// delete sharing), and while it is open NTFS renames none of the folders above it either. With
/// `follow`, a link or junction at `p` is followed (a top the user chose may be one); without, `p`
/// must be a plain folder, told from the handle (`FILE_FLAG_OPEN_REPARSE_POINT`), so a junction
/// swapped in after a look by path is caught. `None`: not a folder, or not a plain one.
pub fn hold_folder(p: &std::path::Path, follow: bool) -> std::io::Result<Option<std::fs::File>> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE};
    let flags = FILE_FLAG_BACKUP_SEMANTICS | if follow { 0 } else { FILE_FLAG_OPEN_REPARSE_POINT };
    // FILE_LIST_DIRECTORY (a data access) makes the share mode count against later opens.
    let f = std::fs::OpenOptions::new().access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).custom_flags(flags).open(p)?;
    let m = f.metadata()?;
    Ok((m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0).then_some(f))
}

/// File `p` opened for reading, never through a link at `p` (`FILE_FLAG_OPEN_REPARSE_POINT`).
/// `None`: what is there is not a plain file (a link, a junction, a folder), told from the handle.
pub fn open_plain_file(p: &std::path::Path) -> std::io::Result<Option<std::fs::File>> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT};
    let f = std::fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(p)?;
    let m = f.metadata()?;
    Ok((m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0).then_some(f))
}

/// The path of what `f` is open on, as Windows names it now (links resolved), in the plain form.
pub fn final_path(f: &std::fs::File) -> std::io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let mut buf = vec![0u16; 1024];
    loop {
        // SAFETY: `buf` is writable for the length passed; flags 0: normalized, with a drive letter.
        let n = unsafe { GetFinalPathNameByHandleW(f.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0) } as usize;
        if n == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Too small: `n` is the length needed, with the NUL.
        if n >= buf.len() {
            buf.resize(n, 0);
            continue;
        }
        return Ok(plain(PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))));
    }
}

thread_local! {
    static CASE_FLAG_FAILURE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    static PRIVATE_FAILURE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Whether `p` is a folder itself, not a link or junction to one (no reparse point).
pub fn is_plain_folder(p: &std::path::Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    /// FILE_ATTRIBUTE_REPARSE_POINT
    const REPARSE_POINT: u32 = 0x400;
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && m.file_attributes() & REPARSE_POINT == 0)
}

/// `create_dir_all` for `dir`, which is `top` (a content folder or library) or lies below it:
/// every folder it makes at or below `top` is marked case-sensitive (`set_case_sensitive`), since
/// folders made from Windows do not get drvfs `case=dir`'s flag; missing folders above `top` are
/// made plainly (they are the user's, not the app's). A folder that cannot take the flag is still
/// made; the first such reason on this thread waits in `take_case_flag_failure` for the caller to
/// log. Anything but a folder at `dir` in the end is an error, as with `create_dir_all`. `top`
/// itself may be a junction, link or mounted volume the user made for a content folder, library or
/// restore root (it is followed); every folder below it, made here or met, must be a plain folder,
/// checked before anything is made, so nothing is ever made through a link raced in below the top.
/// The top and every folder made above it are made private (`create_private_dir`): Konak made
/// them, so no other account may open, rename or replace them. Folders made below the top inherit
/// that; folders that already exist keep their permissions. On a network folder or a disk without
/// permissions (`volume_of`), or where the private create fails for any reason but "already
/// exists", the folder is made plainly; the first such reason on this thread waits in
/// `take_private_failure` for the caller to log.
pub fn create_dirs_case_sensitive(dir: &std::path::Path, top: &std::path::Path) -> std::io::Result<()> {
    let below_top = |p: &std::path::Path| p != top && p.starts_with(top);
    let not_plain = || dir.ancestors().find(|a| below_top(a) && a.exists() && !is_plain_folder(a)).map(|a| std::io::Error::new(std::io::ErrorKind::AlreadyExists, format!("{} is a link or junction, not a plain folder", a.display())));
    if let Some(e) = not_plain() {
        return Err(e);
    }
    let missing: Vec<&std::path::Path> = dir.ancestors().take_while(|p| !p.as_os_str().is_empty() && !p.exists()).collect();
    // One level at a time, each marked while still empty: Windows refuses the flag on a folder
    // that holds anything (ERROR_DIR_NOT_EMPTY).
    for made in missing.into_iter().rev() {
        let created = if below_top(made) { std::fs::create_dir(made) } else { create_private_or_plain(made) };
        match created {
            Ok(()) if made.starts_with(top) => {
                if let Err(e) = set_case_sensitive(made) {
                    CASE_FLAG_FAILURE.with(|f| f.borrow_mut().get_or_insert(e).clone());
                }
            }
            Ok(()) => {}
            // Made meanwhile by someone else: theirs, left as it is; a link or junction raced in is
            // refused, so nothing is made through it.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && is_plain_folder(made) => {}
            Err(e) => return Err(e),
        }
    }
    if !dir.is_dir() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, format!("{} is not a folder", dir.display())));
    }
    not_plain().map_or(Ok(()), Err)
}

/// The first reason a folder made by `create_dirs_case_sensitive` on this thread could not be
/// marked case-sensitive since the last call; cleared by the call.
pub fn take_case_flag_failure() -> Option<String> {
    CASE_FLAG_FAILURE.with(|f| f.borrow_mut().take())
}

/// Makes folder `p` with security descriptor `sd` from the start (`CreateDirectoryW`).
fn create_dir_with(p: &std::path::Path, sd: &crate::pipe::Descriptor) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    if p.as_os_str().encode_wide().any(|c| c == 0) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "a path with a NUL in it"));
    }
    let wide: Vec<u16> = long_path(p)?.as_os_str().encode_wide().chain(Some(0)).collect();
    let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.as_ptr(), bInheritHandle: 0 };
    // SAFETY: `wide` is a NUL-terminated path; `sa` and the descriptor it points to live for the call.
    if unsafe { CreateDirectoryW(wide.as_ptr(), &sa) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// `p` as CreateDirectoryW takes it: a path of 248 characters or more (its plain limit) as a full
/// `\\?\` path, as std::fs passes it; a shorter one as it is.
pub(crate) fn long_path(p: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    if p.as_os_str().len() < 248 {
        return Ok(p.to_path_buf());
    }
    let full = std::path::absolute(p)?;
    let s = full.to_string_lossy();
    Ok(if s.starts_with(r"\\?\") {
        full
    } else if let Some(share) = s.strip_prefix(r"\\") {
        std::path::PathBuf::from(format!(r"\\?\UNC\{share}"))
    } else {
        std::path::PathBuf::from(format!(r"\\?\{s}"))
    })
}

/// Makes folder `p` private: full control for the current user, SYSTEM and Administrators,
/// passed down to everything made in it, nothing inherited from its parent. Set at creation, so no
/// moment exists in which another account can open it.
fn create_private_dir(p: &std::path::Path) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(hook) = PRIVATE_CREATE_HOOK.with(|f| f.get()) {
        return hook(p);
    }
    create_dir_with(p, &private_descriptor().map_err(std::io::Error::other)?)
}

/// The private permissions: full control for the current user, SYSTEM and Administrators, passed
/// down (OI CI), protected from the parent's.
fn private_descriptor() -> Result<crate::pipe::Descriptor, String> {
    let sid = crate::pipe::current_user_sid()?;
    crate::pipe::Descriptor::from_sddl(&format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"))
}

/// `create_private_dir`, or the plain create where the volume cannot take the private permissions
/// or the private create fails (but for "already exists", which is returned: someone else made it).
/// A reason is recorded only when the plain create made the folder.
fn create_private_or_plain(p: &std::path::Path) -> std::io::Result<()> {
    let why = match volume_of(p) {
        Volume::Remote => "a network folder keeps the server's permissions".to_string(),
        Volume::NoAcls => "the disk keeps no permissions (FAT or exFAT)".to_string(),
        Volume::Local => match create_private_dir(p) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(e),
            Err(e) => e.to_string(),
        },
    };
    std::fs::create_dir(p)?;
    let reason = format!("{}: made without the private permissions: {why}", p.display());
    PRIVATE_FAILURE.with(|f| f.borrow_mut().get_or_insert(reason).clone());
    Ok(())
}

/// The first reason a folder made by `create_dirs_case_sensitive` on this thread did not get the
/// private permissions (it was made plainly) since the last call; cleared by the call.
pub fn take_private_failure() -> Option<String> {
    PRIVATE_FAILURE.with(|f| f.borrow_mut().take())
}

/// What a volume allows for the private permissions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Volume {
    /// A local disk that keeps permissions (NTFS, ReFS).
    Local,
    /// A network share (a UNC path or a mapped drive): the server keeps its own accounts.
    Remote,
    /// A disk without permissions (FAT, exFAT).
    NoAcls,
}

/// What the volume holding `p` (`p` itself may not exist yet) allows. A UNC path is a network
/// folder from its form alone; otherwise Windows answers for the volume of the nearest folder that
/// exists. Where it cannot answer, the private create is tried (and falls back if it fails).
fn volume_of(p: &std::path::Path) -> Volume {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    /// DRIVE_REMOTE
    const REMOTE: u32 = 4;
    /// FILE_PERSISTENT_ACLS
    const PERSISTENT_ACLS: u32 = 8;
    #[cfg(test)]
    if let Some(v) = VOLUME_HOOK.with(|f| f.get()) {
        return v;
    }
    if let Some(Component::Prefix(pre)) = p.components().next() {
        if matches!(pre.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)) {
            return Volume::Remote;
        }
    }
    let Some(existing) = p.ancestors().find(|a| !a.as_os_str().is_empty() && a.exists()) else {
        return Volume::Local;
    };
    let Some(root) = volume_root(existing) else {
        return Volume::Local;
    };
    let root: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `root` holds a NUL-terminated volume path.
    if unsafe { GetDriveTypeW(root.as_ptr()) } == REMOTE {
        return Volume::Remote;
    }
    let mut flags = 0u32;
    // SAFETY: `root` is NUL-terminated; only the flags are asked for, every other out pointer is null.
    let ok = unsafe { GetVolumeInformationW(root.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), &mut flags, std::ptr::null_mut(), 0) };
    if ok != 0 && flags & PERSISTENT_ACLS == 0 {
        return Volume::NoAcls;
    }
    Volume::Local
}

/// The root of the volume that holds the existing folder `existing` (`C:\`, a mounted folder,
/// `\\server\share\`), asked in the long-path form; where Windows cannot answer, a drive path's
/// `X:\`.
fn volume_root(existing: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
    let asked = long_path(existing).ok().and_then(|p| {
        let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut root = [0u16; 1024];
        // SAFETY: `wide` is NUL-terminated; `root` is written up to its length, which is passed.
        if unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
            return None;
        }
        let n = root.iter().position(|&c| c == 0).unwrap_or(root.len());
        let root = std::ffi::OsString::from_wide(&root[..n]).to_string_lossy().into_owned();
        // `\\?\C:\` for a long path: the plain `C:\`, as the drive calls take it.
        Some(std::path::PathBuf::from(match root.strip_prefix(r"\\?\") {
            Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_string(),
            _ => root,
        }))
    });
    asked.or_else(|| match existing.components().next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => Some(std::path::PathBuf::from(format!(r"{}:\", d as char))),
            _ => None,
        },
        _ => None,
    })
}

/// Whether the install makes the existing folder `dir`, chosen for an app's files, private
/// (`make_private`): a plain folder (not a link or junction), with no entries at all (an empty
/// subfolder counts), on a local disk that keeps permissions, whose permissions this account may
/// change. The wizard's folder check asks the
/// same, so what it says and what the install does cannot differ.
pub fn becomes_private(dir: &std::path::Path) -> bool {
    private_refusal(dir).is_none()
}

/// Why `make_private` leaves `dir` with its own permissions, by path; `None` when it changes them.
fn private_refusal(dir: &std::path::Path) -> Option<&'static str> {
    if !is_plain_folder(dir) {
        return Some("not a plain folder");
    }
    if std::fs::read_dir(dir).map_or(true, |mut d| d.next().is_some()) {
        return Some("it is not empty");
    }
    match volume_of(dir) {
        Volume::Remote => return Some("a network folder keeps the server's permissions"),
        Volume::NoAcls => return Some("the disk keeps no permissions (FAT or exFAT)"),
        Volume::Local => {}
    }
    (!may_change_permissions(dir)).then_some("Windows does not let this account change its permissions")
}

/// Whether this account may change the permissions of folder `dir`: it opens for WRITE_DAC, never
/// through a link, and is closed at once.
fn may_change_permissions(dir: &std::path::Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL, WRITE_DAC};
    let Ok(p) = long_path(dir) else {
        return false;
    };
    let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is a NUL-terminated path; the handle is closed right away.
    let h = unsafe { CreateFileW(wide.as_ptr(), READ_CONTROL | WRITE_DAC, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, std::ptr::null_mut()) };
    if h == INVALID_HANDLE_VALUE {
        return false;
    }
    // SAFETY: `h` is the handle opened above.
    unsafe { CloseHandle(h) };
    true
}

/// Gives the empty folder `dir`, one the user chose for an app's files, the private permissions
/// of `create_private_dir` in place of its own. A folder holding anything, a link or junction, a
/// network folder or a disk without permissions is left as it is (`private_refusal`; an error says
/// why). The checks are made again on the folder, which is opened once, never through a link (as `set_case_sensitive` does), and held without delete
/// sharing, so it cannot be swapped for a junction between the checks and the change: every check
/// and the change are made on that handle.
pub fn make_private(dir: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::Authorization::{SetSecurityInfo, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_LIST_DIRECTORY, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
    };
    let left = |why: &str| Err(format!("{}: left with its own permissions: {why}", dir.display()));
    if let Some(why) = private_refusal(dir) {
        return left(why);
    }
    let sd = private_descriptor()?;
    let (mut present, mut defaulted) = (0, 0);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `sd` is a valid descriptor; `dacl` points into it and is used while `sd` lives.
    if unsafe { GetSecurityDescriptorDacl(sd.as_ptr(), &mut present, &mut dacl, &mut defaulted) } == 0 || present == 0 {
        return left(&std::io::Error::last_os_error().to_string());
    }
    let wide: Vec<u16> = match long_path(dir) {
        Ok(p) => p.as_os_str().encode_wide().chain(Some(0)).collect(),
        Err(e) => return left(&e.to_string()),
    };
    // SAFETY: `wide` is a NUL-terminated path; the handle is closed below.
    let h = unsafe { CreateFileW(wide.as_ptr(), READ_CONTROL | WRITE_DAC | FILE_LIST_DIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, std::ptr::null_mut()) };
    if h == INVALID_HANDLE_VALUE {
        return left(&std::io::Error::last_os_error().to_string());
    }
    let result = (|| {
        // What the handle is, not what the path was when it was looked at.
        // SAFETY: `info` is written by the call.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let read = unsafe { GetFileInformationByHandle(h, &mut info) };
        if read == 0 || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return left("not a plain folder");
        }
        match is_empty(h) {
            Ok(true) => {}
            Ok(false) => return left("it is not empty"),
            Err(e) => return left(&e.to_string()),
        }
        #[cfg(test)]
        if let Some(hook) = BEFORE_SET_HOOK.with(|f| f.get()) {
            let _ = hook(dir);
        }
        // SAFETY: `h` is the folder's handle with WRITE_DAC; `dacl` is valid while `sd` lives;
        // owner, group and SACL stay.
        let e = unsafe { SetSecurityInfo(h, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, std::ptr::null_mut(), std::ptr::null_mut(), dacl, std::ptr::null()) };
        if e != 0 {
            return left(&std::io::Error::from_raw_os_error(e as i32).to_string());
        }
        Ok(())
    })();
    // SAFETY: `h` is the handle opened above.
    unsafe { CloseHandle(h) };
    result
}

/// Whether the folder open at `h` (with FILE_LIST_DIRECTORY) holds nothing but `.` and `..`.
fn is_empty(h: windows_sys::Win32::Foundation::HANDLE) -> std::io::Result<bool> {
    use windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES;
    use windows_sys::Win32::Storage::FileSystem::{FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo, GetFileInformationByHandleEx, FILE_ID_BOTH_DIR_INFO};
    // u64 storage keeps the entries aligned.
    let mut buf = vec![0u64; 8192];
    let mut class = FileIdBothDirectoryRestartInfo;
    loop {
        // SAFETY: `buf` is writable for the size passed.
        if unsafe { GetFileInformationByHandleEx(h, class, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32) } == 0 {
            let e = std::io::Error::last_os_error();
            return if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) { Ok(true) } else { Err(e) };
        }
        class = FileIdBothDirectoryInfo;
        let base = buf.as_ptr().cast::<u8>();
        let mut off = 0usize;
        loop {
            // SAFETY: the system wrote a chain of entries into `buf`, each at `NextEntryOffset`
            // from the one before, each followed by its `FileNameLength` bytes of name.
            let (next, name) = unsafe {
                let entry = base.add(off).cast::<FILE_ID_BOTH_DIR_INFO>();
                let len = (*entry).FileNameLength as usize / 2;
                let name = std::slice::from_raw_parts(base.add(off + std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName)).cast::<u16>(), len);
                ((*entry).NextEntryOffset as usize, name)
            };
            if name != [b'.' as u16] && name != [b'.' as u16, b'.' as u16] {
                return Ok(false);
            }
            if next == 0 {
                break;
            }
            off += next;
        }
    }
}

#[cfg(test)]
type CreateHook = fn(&std::path::Path) -> std::io::Result<()>;

#[cfg(test)]
thread_local! {
    static PRIVATE_CREATE_HOOK: std::cell::Cell<Option<CreateHook>> = const { std::cell::Cell::new(None) };
    static VOLUME_HOOK: std::cell::Cell<Option<Volume>> = const { std::cell::Cell::new(None) };
    static BEFORE_SET_HOOK: std::cell::Cell<Option<CreateHook>> = const { std::cell::Cell::new(None) };
}

/// Test seam: `create_private_dir` on this thread runs `hook` instead (a failure, a race).
#[cfg(test)]
fn set_private_create_hook(hook: Option<CreateHook>) {
    PRIVATE_CREATE_HOOK.with(|f| f.set(hook));
}

/// Test seam: `volume_of` on this thread answers `v` (a network drive, a FAT disk).
#[cfg(test)]
pub(crate) fn set_volume_hook(v: Option<Volume>) {
    VOLUME_HOOK.with(|f| f.set(v));
}

/// The DACL of `p` as SDDL, as Windows writes it (well-known SIDs as aliases).
#[cfg(test)]
pub fn dacl(p: &std::path::Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    let wide: Vec<u16> = long_path(p).unwrap().as_os_str().encode_wide().chain(Some(0)).collect();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let mut s: *mut u16 = std::ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated; the system allocates `sd` and `s`, both freed here.
    unsafe {
        let e = GetNamedSecurityInfoW(wide.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), &mut sd);
        assert_eq!(e, 0, "GetNamedSecurityInfoW {}", p.display());
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, DACL_SECURITY_INFORMATION, &mut s, std::ptr::null_mut());
        LocalFree(sd);
        assert_ne!(ok, 0, "ConvertSecurityDescriptorToStringSecurityDescriptorW");
        let mut n = 0;
        while *s.add(n) != 0 {
            n += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
        LocalFree(s.cast());
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The folders made are case-sensitive where the disk allows it (two files `A` and `a`); where
    /// it does not, they are still made and the reason waits for the caller's log.
    #[test]
    fn made_folders_are_case_sensitive_or_say_why() {
        let base = std::env::temp_dir().join(format!("konak-case-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let _ = take_case_flag_failure();
        let leaf = base.join("a").join("b");
        create_dirs_case_sensitive(&leaf, &base).unwrap();
        let made = leaf.is_dir();
        let failure = take_case_flag_failure();
        let two = match failure {
            None => {
                std::fs::write(leaf.join("A"), "upper").unwrap();
                std::fs::write(leaf.join("a"), "lower").unwrap();
                Some(std::fs::read_to_string(leaf.join("A")).unwrap())
            }
            Some(_) => None,
        };
        // Existing folders are left as they are; nothing is pending afterwards.
        create_dirs_case_sensitive(&leaf, &base).unwrap();
        let again = take_case_flag_failure();
        let not_a_folder = set_case_sensitive(&base.join("missing"));
        let _ = std::fs::remove_dir_all(&base);
        assert!(made);
        if let Some(upper) = two {
            assert_eq!(upper, "upper", "A and a are two files");
        } else {
            eprintln!("case flag not settable here: {failure:?}");
        }
        assert_eq!(again, None);
        assert!(not_a_folder.is_err());
    }

    /// Below the top, a junction (one raced in where a folder was missing) is refused before
    /// anything is made, so no folder appears, and no flag is set, outside the top.
    #[test]
    fn a_junction_below_the_top_is_refused() {
        let base = std::env::temp_dir().join(format!("konak-case-below-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (top, outside) = (base.join("root"), base.join("outside"));
        std::fs::create_dir_all(&top).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let j = top.join("j");
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&j).arg(&outside).output().unwrap();
        let at = create_dirs_case_sensitive(&j, &top);
        let through = create_dirs_case_sensitive(&j.join("sub"), &top);
        let leaked = outside.join("sub").exists();
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.status.success(), "{made:?}");
        assert!(at.is_err(), "{at:?}");
        assert!(through.is_err(), "{through:?}");
        assert!(!leaked, "nothing made through the junction");
    }

    /// A file where the folder should be is an error (as with `create_dir_all`), not a folder.
    #[test]
    fn a_file_at_the_folder_path_is_refused() {
        let base = std::env::temp_dir().join(format!("konak-case-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("Films"), "a file").unwrap();
        let r = create_dirs_case_sensitive(&base.join("Films"), &base.join("Films"));
        let _ = std::fs::remove_dir_all(&base);
        assert!(r.is_err(), "{r:?}");
    }

    /// Only the content folder or library (`top`) and what is made below it get the flag; a missing
    /// folder above it is made without it.
    #[test]
    fn folders_above_the_top_are_made_plainly() {
        let base = std::env::temp_dir().join(format!("konak-case-top-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let _ = take_case_flag_failure();
        let (above, top) = (base.join("New"), base.join("New").join("Films"));
        create_dirs_case_sensitive(&top.join("sub"), &top).unwrap();
        let failure = take_case_flag_failure();
        let count = |dir: &std::path::Path| {
            std::fs::write(dir.join("X"), "upper").unwrap();
            std::fs::write(dir.join("x"), "lower").unwrap();
            std::fs::read_dir(dir).unwrap().flatten().filter(|e| e.path().is_file()).count()
        };
        let (above_files, top_files, sub_files) = (count(&above), count(&top), count(&top.join("sub")));
        let _ = std::fs::remove_dir_all(&base);
        if failure.is_none() {
            assert_eq!((above_files, top_files, sub_files), (1, 2, 2), "only the top and below are case-sensitive");
        } else {
            eprintln!("case flag not settable here: {failure:?}");
            assert_eq!(above_files, 1);
        }
    }

    /// A junction is never taken for a plain folder and the flag is never set through one; but a
    /// junction the user made for a content folder, library or restore root is used as the folder
    /// (it already exists, so it is not marked), and folders below it are made.
    #[test]
    fn a_junction_is_not_a_plain_folder() {
        let base = std::env::temp_dir().join(format!("konak-case-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("target")).unwrap();
        let link = base.join("link");
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(base.join("target")).output().unwrap();
        let (plain_target, plain_link) = (is_plain_folder(&base.join("target")), is_plain_folder(&link));
        let flag = set_case_sensitive(&link);
        let _ = take_case_flag_failure();
        let existing = create_dirs_case_sensitive(&link, &link);
        let below = create_dirs_case_sensitive(&link.join("sub"), &link);
        let sub_made = base.join("target").join("sub").is_dir();
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.status.success(), "{made:?}");
        assert!(plain_target && !plain_link);
        assert!(flag.unwrap_err().contains("link or junction"));
        assert!(existing.is_ok(), "an existing junction is the user's folder: {existing:?}");
        assert!(below.is_ok() && sub_made, "{below:?}");
    }

    /// The ACEs of a DACL in SDDL, each split into its six fields.
    fn aces(dacl: &str) -> Vec<Vec<String>> {
        dacl.split('(').skip(1).map(|a| a.trim_end_matches(')').split(';').map(String::from).collect()).collect()
    }

    fn user() -> String {
        crate::pipe::written_sid(&crate::pipe::current_user_sid().unwrap())
    }

    /// A1, A5: the top Konak makes is private (the user, SYSTEM, Administrators; full control
    /// inherited below; nothing from the parent), and a folder made in it later inherits that.
    #[test]
    fn a_made_top_is_private_and_passes_it_down() {
        let base = std::env::temp_dir().join(format!("konak-acl-top-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let _ = take_private_failure();
        let top = base.join("Films");
        create_dirs_case_sensitive(&top, &top).unwrap();
        let failure = take_private_failure();
        let top_acl = dacl(&top);
        std::fs::create_dir(top.join("later")).unwrap();
        let later_acl = dacl(&top.join("later"));
        let _ = std::fs::remove_dir_all(&base);
        let u = user();
        assert_eq!(failure, None);
        assert_eq!(top_acl, format!("D:P(A;OICI;FA;;;{u})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"));
        let later = aces(&later_acl);
        let mut trustees: Vec<&str> = later.iter().map(|a| a[5].as_str()).collect();
        trustees.sort_unstable();
        let mut want = vec![u.as_str(), "SY", "BA"];
        want.sort_unstable();
        assert_eq!(trustees, want, "{later_acl}");
        assert!(later.iter().all(|a| a[0] == "A" && a[1] == "OICIID" && a[2] == "FA"), "{later_acl}");
    }

    /// A2: a top that already exists keeps its permissions exactly.
    #[test]
    fn an_existing_top_keeps_its_permissions() {
        let base = std::env::temp_dir().join(format!("konak-acl-existing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let top = base.join("Films");
        std::fs::create_dir_all(&top).unwrap();
        let before = dacl(&top);
        create_dirs_case_sensitive(&top.join("sub"), &top).unwrap();
        let after = dacl(&top);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(before, after);
    }

    /// Makes `top` (its parent `base` exists) and returns (result, top's DACL or "", the reason).
    fn make_top(base: &std::path::Path) -> (std::io::Result<()>, String, Option<String>) {
        let top = base.join("Films");
        let _ = take_private_failure();
        let made = create_dirs_case_sensitive(&top, &top);
        let failure = take_private_failure();
        (made, if top.is_dir() { dacl(&top) } else { String::new() }, failure)
    }

    fn private(u: &str) -> String {
        format!("D:P(A;OICI;FA;;;{u})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")
    }

    /// R2(b): folders Konak makes above the top are private too; a folder that already existed
    /// (here `base`, given an inheritable entry of its own) keeps its permissions.
    #[test]
    fn folders_made_above_the_top_are_private_and_existing_ones_untouched() {
        let base = std::env::temp_dir().join(format!("konak-acl-above-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let u = crate::pipe::current_user_sid().unwrap();
        let sd = crate::pipe::Descriptor::from_sddl(&format!("D:(A;OICI;FA;;;{u})(A;OICI;FR;;;WD)")).unwrap();
        create_dir_with(&base, &sd).unwrap();
        let before = dacl(&base);
        let (above, top) = (base.join("New"), base.join("New").join("Films"));
        let _ = take_private_failure();
        create_dirs_case_sensitive(&top, &top).unwrap();
        let failure = take_private_failure();
        let (above_acl, top_acl, after) = (dacl(&above), dacl(&top), dacl(&base));
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(failure, None);
        assert_eq!(above_acl, private(&user()));
        assert_eq!(top_acl, private(&user()));
        assert_eq!(before, after, "an existing folder keeps its permissions");
    }

    /// A6, I2: when the private create fails, the folder is still made the plain way and the reason
    /// waits for the caller's log, until taken.
    #[test]
    fn a_failed_private_create_still_makes_the_folder() {
        let base = std::env::temp_dir().join(format!("konak-acl-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        set_private_create_hook(Some(|_| Err(std::io::Error::other("injected failure"))));
        let (made, top_acl, failure) = make_top(&base);
        set_private_create_hook(None);
        let again = take_private_failure();
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.is_ok(), "{made:?}");
        assert!(!top_acl.is_empty() && !top_acl.starts_with("D:P"), "made plainly: {top_acl}");
        let failure = failure.expect("the reason is recorded");
        assert!(failure.contains("made without the private permissions") && failure.contains("Films") && failure.contains("injected"), "{failure}");
        assert_eq!(again, None);
    }

    /// I2: when the plain fallback does not make the folder either, no reason is recorded (nothing
    /// was "made without the private permissions").
    #[test]
    fn no_reason_when_the_fallback_makes_nothing() {
        let base = std::env::temp_dir().join(format!("konak-acl-nothing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        // A file appears at the path while the private create fails: the plain create meets it.
        set_private_create_hook(Some(|p| {
            std::fs::write(p, "a file")?;
            Err(std::io::Error::other("injected failure"))
        }));
        let (made, _, failure) = make_top(&base);
        set_private_create_hook(None);
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.is_err());
        assert_eq!(failure, None);
    }

    /// G1: a folder someone else made meanwhile ("already exists") is theirs: accepted, its
    /// permissions unchanged, no reason recorded.
    #[test]
    fn a_folder_made_meanwhile_is_left_as_it_is() {
        let base = std::env::temp_dir().join(format!("konak-acl-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        set_private_create_hook(Some(|p| {
            std::fs::create_dir(p)?;
            Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
        }));
        let (made, top_acl, failure) = make_top(&base);
        set_private_create_hook(None);
        std::fs::create_dir(base.join("plain")).unwrap();
        let plain_acl = dacl(&base.join("plain"));
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.is_ok(), "{made:?}");
        assert_eq!(top_acl, plain_acl, "as made by the other party");
        assert_eq!(failure, None);
    }

    /// R1, I1: on a network drive or a disk without permissions the folder is made plainly, and the
    /// reason says why.
    #[test]
    fn network_and_fat_folders_are_made_plainly_and_say_why() {
        let mut results = vec![];
        for (v, why) in [(Volume::Remote, "network"), (Volume::NoAcls, "keeps no permissions")] {
            let base = std::env::temp_dir().join(format!("konak-acl-vol-{v:?}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            set_volume_hook(Some(v));
            let (made, top_acl, failure) = make_top(&base);
            set_volume_hook(None);
            let _ = std::fs::remove_dir_all(&base);
            results.push((v, why, made.is_ok(), top_acl, failure));
        }
        for (v, why, ok, top_acl, failure) in results {
            assert!(ok, "{v:?}");
            assert!(!top_acl.is_empty() && !top_acl.starts_with("D:P"), "{v:?}: {top_acl}");
            let failure = failure.unwrap_or_default();
            assert!(failure.contains("made without the private permissions") && failure.contains(why), "{v:?}: {failure}");
        }
    }

    /// R1: a UNC path is a network folder, told from the path alone.
    #[test]
    fn a_unc_path_is_remote() {
        assert_eq!(volume_of(std::path::Path::new(r"\\server\share\Films")), Volume::Remote);
        assert_eq!(volume_of(std::path::Path::new(r"\\?\UNC\server\share\Films")), Volume::Remote);
        assert_eq!(volume_of(&std::env::temp_dir()), Volume::Local, "the temp folder is on NTFS");
    }

    /// I4: a top longer than CreateDirectoryW's plain limit (248) is still made private.
    #[test]
    fn a_long_top_is_private() {
        let base = std::env::temp_dir().join(format!("konak-acl-long-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let parent = base.join("a".repeat(100)).join("b".repeat(100));
        std::fs::create_dir_all(&parent).unwrap();
        let top = parent.join("c".repeat(60));
        assert!(top.as_os_str().len() > 260);
        let _ = take_private_failure();
        let made = create_dirs_case_sensitive(&top, &top);
        let failure = take_private_failure();
        let is_dir = top.is_dir();
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.is_ok() && is_dir, "{made:?}");
        assert_eq!(failure, None);
    }

    /// I5: a NUL inside the path is refused, as std::fs refuses it, never cut short.
    #[test]
    fn a_nul_in_the_path_is_refused() {
        let base = std::env::temp_dir().join(format!("konak-acl-nul-{}", std::process::id()));
        let sd = crate::pipe::Descriptor::from_sddl("D:P(A;OICI;FA;;;SY)").unwrap();
        let r = create_dir_with(std::path::Path::new(&format!("{}\0x", base.display())), &sd);
        let cut = base.exists();
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(r.map_err(|e| e.kind()), Err(std::io::ErrorKind::InvalidInput));
        assert!(!cut, "nothing made at the shorter path");
    }

    /// G2: an empty folder the user chose gets the private permissions in place of its own; one
    /// holding anything keeps them.
    #[test]
    fn make_private_replaces_the_acl_of_an_empty_folder_only() {
        let base = std::env::temp_dir().join(format!("konak-acl-chosen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (empty, used) = (base.join("New folder"), base.join("Used"));
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&used).unwrap();
        std::fs::write(used.join("a.txt"), "user file").unwrap();
        let used_before = dacl(&used);
        let (e, u) = (make_private(&empty), make_private(&used));
        let (empty_acl, used_after) = (dacl(&empty), dacl(&used));
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(e, Ok(()));
        // SetNamedSecurityInfoW also marks the DACL auto-inherited (AI); the entries are the same.
        assert_eq!(empty_acl, private(&user()).replacen("D:P", "D:PAI", 1));
        assert!(u.is_err(), "{u:?}");
        assert_eq!(used_before, used_after);
    }

    /// N1: a junction at the chosen folder is refused; its target, holding a file, keeps its
    /// permissions.
    #[test]
    fn make_private_leaves_a_junctions_target_alone() {
        let base = std::env::temp_dir().join(format!("konak-acl-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (target, chosen) = (base.join("target"), base.join("chosen"));
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("a.txt"), "user file").unwrap();
        let linked = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&chosen).arg(&target).output().unwrap();
        let (before, file_before) = (dacl(&target), dacl(&target.join("a.txt")));
        let r = make_private(&chosen);
        let (after, file_after) = (dacl(&target), dacl(&target.join("a.txt")));
        let _ = std::fs::remove_dir(&chosen);
        let _ = std::fs::remove_dir_all(&base);
        assert!(linked.status.success(), "{linked:?}");
        assert!(r.is_err(), "{r:?}");
        assert_eq!((before, file_before), (after, file_after));
    }

    /// N1: a junction swapped in for the chosen folder after it was checked (the seam runs right
    /// before the permissions are set) is never followed: its target keeps its permissions.
    #[test]
    fn make_private_never_follows_a_junction_swapped_in() {
        let base = std::env::temp_dir().join(format!("konak-acl-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (target, chosen) = (base.join("target"), base.join("chosen"));
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&chosen).unwrap();
        std::fs::write(target.join("a.txt"), "user file").unwrap();
        let (before, file_before) = (dacl(&target), dacl(&target.join("a.txt")));
        BEFORE_SET_HOOK.with(|f| {
            f.set(Some(|p| {
                std::fs::rename(p, p.with_extension("gone"))?;
                let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(p).arg(p.with_file_name("target")).output()?;
                assert!(made.status.success(), "{made:?}");
                Ok(())
            }))
        });
        let r = make_private(&chosen);
        BEFORE_SET_HOOK.with(|f| f.set(None));
        let (after, file_after) = (dacl(&target), dacl(&target.join("a.txt")));
        let (still_plain, chosen_acl) = (is_plain_folder(&chosen), dacl(&chosen));
        let _ = std::fs::remove_dir(&chosen);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!((before, file_before), (after, file_after), "the target was not touched");
        // Held open without delete sharing, the folder cannot be renamed away meanwhile: it is the
        // one made private.
        assert_eq!(r, Ok(()));
        assert!(still_plain, "the swap was refused");
        assert!(chosen_acl.starts_with("D:P") && chosen_acl.contains(";;;SY)"), "{chosen_acl}");
    }

    /// N4: a chosen folder with a long path is made private too.
    #[test]
    fn make_private_takes_a_long_path() {
        let base = std::env::temp_dir().join(format!("konak-acl-long-chosen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let chosen = base.join("a".repeat(100)).join("b".repeat(100)).join("c".repeat(60));
        std::fs::create_dir_all(&chosen).unwrap();
        let r = make_private(&chosen);
        let acl = dacl(&chosen);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(r, Ok(()));
        assert!(acl.starts_with("D:P") && acl.contains(";;;SY)"), "{acl}");
    }

    /// N3: Windows names the volume of a long path; a path it cannot answer for falls back to its
    /// drive root.
    #[test]
    fn the_volume_root_of_a_long_or_unknown_path() {
        let base = std::env::temp_dir().join(format!("konak-acl-vol-long-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let long = base.join("a".repeat(100)).join("b".repeat(100)).join("c".repeat(60));
        std::fs::create_dir_all(&long).unwrap();
        let got = volume_root(&long);
        let _ = std::fs::remove_dir_all(&base);
        let drive = std::env::temp_dir().to_string_lossy()[..3].to_string();
        assert_eq!(got, Some(std::path::PathBuf::from(&drive)));
        assert_eq!(volume_root(std::path::Path::new(r"Q:\\no\such")).map(|p| p.to_string_lossy().to_uppercase()), Some(r"Q:\".to_string()));
    }

    /// The shared predicate of the install (before `make_private`) and the wizard's check: only an
    /// existing, plain, entirely empty folder on a local disk that keeps permissions.
    #[test]
    fn which_chosen_folders_become_private() {
        let base = std::env::temp_dir().join(format!("konak-acl-becomes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (empty, with_sub, target, link) = (base.join("empty"), base.join("with-sub"), base.join("target"), base.join("link"));
        for d in [&empty, &with_sub.join("sub"), &target] {
            std::fs::create_dir_all(d).unwrap();
        }
        let linked = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&target).output().unwrap();
        let got = (becomes_private(&empty), becomes_private(&with_sub), becomes_private(&link), becomes_private(&base.join("missing")));
        set_volume_hook(Some(Volume::Remote));
        let remote = becomes_private(&empty);
        set_volume_hook(Some(Volume::NoAcls));
        let fat = becomes_private(&empty);
        set_volume_hook(None);
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&base);
        assert!(linked.status.success(), "{linked:?}");
        assert_eq!(got, (true, false, false, false), "(empty, empty subfolder, junction, missing)");
        assert!(!remote && !fat);
    }

    /// L1: an empty folder whose permissions the user may not change (no WRITE_DAC, and the owner's
    /// implicit right taken away by an OWNER RIGHTS entry) does not become private: the wizard
    /// does not promise what the install cannot do.
    #[test]
    fn a_folder_the_user_cannot_change_does_not_become_private() {
        let base = std::env::temp_dir().join(format!("konak-acl-nodac-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let locked = base.join("locked");
        let u = crate::pipe::current_user_sid().unwrap();
        // Modify (read, write, execute, delete) without WRITE_DAC; the owner only reads the ACL.
        let sd = crate::pipe::Descriptor::from_sddl(&format!("D:P(A;OICI;0x1301bf;;;{u})(A;;RC;;;OW)")).unwrap();
        create_dir_with(&locked, &sd).unwrap();
        let got = becomes_private(&locked);
        let made = make_private(&locked);
        let _ = std::fs::remove_dir_all(&base);
        assert!(!got, "the user may not change its permissions");
        assert!(made.is_err(), "{made:?}");
    }

    #[test]
    fn verbatim_resource_dirs_become_plain() {
        assert_eq!(plain(PathBuf::from(r"\\?\C:\Program Files\Konak")), PathBuf::from(r"C:\Program Files\Konak"));
        assert_eq!(plain(PathBuf::from(r"\\?\UNC\nas\share\Konak")), PathBuf::from(r"\\nas\share\Konak"));
        assert_eq!(plain(PathBuf::from(r"C:\Konak")), PathBuf::from(r"C:\Konak"));
        let p = Paths::from_env(PathBuf::from(r"\\?\C:\Users\u\AppData\Local\Konak"), &|_| None);
        assert_eq!(p.caddy(), PathBuf::from(r"C:\Users\u\AppData\Local\Konak\bin\caddy.exe"));
    }

    #[test]
    fn uninstall_ignores_overrides_unless_dev() {
        let env = |skip: Option<&'static str>| {
            move |k: &str| match k {
                "LOCALAPPDATA" => Some(r"C:\Users\u\AppData\Local".to_string()),
                "USERPROFILE" => Some(r"C:\Users\u".to_string()),
                "KONAK_HOME" => Some(r"D:\elsewhere".to_string()),
                "KONAK_DISTRO" => Some("konak-podman".to_string()),
                "KONAK_MEDIA" => Some(r"D:\m".to_string()),
                "KONAK_PHOTOS" => Some(r"D:\p".to_string()),
                "KONAK_DATA" => Some(r"D:\d".to_string()),
                "KONAK_SKIP_ELEVATION" => skip.map(String::from),
                _ => None,
            }
        };
        let real = Paths::from_env(PathBuf::from("res"), &uninstall_env(&env(None)));
        assert_eq!(real.home, PathBuf::from(r"C:\Users\u\AppData\Local\Konak"));
        assert_eq!(real.distro, "konak");
        assert_eq!(real.media, PathBuf::from(r"C:\Users\u\Konak\Media"));
        assert_eq!(real.photos, PathBuf::from(r"C:\Users\u\Konak\Photos"));
        assert_eq!(real.data, PathBuf::from(r"C:\Users\u\Konak\Data"));
        assert_eq!(Paths::from_env(PathBuf::from("res"), &uninstall_env(&env(Some("0")))).distro, "konak");

        let dev = Paths::from_env(PathBuf::from("res"), &uninstall_env(&env(Some("1"))));
        assert_eq!((dev.home, dev.distro), (PathBuf::from(r"D:\elsewhere"), "konak-podman".to_string()));
        // The app itself keeps honoring them.
        assert_eq!(Paths::from_env(PathBuf::from("res"), &env(None)).distro, "konak-podman");
    }
}
