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
/// A `top` made here is made private (`create_private_dir`); where that fails for any reason but
/// "already exists" (a FAT or exFAT disk), it is made plainly and the reason waits in
/// `take_private_failure`. Folders that already exist keep their permissions.
pub fn create_dirs_case_sensitive(dir: &std::path::Path, top: &std::path::Path) -> std::io::Result<()> {
    PRIVATE_FAILURE.with(|f| f.borrow_mut().take());
    let below_top = |p: &std::path::Path| p != top && p.starts_with(top);
    let not_plain = || dir.ancestors().find(|a| below_top(a) && a.exists() && !is_plain_folder(a)).map(|a| std::io::Error::new(std::io::ErrorKind::AlreadyExists, format!("{} is a link or junction, not a plain folder", a.display())));
    if let Some(e) = not_plain() {
        return Err(e);
    }
    let missing: Vec<&std::path::Path> = dir.ancestors().take_while(|p| !p.as_os_str().is_empty() && !p.exists()).collect();
    // One level at a time, each marked while still empty: Windows refuses the flag on a folder
    // that holds anything (ERROR_DIR_NOT_EMPTY).
    for made in missing.into_iter().rev() {
        let created = if made == top {
            create_private_dir(made).or_else(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    return Err(e);
                }
                PRIVATE_FAILURE.with(|f| *f.borrow_mut() = Some(format!("{}: made without the private permissions: {e}", made.display())));
                std::fs::create_dir(made)
            })
        } else {
            std::fs::create_dir(made)
        };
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
    let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
    let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.as_ptr(), bInheritHandle: 0 };
    // SAFETY: `wide` is a NUL-terminated path; `sa` and the descriptor it points to live for the call.
    if unsafe { CreateDirectoryW(wide.as_ptr(), &sa) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Makes folder `p` private: full control for the current user, SYSTEM and Administrators,
/// passed down to everything made in it, nothing inherited from its parent. Set at creation, so no
/// moment exists in which another account can open it.
fn create_private_dir(p: &std::path::Path) -> std::io::Result<()> {
    #[cfg(test)]
    if INJECT_PRIVATE_FAILURE.with(|f| f.get()) {
        return Err(std::io::Error::other("injected failure"));
    }
    let sid = crate::pipe::current_user_sid().map_err(std::io::Error::other)?;
    let sd = crate::pipe::Descriptor::from_sddl(&format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")).map_err(std::io::Error::other)?;
    create_dir_with(p, &sd)
}

/// The reason the top made by the last `create_dirs_case_sensitive` call on this thread did not
/// get the private permissions (it was made plainly); cleared by the call.
pub fn take_private_failure() -> Option<String> {
    PRIVATE_FAILURE.with(|f| f.borrow_mut().take())
}

#[cfg(test)]
thread_local! {
    static INJECT_PRIVATE_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test seam: makes `create_private_dir` fail on this thread, as on a disk without permissions.
#[cfg(test)]
fn inject_private_failure(on: bool) {
    INJECT_PRIVATE_FAILURE.with(|f| f.set(on));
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
    /// folder above it is made plainly.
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

    /// The DACL of `p` as SDDL, as Windows writes it (well-known SIDs as aliases).
    fn dacl(p: &std::path::Path) -> String {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Authorization::{ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT};
        use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
        let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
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

    /// A3: a folder made above the top is the user's, made plainly: it inherits from its parent.
    /// The parent gets an inheritable entry of its own, so this holds whatever the temp folder passes.
    #[test]
    fn a_folder_made_above_the_top_inherits() {
        let base = std::env::temp_dir().join(format!("konak-acl-above-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let u = crate::pipe::current_user_sid().unwrap();
        let sd = crate::pipe::Descriptor::from_sddl(&format!("D:(A;OICI;FA;;;{u})(A;OICI;FR;;;WD)")).unwrap();
        create_dir_with(&base, &sd).unwrap();
        let (above, top) = (base.join("New"), base.join("New").join("Films"));
        create_dirs_case_sensitive(&top, &top).unwrap();
        let above_acl = dacl(&above);
        let _ = std::fs::remove_dir_all(&base);
        assert!(!above_acl.starts_with("D:P"), "{above_acl}");
        assert!(aces(&above_acl).iter().any(|a| a[1].contains("ID") && a[2] == "FR" && a[5] == "WD"), "{above_acl}");
    }

    /// A6: when the private create fails (a disk without permissions), the folder is still made the
    /// plain way and the reason waits for the caller's log.
    #[test]
    fn a_failed_private_create_still_makes_the_folder() {
        let base = std::env::temp_dir().join(format!("konak-acl-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let top = base.join("Films");
        inject_private_failure(true);
        let made = create_dirs_case_sensitive(&top, &top);
        inject_private_failure(false);
        let failure = take_private_failure();
        let (is_dir, top_acl) = (top.is_dir(), if top.is_dir() { dacl(&top) } else { String::new() });
        let again = take_private_failure();
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.is_ok() && is_dir, "{made:?}");
        assert!(!top_acl.starts_with("D:P"), "made plainly: {top_acl}");
        let failure = failure.expect("the reason is recorded");
        assert!(failure.contains("made without the private permissions") && failure.contains("Films"), "{failure}");
        assert_eq!(again, None);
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
