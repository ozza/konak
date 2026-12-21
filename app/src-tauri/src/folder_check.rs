//! The install wizard's check of a content folder the user picks, before Install.

use crate::catalog::AppDefinition;
use crate::paths::Paths;
use serde::Serialize;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// What the wizard shows for a chosen folder. `problem` is an error code the panel explains
/// (`errors.<code>`), `None` when the folder can be used.
#[derive(Serialize, Debug, PartialEq, Default)]
pub struct FolderCheck {
    pub exists: bool,
    pub holds_files: bool,
    pub free_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub problem: Option<String>,
    /// Inside a folder a cloud app syncs (`sync_roots`): allowed, the wizard warns.
    pub cloud_synced: bool,
    /// The install makes this existing folder private (`paths::becomes_private`, the predicate the
    /// install itself uses); the wizard says so only then.
    pub becomes_private: bool,
}

/// Checks `path` as the folder of content entry `var` of catalog app `id`, in this order: a drive
/// path of this PC (`folder_not_local`), not a drive root (`folder_drive_root`), not leading into a
/// WSL distro (`folder_not_local`, `records::leads_into_wsl`), not holding Windows or app secrets
/// (`folder_sensitive`, `records::sensitive_folder`; `folder_sensitive_unknown` when the
/// folders it guards cannot be found), a folder or nothing
/// at the path (`folder_is_file`), no files shared with another folder (`folder_conflict`,
/// `records::folder_conflict`; `folder_conflict_backup` when the backup location is the only
/// clash), then a probe (`probe`). A folder that does not exist is probed on
/// its nearest existing parent and is not made.
pub fn check(paths: &Paths, id: &str, var: &str, path: &str) -> Result<FolderCheck, String> {
    let m = crate::catalog::get(id).ok_or("unknown_app")?;
    if !matches!(m.storage().get(var), Some(crate::catalog::Storage::Content { .. })) {
        // A backup of a revision that had it: the restore puts its files in the default folder.
        return Err("folder_entry_unknown".into());
    }
    let refused = |code: &str| Ok(FolderCheck { problem: Some(code.to_string()), ..FolderCheck::default() });
    if !crate::records::windows_folder_ok(path) {
        return refused("folder_not_local");
    }
    if path.trim_end_matches('\\').len() == 2 {
        return refused("folder_drive_root");
    }
    if crate::records::leads_into_wsl(path) {
        return refused("folder_not_local");
    }
    match crate::records::sensitive_folder(path) {
        Some(false) => {}
        Some(true) => return refused("folder_sensitive"),
        None => return refused("folder_sensitive_unknown"),
    }
    let dir = Path::new(path);
    // None: the drive itself is not there.
    let Some(base) = dir.ancestors().find(|p| p.exists()) else {
        return refused("folder_not_local");
    };
    let exists = dir.is_dir();
    let (free_bytes, total_bytes) = crate::diag::disk_space_bytes(dir).unzip();
    let problem = if !base.is_dir() {
        Some("folder_is_file")
    } else if crate::records::folder_conflict(paths, m, &[(var.to_string(), path.to_string())].into()).is_some() {
        // The backup location alone: Settings can move it, and the wizard says so.
        Some(if crate::records::conflict_is_backup_only(paths, m, &[(var.to_string(), path.to_string())].into()) { "folder_conflict_backup" } else { "folder_conflict" })
    } else {
        probe(paths, base)
    };
    Ok(FolderCheck {
        exists,
        // A file at any depth; a folder that cannot be told (unreadable, a junction) counts as one.
        holds_files: exists && crate::restore::holds_a_file(dir) != Some(false),
        free_bytes,
        total_bytes,
        problem: problem.map(str::to_string),
        cloud_synced: in_sync_root(path, &sync_roots()),
        // After the probe, which removes its own folder again.
        becomes_private: problem.is_none() && crate::paths::becomes_private(dir),
    })
}

/// Folders a cloud app syncs: OneDrive's (its own variables, personal and work), the usual folders
/// of other sync apps in the user's profile, and every sync root registered with Windows.
fn sync_roots() -> Vec<std::path::PathBuf> {
    let mut roots: Vec<std::path::PathBuf> = ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"].iter().filter_map(std::env::var_os).map(Into::into).collect();
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        roots.extend(["Dropbox", "iCloudDrive", "Google Drive", "My Drive", "Box"].iter().map(|n| Path::new(&profile).join(n)));
    }
    roots.extend(registry_sync_roots(windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager"));
    roots
}

/// The folders under `key` laid out as Windows' SyncRootManager: one sub-key per sync root, whose
/// `UserSyncRoots` sub-key holds a text value per user (the user's SID -> the folder). Every user's
/// folder is taken; another user's lies in their own profile. Nothing when the key cannot be read.
fn registry_sync_roots(root: windows_sys::Win32::System::Registry::HKEY, key: &str) -> Vec<std::path::PathBuf> {
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW, HKEY, KEY_READ, REG_EXPAND_SZ, REG_SZ};
    const NO_MORE_ITEMS: u32 = 259;
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let open = |parent: HKEY, sub: &str| {
        let mut h: HKEY = std::ptr::null_mut();
        // SAFETY: a NUL-terminated name and a valid out pointer; the handle is closed by the caller.
        (unsafe { RegOpenKeyExW(parent, wide(sub).as_ptr(), 0, KEY_READ, &mut h) } == 0).then_some(h)
    };
    let Some(manager) = open(root, key) else { return vec![] };
    let mut roots = vec![];
    for i in 0.. {
        let mut name = [0u16; 512];
        let mut len = name.len() as u32;
        // SAFETY: the buffer and its length in characters; no class or time asked for.
        match unsafe { RegEnumKeyExW(manager, i, name.as_mut_ptr(), &mut len, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) } {
            0 => {}
            NO_MORE_ITEMS => break,
            _ => continue,
        }
        let Some(users) = open(manager, &format!(r"{}\UserSyncRoots", String::from_utf16_lossy(&name[..len as usize]))) else { continue };
        for j in 0.. {
            let mut value = [0u16; 256];
            let mut value_len = value.len() as u32;
            let mut data = [0u16; 1024];
            let mut data_bytes = std::mem::size_of_val(&data) as u32;
            let mut kind = 0u32;
            // SAFETY: both buffers with their sizes (characters for the name, bytes for the data).
            match unsafe { RegEnumValueW(users, j, value.as_mut_ptr(), &mut value_len, std::ptr::null(), &mut kind, data.as_mut_ptr().cast(), &mut data_bytes) } {
                0 => {}
                NO_MORE_ITEMS => break,
                // Too long for the buffers: not a folder Konak could be given anyway.
                _ => continue,
            }
            if kind == REG_SZ || kind == REG_EXPAND_SZ {
                let text = String::from_utf16_lossy(&data[..data_bytes as usize / 2]);
                let text = text.trim_end_matches('\0');
                if !text.is_empty() {
                    roots.push(std::path::PathBuf::from(text));
                }
            }
        }
        // SAFETY: a handle opened above.
        unsafe { RegCloseKey(users) };
    }
    // SAFETY: a handle opened above.
    unsafe { RegCloseKey(manager) };
    roots
}

/// Whether `path` is one of `roots` or lies inside one (Windows paths: case and a trailing `\`
/// do not count; a root shorter than a folder on a drive is ignored).
fn in_sync_root(path: &str, roots: &[std::path::PathBuf]) -> bool {
    let norm = |p: &str| p.trim_end_matches('\\').to_lowercase();
    let path = norm(path);
    roots.iter().map(|r| norm(&r.to_string_lossy())).filter(|r| r.len() > 3).any(|r| path == r || path.starts_with(&format!("{r}\\")))
}

/// The size walks started so far: a walk gives up once a newer one starts (`size_walk`).
static SIZE_WALKS: AtomicU64 = AtomicU64::new(0);

/// Bytes of the files in the content folder `path` (what including it in backups costs now), `None`
/// when it is not a folder on a drive of this PC, or when a newer size walk started meanwhile (the
/// wizard only shows the newest one, so an older walk of a large folder stops reading the disk).
/// Separate from `check`: walking a large folder takes long, and the wizard does not wait for it.
pub fn size(path: &str) -> Option<u64> {
    let dir = Path::new(path);
    if !(crate::records::windows_folder_ok(path) && dir.is_dir()) {
        return None;
    }
    size_walk(dir, &SIZE_WALKS, &|| ())
}

/// The size of `dir` as walk number `walks + 1`; `None` once `walks` moved on. `each_file` runs before
/// every file (a test starts a newer walk there).
fn size_walk(dir: &Path, walks: &AtomicU64, each_file: &dyn Fn()) -> Option<u64> {
    let mine = walks.fetch_add(1, Ordering::SeqCst) + 1;
    crate::backup::folder_size_while(dir, &mut || {
        each_file();
        walks.load(Ordering::SeqCst) == mine
    })
}

/// Makes `<dir>\.konak-check-<random>` the way an install makes a content folder
/// (`paths::create_dirs_case_sensitive`), writes a file `a` in it and looks for `A`: found, the
/// flag did not hold (a non-NTFS drive, or a folder where the user lacks the rights, such as one at
/// `C:\` root). Removes both again.
fn probe(paths: &Paths, dir: &Path) -> Option<&'static str> {
    probe_with(paths, dir, &|t| crate::paths::create_dirs_case_sensitive(t, t))
}

/// `probe`, with how the test folder is made passed in (so a folder that keeps no case is tested
/// on the dev PC's NTFS).
fn probe_with(paths: &Paths, dir: &Path, make: &dyn Fn(&Path) -> std::io::Result<()>) -> Option<&'static str> {
    probe_random(paths, dir, make, &|b| getrandom::fill(b).map_err(|e| e.to_string()))
}

/// `probe_with`, with the source of random bytes passed in. The folder and the file in it get random
/// names, and the file is made only if it is new: a folder swapped for a junction meanwhile never
/// gets an existing file truncated or deleted. Without random bytes nothing is made. A plain folder
/// a killed probe left (`.konak-check-*`) is removed first.
fn probe_random(paths: &Paths, dir: &Path, make: &dyn Fn(&Path) -> std::io::Result<()>, fill: &dyn Fn(&mut [u8]) -> Result<(), String>) -> Option<&'static str> {
    let mut random = [0u8; 16];
    if let Err(e) = fill(&mut random) {
        crate::log(paths, &format!("folder check: no random bytes for the probe: {e}"));
        return Some("folder_not_writable");
    }
    // Only an empty leftover is removed (remove_dir never deletes what a folder holds, and on a
    // junction removes only the link): deleting files in one could follow a junction swapped in.
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ours = name.strip_prefix(".konak-check-").is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        if ours && std::fs::remove_dir(e.path()).is_err() {
            crate::log(paths, &format!("folder check: {} left by an earlier check is not empty; left as it is", e.path().display()));
        }
    }
    let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let (folder, file) = hex.split_at(16);
    let test = dir.join(format!(".konak-check-{folder}"));
    let name = format!("k{file}");
    let _ = crate::paths::take_case_flag_failure();
    let made = make(&test).and_then(|()| std::fs::OpenOptions::new().write(true).create_new(true).open(test.join(&name)).map(|_| ()));
    if let Some(why) = crate::paths::take_case_flag_failure() {
        crate::log(paths, &format!("folder check: {} cannot be made case-sensitive: {why}", dir.display()));
    }
    // The probe folder is removed below: whether it got the private permissions does not matter.
    let _ = crate::paths::take_private_failure();
    let case_sensitive = !test.join(name.to_uppercase()).exists();
    let _ = std::fs::remove_file(test.join(&name));
    let _ = std::fs::remove_dir(&test);
    verdict(&made, case_sensitive)
}

/// The probe's answer: a folder or file that could not be made, else a folder that is not
/// case-sensitive, is a problem.
fn verdict(made: &std::io::Result<()>, case_sensitive: bool) -> Option<&'static str> {
    match made {
        Err(_) => Some("folder_not_writable"),
        Ok(()) if !case_sensitive => Some("folder_no_case"),
        Ok(()) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A content entry the catalog does not know (a backup of a revision that had it) is a code the
    /// panel words, not a sentence.
    #[test]
    fn an_unknown_content_entry_is_a_code() {
        let paths = crate::settings::tests::temp_paths("check-unknown-entry");
        let got = check(&paths, "nextcloud", "OLD_FILES", r"D:\Files");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got, Err("folder_entry_unknown".to_string()));
    }

    /// An empty test folder in the dev PC's temp dir (NTFS), outside Konak's home.
    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("konak-folder-check-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run(paths: &Paths, p: &Path) -> FolderCheck {
        check(paths, "nextcloud", "NC_FILES", &p.to_string_lossy()).unwrap()
    }

    fn entries(p: &Path) -> Vec<String> {
        std::fs::read_dir(p).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
    }

    /// A folder that holds Windows or app settings and secrets, or one holding such a folder, is
    /// refused; the user's own folders pass.
    #[test]
    fn a_folder_with_windows_or_app_secrets_is_refused() {
        let paths = crate::settings::tests::temp_paths("fc-sensitive");
        let base = temp("sensitive");
        let profile = base.join("Users").join("me");
        std::fs::create_dir_all(profile.join("Documents")).unwrap();
        crate::records::set_sensitive_places(crate::records::tests::fake_windows(&base));
        let roaming = run(&paths, &profile.join("AppData").join("Roaming").join("App"));
        let users = run(&paths, &base.join("Users"));
        let own = run(&paths, &profile.join("Documents").join("Cloud"));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((roaming.problem.as_deref(), users.problem.as_deref()), (Some("folder_sensitive"), Some("folder_sensitive")));
        assert_eq!(own.problem, None);
    }

    /// When the folders the rule guards cannot be found, the check refuses rather than passes.
    #[test]
    fn a_folder_is_refused_when_secret_folders_cannot_be_found() {
        let paths = crate::settings::tests::temp_paths("fc-sensitive-unknown");
        crate::records::set_sensitive_places(None);
        let got = run(&paths, &temp("sensitive-unknown").join("Cloud"));
        let _ = std::fs::remove_dir_all(temp("sensitive-unknown"));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got.problem.as_deref(), Some("folder_sensitive_unknown"));
    }

    /// A reinstall over kept data checks the app's own kept folder: its own record is no conflict.
    #[test]
    fn the_apps_own_kept_folder_is_no_conflict() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("fc-own-kept");
        let base = temp("own-kept");
        let folder = base.join("Cloud");
        let mut kept = crate::records::from_catalog(crate::catalog::get("nextcloud").unwrap());
        kept.storage_paths = [("NC_FILES".to_string(), folder.to_string_lossy().into_owned())].into_iter().collect();
        crate::records::save(&paths, &kept).unwrap();
        let got = run(&paths, &folder);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got.problem, None);
    }

    #[test]
    fn a_new_folder_is_fine_and_not_made() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("fc-new");
        let base = temp("new");
        let folder = base.join("Files").join("Cloud");
        let got = run(&paths, &folder);
        let made = folder.exists() || base.join("Files").exists();
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got.problem, None);
        assert!(!got.exists && !got.holds_files);
        assert!(got.free_bytes.is_some_and(|f| f > 0) && got.total_bytes.is_some_and(|t| t > 0), "{got:?}");
        assert!(!made, "the check makes no folder");
    }

    #[test]
    fn a_folder_with_files_says_so() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("fc-files");
        let base = temp("files");
        let empty = run(&paths, &base);
        std::fs::write(base.join("notes.txt"), "x").unwrap();
        let full = run(&paths, &base);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((empty.exists, empty.holds_files, empty.problem), (true, false, None));
        assert_eq!((full.exists, full.holds_files, full.problem), (true, true, None));
    }

    /// The wizard is told the folder becomes private exactly when the install makes it so: an
    /// entirely empty folder, not one holding an empty subfolder (which holds no files either).
    #[test]
    fn only_an_entirely_empty_folder_becomes_private() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("fc-private");
        let base = temp("private");
        let empty = run(&paths, &base);
        std::fs::create_dir(base.join("sub")).unwrap();
        let with_sub = run(&paths, &base);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((empty.holds_files, empty.becomes_private), (false, true));
        assert_eq!((with_sub.holds_files, with_sub.becomes_private), (false, false));
    }

    #[test]
    fn size_counts_the_files_of_a_local_folder_only() {
        let base = temp("size");
        let empty = size(&base.to_string_lossy());
        std::fs::create_dir(base.join("sub")).unwrap();
        std::fs::write(base.join("sub").join("notes.txt"), "abc").unwrap();
        let full = size(&base.to_string_lossy());
        let missing = size(&base.join("none").to_string_lossy());
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!((empty, full, missing, size(r"\\server\share\Files")), (Some(0), Some(3), None, None));
    }

    #[test]
    fn a_drive_root_and_a_unc_path_are_refused() {
        let paths = crate::settings::tests::temp_paths("fc-root");
        let code = |p: &str| check(&paths, "nextcloud", "NC_FILES", p).unwrap().problem;
        let got = [code(r"C:\"), code(r"D:\"), code(r"\\server\share\Files"), code("Files"), code("C:Files"), code(r"\\?\C:\Files")];
        let _ = std::fs::remove_dir_all(&paths.home);
        let want = ["folder_drive_root", "folder_drive_root", "folder_not_local", "folder_not_local", "folder_not_local", "folder_not_local"];
        assert_eq!(got.map(|c| c.unwrap_or_default()), want.map(str::to_string));
    }

    /// A folder that leads into a WSL distro (a mapped drive or a link to `\\wsl.localhost\...`),
    /// itself or through the nearest folder on its way that exists: its app's container would reach
    /// the distro's files as root.
    #[test]
    fn a_folder_that_leads_into_wsl_is_refused() {
        let paths = crate::settings::tests::temp_paths("fc-wsl");
        let link = temp("wsl-link");
        crate::settings::tests::leads_into_wsl(&link);
        let code = |p: &std::path::Path| check(&paths, "nextcloud", "NC_FILES", &p.to_string_lossy()).unwrap().problem;
        let (there, below) = (code(&link), code(&link.join("Files")));
        let _ = std::fs::remove_dir_all(&link);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((there.as_deref(), below.as_deref()), (Some("folder_not_local"), Some("folder_not_local")));
    }

    /// A folder that clashes only with the backup location says so (`folder_conflict_backup`), so
    /// the wizard can name the cause; any other clash is `folder_conflict`.
    #[test]
    fn a_clash_with_the_backup_location_is_told_apart() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("fc-backup");
        let base = temp("backup-clash");
        let location = base.join("Backups");
        std::fs::create_dir_all(&location).unwrap();
        crate::settings::update(&paths, |s| s.backup.location = Some(location.to_string_lossy().into_owned())).unwrap();
        let code = |p: &std::path::Path| check(&paths, "nextcloud", "NC_FILES", &p.to_string_lossy()).unwrap().problem;
        let (above, inside_home) = (code(&base), code(&paths.home.join("files")));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(above.as_deref(), Some("folder_conflict_backup"));
        assert_eq!(inside_home.as_deref(), Some("folder_conflict"));
    }

    #[test]
    fn a_file_at_the_path_is_refused() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("fc-file");
        let base = temp("file");
        std::fs::write(base.join("Cloud"), "x").unwrap();
        let got = run(&paths, &base.join("Cloud"));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got.problem.as_deref(), Some("folder_is_file"));
    }

    /// A folder where `a` and `A` are one file (here: a test folder made without the case flag,
    /// as on an exFAT or FAT drive) is `folder_no_case`; nothing is left behind.
    #[test]
    fn a_folder_that_keeps_no_case_is_refused() {
        let paths = crate::settings::tests::temp_paths("fc-no-case");
        let base = temp("no-case");
        let blind = probe_with(&paths, &base, &|t| std::fs::create_dir(t));
        let real = probe_with(&paths, &base, &|t| crate::paths::create_dirs_case_sensitive(t, t));
        let left = entries(&base);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(blind, Some("folder_no_case"));
        assert_eq!(real, None);
        assert!(left.is_empty(), "{left:?}");
    }

    /// An empty probe folder a killed check left (`.konak-check-<16 hex>`) is removed by the next
    /// probe of that folder. One that holds something stays (its files are never deleted: the
    /// folder could be a junction swapped in); a junction of that name loses only the link, never a
    /// file of the folder it leads to. Any other name stays. Without random bytes the probe fails instead of using a guessable name.
    #[test]
    fn the_probe_clears_empty_leftovers_and_needs_random_names() {
        let paths = crate::settings::tests::temp_paths("fc-leftover");
        let base = temp("leftover");
        let elsewhere = temp("leftover-target");
        std::fs::write(elsewhere.join("precious"), "x").unwrap();
        std::fs::create_dir_all(base.join(".konak-check-0000000000000000")).unwrap();
        std::fs::create_dir_all(base.join(".konak-check-1111111111111111")).unwrap();
        std::fs::write(base.join(".konak-check-1111111111111111").join("a"), "").unwrap();
        std::fs::create_dir_all(base.join(".konak-check-other")).unwrap();
        let junction = base.join(".konak-check-2222222222222222");
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&junction).arg(&elsewhere).stdout(std::process::Stdio::null()).status().unwrap();
        let ok = probe(&paths, &base);
        let left = entries(&base);
        let target = entries(&elsewhere);
        let no_random = probe_random(&paths, &base, &|t| crate::paths::create_dirs_case_sensitive(t, t), &|_| Err("no entropy".into()));
        let after = entries(&base);
        let _ = std::fs::remove_dir(&junction);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&elsewhere);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(made.success(), "junction");
        assert_eq!(ok, None);
        assert_eq!(left, [".konak-check-1111111111111111".to_string(), ".konak-check-other".to_string()]);
        assert_eq!(target, ["precious".to_string()], "nothing deleted through the junction");
        assert_eq!(no_random, Some("folder_not_writable"));
        assert_eq!(after, left, "nothing made");
    }

    /// Item 45.18 (T2-5): a chosen folder that is a junction is checked as what it leads to: one into
    /// the Konak home is a conflict; one to an empty folder elsewhere is that empty folder, and is not
    /// made private. A folder this user may not write in is refused by the probe itself, not only by
    /// `verdict`.
    #[test]
    fn a_chosen_junction_and_a_folder_denied_to_write_are_checked() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("fc-junction");
        let base = temp("junction");
        let elsewhere = temp("junction-target");
        let junction = |link: &Path, to: &Path| std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(link).arg(to).stdout(std::process::Stdio::null()).status().unwrap().success();
        std::fs::create_dir_all(paths.home.join("inside")).unwrap();
        let (to_home, to_elsewhere) = (base.join("ToHome"), base.join("ToElsewhere"));
        let made = junction(&to_home, &paths.home.join("inside")) && junction(&to_elsewhere, &elsewhere);
        let into_home = run(&paths, &to_home);
        let other = run(&paths, &to_elsewhere);
        let target_after = entries(&elsewhere);
        // Everyone denied making files and folders in it.
        let locked = base.join("Locked");
        std::fs::create_dir(&locked).unwrap();
        let icacls = |args: &[&str]| std::process::Command::new("icacls.exe").arg(&locked).args(args).stdout(std::process::Stdio::null()).status().unwrap().success();
        let denied = icacls(&["/deny", "*S-1-1-0:(WD,AD)"]);
        let locked_check = run(&paths, &locked);
        let unlocked = icacls(&["/remove:d", "*S-1-1-0"]);
        let _ = std::fs::remove_dir(&to_home);
        let _ = std::fs::remove_dir(&to_elsewhere);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&elsewhere);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(made && denied && unlocked, "junctions and ACL set up");
        assert_eq!(into_home.problem.as_deref(), Some("folder_conflict"), "{into_home:?}");
        assert_eq!((other.exists, other.holds_files, other.problem.as_deref(), other.becomes_private), (true, false, None, false), "{other:?}");
        assert!(target_after.is_empty(), "the probe leaves nothing in the target: {target_after:?}");
        assert_eq!(locked_check.problem.as_deref(), Some("folder_not_writable"), "{locked_check:?}");
    }

    #[test]
    fn the_probe_leaves_nothing_behind() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("fc-probe");
        let base = temp("probe");
        std::fs::create_dir(base.join("Cloud")).unwrap();
        let existing = run(&paths, &base.join("Cloud"));
        let missing = run(&paths, &base.join("New").join("Cloud"));
        let (in_folder, in_parent) = (entries(&base.join("Cloud")), entries(&base));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((existing.problem, missing.problem), (None, None));
        assert!(in_folder.is_empty(), "{in_folder:?}");
        assert_eq!(in_parent, vec!["Cloud".to_string()]);
    }

    #[test]
    fn a_folder_inside_the_konak_home_is_a_conflict() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("fc-home");
        let inside = run(&paths, &paths.home.join("Cloud"));
        let home = run(&paths, &paths.home);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(inside.problem.as_deref(), Some("folder_conflict"));
        assert_eq!(home.problem.as_deref(), Some("folder_conflict"));
    }

    /// A folder a cloud app syncs (OneDrive and the like) is allowed but flagged, so the wizard
    /// can warn: the sync app may upload every file, or keep files only online.
    #[test]
    fn a_folder_inside_a_sync_root_is_flagged() {
        let roots = [PathBuf::from(r"C:\Users\Jane\OneDrive"), PathBuf::from(r"C:\Users\Jane\OneDrive - Contoso\"), PathBuf::from("")];
        let flagged = |p: &str| in_sync_root(p, &roots);
        assert!(flagged(r"C:\Users\Jane\OneDrive") && flagged(r"c:\users\jane\onedrive\Konak\Cloud\"));
        assert!(flagged(r"C:\Users\Jane\OneDrive - Contoso\Files"));
        assert!(!flagged(r"C:\Users\Jane\OneDriveOld\Files") && !flagged(r"C:\Users\Jane\Documents\Cloud") && !flagged(r"D:\Cloud"));
        let paths = crate::settings::tests::temp_paths("fc-sync");
        let base = temp("sync");
        let got = run(&paths, &base);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(!got.cloud_synced, "a temp folder is not synced");
    }

    #[test]
    fn a_folder_that_cannot_take_the_case_flag_or_be_written_is_refused() {
        assert_eq!(verdict(&Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)), false), Some("folder_not_writable"));
        assert_eq!(verdict(&Ok(()), false), Some("folder_no_case"));
        assert_eq!(verdict(&Ok(()), true), None);
    }

    /// Sync apps that use Windows' cloud files (OneDrive, iCloud, Google Drive's mirror, and others)
    /// list their folders under SyncRootManager: `<provider>\UserSyncRoots`, one value per user.
    /// Read here from a test key in HKCU with the same layout.
    #[test]
    fn sync_roots_are_read_from_the_registry() {
        let key = format!(r"Software\KonakTest-syncroots-{}", std::process::id());
        let reg = |args: &[&str]| assert!(std::process::Command::new("reg").args(args).output().unwrap().status.success(), "{args:?}");
        let full = format!(r"HKCU\{key}\SyncRootManager");
        reg(&["add", &format!(r"{full}\GoogleDrive!S-1-5-21-1!Mirror\UserSyncRoots"), "/v", "S-1-5-21-1", "/d", r"D:\My Drive", "/f"]);
        reg(&["add", &format!(r"{full}\GoogleDrive!S-1-5-21-1!Mirror\UserSyncRoots"), "/v", "count", "/t", "REG_DWORD", "/d", "1", "/f"]);
        reg(&["add", &format!(r"{full}\Other!S-1-5-21-1!x"), "/v", "DisplayName", "/d", "no roots here", "/f"]);
        let got = registry_sync_roots(windows_sys::Win32::System::Registry::HKEY_CURRENT_USER, &format!(r"{key}\SyncRootManager"));
        let missing = registry_sync_roots(windows_sys::Win32::System::Registry::HKEY_CURRENT_USER, &format!(r"{key}\None"));
        reg(&["delete", &format!(r"HKCU\{key}"), "/f"]);
        assert_eq!(got, [PathBuf::from(r"D:\My Drive")]);
        assert!(missing.is_empty());
        assert!(in_sync_root(r"D:\My Drive\Konak\Cloud", &got));
    }

    /// Only a regular file at some depth counts: empty sub-folders are no files to warn about.
    #[test]
    fn a_folder_with_only_empty_sub_folders_holds_no_files() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("fc-empty-subs");
        let base = temp("empty-subs");
        std::fs::create_dir_all(base.join("a").join("b")).unwrap();
        std::fs::create_dir(base.join("c")).unwrap();
        let subs = run(&paths, &base);
        std::fs::write(base.join("a").join("b").join("notes.txt"), "x").unwrap();
        let deep = run(&paths, &base);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((subs.exists, subs.holds_files), (true, false));
        assert!(deep.holds_files, "a file deep inside counts");
    }

    /// A newer size walk ends an older one: the older one gives up (None) instead of reading on.
    #[test]
    fn a_newer_size_walk_stops_an_older_one() {
        let base = temp("size-gen");
        std::fs::create_dir(base.join("sub")).unwrap();
        std::fs::write(base.join("sub").join("notes.txt"), "abc").unwrap();
        std::fs::write(base.join("more.txt"), "de").unwrap();
        let walks = std::sync::atomic::AtomicU64::new(0);
        let current = size_walk(&base, &walks, &|| ());
        let newer_started = size_walk(&base, &walks, &|| {
            walks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!((current, newer_started), (Some(5), None));
    }
}
