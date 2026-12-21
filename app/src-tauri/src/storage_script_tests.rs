//! storage.sh under Git for Windows' bash on a temp folder (no distro), with fakes of the btrfs,
//! mount, loop and systemd tools. The fakes keep their state in `<base>/fake`: `mounted` once the
//! mount unit is started (the image is then attached to /dev/loop7), `subvols` one subvolume path
//! per line; every call is logged to `<base>/fake.log`. `FAKE_NO_MOUNT=1` makes the mount unit fail,
//! `FAKE_SOURCE` names another device mounted there. Git's bash cannot make symlinks, so
//! app-delete's symlink rule is not exercised here.

use super::*;
use crate::restore::script_tests::{git_bash, install_fakes, run, slash, temp};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A `find` whose `-inum 256` walk (subvol.sh) names the subvolumes listed in `$FAKE_STATE/subvols`
/// right inside the folder it is given, whatever they are (a test lists a link there to check the
/// script's own guards); every other find is the real one.
pub(crate) const FAKE_FIND: &str = r#"case " $* " in *" -inum 256 "*) ;; *) exec /usr/bin/find "$@" ;; esac
d=$1
while IFS= read -r q; do
  [[ "$q" == "$d"/* ]] || continue
  mid=0
  while IFS= read -r o; do if [[ "$o" == "$d"/* && "$q" == "$o"/* ]]; then mid=1; fi; done < "$FAKE_STATE/subvols"
  if [ $mid = 0 ]; then printf '%s\0' "$q"; fi
done < "$FAKE_STATE/subvols"
"#;

const FAKES: &[(&str, &str)] = &[
    ("modprobe", "echo \"modprobe $*\" >> \"$FAKE_LOG\"\n"),
    // FAKE_LOCK_BUSY: a lock asked for without waiting (`-n`) is held by another step.
    ("flock", "[ \"$1\" = -n ] && [ -n \"${FAKE_LOCK_BUSY:-}\" ] && exit 1\nexit 0\n"),
    ("truncate", "echo \"truncate $*\" >> \"$FAKE_LOG\"\n: > \"${@: -1}\"\n"),
    ("mkfs.btrfs", "echo \"mkfs.btrfs $*\" >> \"$FAKE_LOG\"\n[ -f \"${@: -1}\" ]\n"),
    // `start` fails for the units named in FAKE_FAIL_UNITS (a missing Windows folder); `is-active`
    // succeeds only for the units named in FAKE_ACTIVE.
    (
        "systemctl",
        r#"echo "systemctl $*" >> "$FAKE_LOG"
case "$1" in
  enable) [ "$*" != 'enable --now var-lib-konak-apps.mount' ] || [ -n "${FAKE_NO_MOUNT:-}" ] || : > "$FAKE_STATE/mounted" ;;
  start) for u in "${@:2}"; do case " ${FAKE_FAIL_UNITS:-} " in *" $u "*) exit 1 ;; esac; done ;;
  is-active) case " ${FAKE_ACTIVE:-} " in *" ${@: -1} "*) exit 0 ;; *) exit 3 ;; esac ;;
  is-enabled) [ -z "${FAKE_BOOT_DISABLED:-}" ] || exit 1 ;;
  disable) for u in "${@:2}"; do case " ${FAKE_FAIL_STOP:-} " in *" $u "*) exit 1 ;; esac; done; [ "$*" != 'disable --now var-lib-konak-apps.mount' ] || rm -f "$FAKE_STATE/mounted" ;;
esac
exit 0
"#,
    ),
    // `ps -q` prints FAKE_RUNNING (the app's running containers); `ps` otherwise prints `<fake>/ps`:
    // one "<container> <compose project>" line per container.
    (
        "podman",
        "echo \"podman $*\" >> \"$FAKE_LOG\"\nif [ \"$1\" = ps ]; then case \" $* \" in *\" -q \"*|*\" -aq \"*) [ -z \"${FAKE_PS_FAIL:-}\" ] || exit 1; printf '%s' \"${FAKE_RUNNING:-}\" ;; *) cat \"$FAKE_STATE/ps\" 2>/dev/null ;; esac; fi\nif [ \"$1\" = inspect ]; then cat \"$FAKE_STATE/inspect\" 2>/dev/null; fi\nexit 0\n",
    ),
    // FAKE_RO: the store is mounted read-only (btrfs after a write error).
    ("findmnt", "[ -f \"$FAKE_STATE/mounted\" ] || exit 1\ncase \"$*\" in\n  *FSTYPE*) echo btrfs ;;\n  *SOURCE*) echo \"${FAKE_SOURCE:-/dev/loop7}\" ;;\n  *OPTIONS*) if [ -n \"${FAKE_RO:-}\" ]; then echo ro,noatime,discard=async; else echo rw,noatime,discard=async; fi ;;\nesac\n"),
    // FAKE_LOOPS_AFTER: more loop devices printed after the store's, many lines (a reader that
    // quits at the first match would cut losetup off with SIGPIPE).
    ("losetup", "[ -f \"$FAKE_STATE/mounted\" ] && echo /dev/loop7\n[ -z \"${FAKE_LOOPS_AFTER:-}\" ] || for i in $(seq 1 \"$FAKE_LOOPS_AFTER\"); do echo /dev/loop$((i + 100)); done\nexit 0\n"),
    (
        "btrfs",
        "echo \"btrfs $*\" >> \"$FAKE_LOG\"\ncase \"$1 $2\" in\n  'subvolume create') mkdir \"$3\" && echo \"$3\" >> \"$FAKE_STATE/subvols\" ;;\n  'subvolume show') grep -qxF \"$3\" \"$FAKE_STATE/subvols\" 2>/dev/null ;;\n  'subvolume snapshot') src=\"${@: -2:1}\"; dst=\"${@: -1}\"; [ -d \"$src\" ] && [ ! -e \"$dst\" ] && cp -r \"$src\" \"$dst\" && echo \"$dst\" >> \"$FAKE_STATE/subvols\" ;;\n  'subvolume delete') [ -z \"${FAKE_DELETE_FAIL:-}\" ] || { echo \"ERROR: Could not destroy subvolume: Device or resource busy\" >&2; exit 1; }; while IFS= read -r q; do [[ \"$q\" != \"$3\"/* ]] || { echo \"ERROR: Could not destroy subvolume: Directory not empty\" >&2; exit 1; }; done < \"$FAKE_STATE/subvols\"; rm -rf \"$3\"; grep -vxF \"$3\" \"$FAKE_STATE/subvols\" > \"$FAKE_STATE/s.tmp\"; mv \"$FAKE_STATE/s.tmp\" \"$FAKE_STATE/subvols\" ;;\n  *) exit 1 ;;\nesac\n",
    ),
    // `find <dir> ... -inum 256`: the subvolumes right inside <dir> (a subvolume's top folder is
    // inode 256 and -xdev stops there), NUL-ended; any other find is the real one.
    ("find", FAKE_FIND),
    // `mountpoint -q <dir>` succeeds only for the folders named in FAKE_MOUNTED.
    ("mountpoint", "case \" ${FAKE_MOUNTED:-} \" in *\" ${@: -1} \"*) exit 0 ;; *) exit 1 ;; esac\n"),
    // Logs, then moves for real; a moved subvolume is renamed in the fake's list too.
    ("mv", "echo \"mv $*\" >> \"$FAKE_LOG\"\n/usr/bin/mv \"$@\" || exit $?\nsrc=\"${@: -2:1}\"; dst=\"${@: -1}\"\nif grep -qxF \"$src\" \"$FAKE_STATE/subvols\" 2>/dev/null; then { grep -vxF \"$src\" \"$FAKE_STATE/subvols\"; echo \"$dst\"; } > \"$FAKE_STATE/s.tmp\"; /usr/bin/mv \"$FAKE_STATE/s.tmp\" \"$FAKE_STATE/subvols\"; fi\n"),
    // `nft -a list ...` prints `<fake>/nft` (fails without it); every call is logged.
    ("nft", "echo \"nft $*\" >> \"$FAKE_LOG\"\nif [ \"$1\" = -a ]; then cat \"$FAKE_STATE/nft\" 2>/dev/null || exit 1; fi\nexit 0\n"),
    // Runs the command after `--`, as nsenter does once it entered the namespace.
    ("nsenter", "echo \"nsenter $*\" >> \"$FAKE_LOG\"\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n"),
];

/// A temp folder and the environment for storage.sh in it: its root, `/etc`, and the fakes first
/// on PATH, checked before the test runs anything (a real `truncate -s 1T` would make a 1 TB file).
fn setup(bash: &Path, tag: &str) -> (PathBuf, Vec<(&'static str, String)>) {
    let base = temp(tag);
    let shim = base.join("shim");
    std::fs::create_dir_all(&shim).unwrap();
    for (name, body) in FAKES {
        std::fs::write(shim.join(name), format!("#!/bin/bash\n{body}")).unwrap();
    }
    std::fs::create_dir_all(base.join("fake")).unwrap();
    // Git's bash.exe puts /usr/bin before the inherited PATH; every bash (also the re-entered one)
    // puts the fakes first itself.
    let first = base.join("path-first.sh");
    std::fs::write(&first, format!("PATH=\"$(cygpath -u '{}'):$PATH\"\n", slash(&shim))).unwrap();
    let path = format!("{};{}", shim.display(), std::env::var("PATH").unwrap_or_default());
    let env = vec![
        ("BASH_ENV", slash(&first)),
        ("KONAK_ROOT", slash(&base.join("root"))),
        ("KONAK_ETC", slash(&base.join("etc"))),
        ("FAKE_LOG", slash(&base.join("fake.log"))),
        ("FAKE_STATE", slash(&base.join("fake"))),
        ("KONAK_RUN_DIR", slash(&base)),
        ("PATH", path),
    ];
    let names: Vec<&str> = FAKES.iter().map(|(n, _)| *n).collect();
    let (code, found) = run(bash, &base, "for c in \"$@\"; do type -P \"$c\"; done\n", &names, &env, &[]);
    let resolved: Vec<&str> = found.lines().collect();
    assert_eq!(code, 0, "{found}");
    assert_eq!(resolved.len(), names.len(), "{found}");
    for (line, name) in resolved.iter().zip(&names) {
        assert!(line.ends_with(&format!("/shim/{name}")), "{name} resolves to {line}, not the fake");
    }
    (base, env)
}

fn log(base: &Path) -> String {
    std::fs::read_to_string(base.join("fake.log")).unwrap_or_default()
}

fn count(log: &str, prefix: &str) -> usize {
    log.lines().filter(|l| l.starts_with(prefix)).count()
}

fn unit(base: &Path) -> PathBuf {
    base.join("etc").join("systemd").join("system").join("var-lib-konak-apps.mount")
}

/// The distro restarted and the store is not mounted (yet): the fakes forget the mount.
fn unmount(base: &Path) {
    std::fs::remove_file(base.join("fake").join("mounted")).unwrap();
}

#[test]
fn ensure_creates_store_once() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env) = setup(&bash, "storage-create");
    let root = slash(&base.join("root"));
    let (code, text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let log = log(&base);
    let unit_text = std::fs::read_to_string(unit(&base)).unwrap_or_default();
    let modules = std::fs::read_to_string(base.join("etc").join("modules-load.d").join("konak-btrfs.conf")).unwrap_or_default();
    let img = base.join("root").join("state.img").is_file();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert_eq!(modules, "btrfs\n");
    assert!(log.contains("modprobe btrfs"), "{log}");
    assert!(img, "the store's file is in place");
    assert_eq!(count(&log, "truncate -s 1T "), 1, "{log}");
    assert_eq!(count(&log, "mkfs.btrfs "), 1, "{log}");
    for line in [
        "Before=konak-boot.service podman.service",
        &format!("What={root}/state.img"),
        &format!("Where={root}/apps"),
        "Type=btrfs",
        "Options=loop,noatime,nosuid,nodev,discard=async",
        "WantedBy=multi-user.target",
    ] {
        assert!(unit_text.lines().any(|l| l == line), "{line} in\n{unit_text}");
    }
    assert!(log.contains("systemctl daemon-reload") && log.contains("systemctl enable --now var-lib-konak-apps.mount"), "{log}");
    // Outside tests the store lives at Konak's real paths.
    assert!(STORAGE_SH.contains("root=${KONAK_ROOT:-/var/lib/konak}") && STORAGE_SH.contains("etc=${KONAK_ETC:-/etc}"));
    // Containers never start on the bare mountpoint.
    assert!(ENGINE_SH.lines().any(|l| l == "RequiresMountsFor=/var/lib/konak/apps"));
}

#[test]
fn ensure_is_idempotent() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env) = setup(&bash, "storage-again");
    let (code1, text1) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let unit1 = std::fs::read_to_string(unit(&base)).unwrap_or_default();
    let (code2, text2) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let unit2 = std::fs::read_to_string(unit(&base)).unwrap_or_default();
    // After a restart the store mounts again from the same image.
    unmount(&base);
    let (code3, text3) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let log = log(&base);
    let img = base.join("root").join("state.img").is_file();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!((code1, code2, code3), (0, 0, 0), "{text1}\n{text2}\n{text3}");
    assert!(img);
    assert_eq!(count(&log, "truncate "), 1, "the file is made once: {log}");
    assert_eq!(count(&log, "mkfs.btrfs "), 1, "formatted once: {log}");
    assert!(!unit1.is_empty() && unit1 == unit2);
}

#[test]
fn ensure_replaces_a_leftover_partial_image() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env) = setup(&bash, "storage-partial");
    std::fs::create_dir_all(base.join("root")).unwrap();
    std::fs::write(base.join("root").join("state.img.new"), "cut short").unwrap();
    let (code, text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let log = log(&base);
    let (img, partial) = (base.join("root").join("state.img").is_file(), base.join("root").join("state.img.new").exists());
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert!(img && !partial);
    assert_eq!(count(&log, "mkfs.btrfs "), 1, "{log}");
}

#[test]
fn ensure_refuses_legacy_layout() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env) = setup(&bash, "storage-legacy");
    // An empty apps folder (left by an earlier step) is not a legacy layout.
    std::fs::create_dir_all(base.join("root").join("apps")).unwrap();
    let (empty_code, empty_text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    // App folders and no store image: an older Konak's distro.
    let (base2, env2) = setup(&bash, "storage-legacy2");
    let app = base2.join("root").join("apps").join("forgejo");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join("compose.yml"), "services: {}").unwrap();
    let (code, text) = run(&bash, &base2, STORAGE_SH, &["ensure"], &env2, &[]);
    let log2 = log(&base2);
    let img2 = base2.join("root").join("state.img").exists();
    let kept = app.join("compose.yml").is_file();
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&base2);
    assert_eq!(empty_code, 0, "{empty_text}");
    assert_eq!(code, 3, "{text}");
    assert!(text.contains("legacy layout"), "{text}");
    assert!(kept, "nothing of the old layout is touched");
    assert!(!img2 && !log2.contains("mkfs.btrfs") && !log2.contains("enable"), "{log2}");
}

/// The image exists but is not mounted, and something wrote files in its place: not an old
/// layout, and the store is not mounted over them.
#[test]
fn ensure_reports_stray_files_under_an_unmounted_store() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-stray");
    let (code, text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    assert_eq!(code, 0, "{text}");
    unmount(&base);
    let stray = base.join("root").join("apps").join("forgejo");
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::write(stray.join("compose.yml"), "services: {}").unwrap();
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let (code, text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let second = log(&base);
    // Another btrfs mounted there (not Konak's image) is not the store either.
    std::fs::write(base.join("fake").join("mounted"), "").unwrap();
    env.push(("FAKE_SOURCE", "/dev/loop9".to_string()));
    let (other, other_text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let kept = stray.join("compose.yml").is_file();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 4, "{text}");
    assert!(text.contains("stray files") && !text.contains("legacy layout"), "{text}");
    assert!(!second.contains("mkfs.btrfs") && !second.contains("enable"), "{second}");
    assert_eq!(other, 4, "{other_text}");
    assert!(kept);
}

#[test]
fn ensure_fails_when_the_image_does_not_mount() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-nomount");
    let (code, text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    assert_eq!(code, 0, "{text}");
    unmount(&base);
    env.push(("FAKE_NO_MOUNT", "1".to_string()));
    let (code, text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("did not mount") && !text.contains("legacy layout") && !text.contains("stray files"), "{text}");
    assert_eq!(count(&log, "mkfs.btrfs "), 1, "the existing image is never formatted again: {log}");
}

#[test]
fn app_create_and_delete() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env) = setup(&bash, "storage-apps");
    let root = base.join("root");
    let apps = slash(&root.join("apps"));
    // Before the store is mounted, no app folder is made (it would be a plain folder).
    let (early, early_text) = run(&bash, &base, STORAGE_SH, &["app-create", "forgejo"], &env, &[]);
    let early_dir = root.join("apps").join("forgejo").exists();
    let (code, text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    assert_eq!(code, 0, "{text}");
    let (c1, t1) = run(&bash, &base, STORAGE_SH, &["app-create", "forgejo"], &env, &[]);
    let (c2, t2) = run(&bash, &base, STORAGE_SH, &["app-create", "forgejo"], &env, &[]);
    // A failed install deletes the subvolume only when it made it: app-create says which.
    let answers = (t1.trim().to_string(), t2.trim().to_string());
    let (c3, t3) = run(&bash, &base, STORAGE_SH, &["app-create", "immich"], &env, &[]);
    let created = root.join("apps").join("forgejo").is_dir() && root.join("cache").join("forgejo").is_dir();
    // A snapshot of forgejo, as a later update would take it.
    std::fs::create_dir_all(root.join("apps").join("forgejo@pre")).unwrap();
    std::fs::create_dir_all(root.join("apps").join("forgejo@update-5")).unwrap();
    std::fs::create_dir_all(root.join("apps").join("forgejo@backup-6")).unwrap();
    std::fs::create_dir_all(root.join("apps").join("forgejo.revert-new")).unwrap();
    let subvols = base.join("fake").join("subvols");
    let mut list = std::fs::read_to_string(&subvols).unwrap();
    list.push_str(&format!("{apps}/forgejo@pre\n{apps}/forgejo@update-5\n{apps}/forgejo@backup-6\n{apps}/forgejo.revert-new\n"));
    // The copies a restore set aside and never committed: the old subvolume and its volumes folder.
    std::fs::create_dir_all(root.join("apps").join("forgejo.before-restore")).unwrap();
    list.push_str(&format!("{apps}/forgejo.before-restore\n"));
    std::fs::create_dir_all(root.join("apps").join("forgejo.before-restore-volumes").join("db")).unwrap();
    std::fs::write(root.join("apps").join("forgejo.before-restore-volumes").join("db").join("data"), "x").unwrap();
    // A restore cut short while it set the volumes aside leaves the half-made folder.
    std::fs::create_dir_all(root.join("apps").join("forgejo.before-restore-volumes.new")).unwrap();
    std::fs::write(root.join("apps").join("forgejo.before-restore-volumes.new").join(".volumes"), "db\n").unwrap();
    std::fs::write(&subvols, list).unwrap();
    let (d, dt) = run(&bash, &base, STORAGE_SH, &["app-delete", "forgejo"], &env, &[]);
    let left = std::fs::read_dir(root.join("apps")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect::<Vec<_>>();
    let cache_gone = !root.join("cache").join("forgejo").exists() && root.join("cache").join("immich").is_dir();
    let (bad, bad_text) = run(&bash, &base, STORAGE_SH, &["app-create", "../etc"], &env, &[]);
    let (bad_del, _) = run(&bash, &base, STORAGE_SH, &["app-delete", "a/b"], &env, &[]);
    // While the store is not mounted, nothing is deleted.
    unmount(&base);
    let (unmounted_del, unmounted_text) = run(&bash, &base, STORAGE_SH, &["app-delete", "immich"], &env, &[]);
    let immich_kept = root.join("apps").join("immich").is_dir() && root.join("cache").join("immich").is_dir();
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    // The store not mounted (the distro restarted and its mount failed) is a code, not raw text.
    assert_eq!(early, 5, "{early_text}");
    assert!(early_text.contains("storage_not_ready: "), "{early_text}");
    assert!(!early_dir);
    assert_eq!((c1, c2, c3), (0, 0, 0), "{t1}\n{t2}\n{t3}");
    assert!(created);
    assert_eq!(answers, ("created".to_string(), "existed".to_string()));
    assert_eq!(count(&log, &format!("btrfs subvolume create {apps}/forgejo")), 1, "the second create is a no-op: {log}");
    assert_eq!(d, 0, "{dt}");
    assert!(log.contains(&format!("btrfs subvolume delete {apps}/forgejo\n")) && log.contains(&format!("btrfs subvolume delete {apps}/forgejo@pre\n")), "{log}");
    assert!(log.contains(&format!("btrfs subvolume delete {apps}/forgejo.before-restore\n")), "{log}");
    assert!(log.contains(&format!("btrfs subvolume delete {apps}/forgejo@update-5\n")) && log.contains(&format!("btrfs subvolume delete {apps}/forgejo@backup-6\n")) && log.contains(&format!("btrfs subvolume delete {apps}/forgejo.revert-new\n")), "{log}");
    assert_eq!(left, ["immich"], "the other app is untouched");
    assert!(cache_gone);
    assert_eq!((bad, bad_del), (2, 2), "{bad_text}");
    assert_eq!(unmounted_del, 5, "{unmounted_text}");
    assert!(unmounted_text.contains("storage_not_ready: "), "{unmounted_text}");
    assert!(immich_kept);
    assert_eq!(count(&log, &format!("btrfs subvolume delete {apps}/immich")), 0, "{log}");
}

/// The store is told by its loop device among many: losetup's whole output is read before the
/// match, so a long list never fails the check (SIGPIPE under pipefail).
#[test]
fn is_store_reads_all_of_losetup() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-many-loops");
    let (code, text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    env.push(("FAKE_LOOPS_AFTER", "20000".to_string()));
    let (created, created_text) = run(&bash, &base, STORAGE_SH, &["app-create", "forgejo"], &env, &[]);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert_eq!(created, 0, "{created_text}");
}

/// A `wsl -d` session has its own mount namespace, where the mounts systemd makes later (the store,
/// an app's folders) are not seen, so every distro script re-enters PID 1's first
/// (`shell::PID1_NS_SH`, put before each by `distro_script`, `distro_read` and `DistroWriter`): run
/// from a file, fed through stdin (the rest of the script is not lost), or run with `bash -c`, once.
#[test]
fn runs_in_pid1_mount_namespace() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-ns");
    // Two different namespaces: `self` and PID 1 point at different files; PID 1 is systemd.
    let proc_dir = base.join("proc");
    for p in ["self", "1"] {
        std::fs::create_dir_all(proc_dir.join(p).join("ns")).unwrap();
        std::fs::write(proc_dir.join(p).join("ns").join("mnt"), p).unwrap();
    }
    std::fs::write(proc_dir.join("1").join("comm"), "systemd\n").unwrap();
    env.push(("KONAK_PROC", slash(&proc_dir)));
    let script = format!("{}{STORAGE_SH}", crate::shell::PID1_NS_SH);
    let (code, text) = run(&bash, &base, &script, &["ensure"], &env, &[]);
    let from_file = log(&base);
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let mut cmd = Command::new(&bash);
    cmd.args(["-s", "--", "app-create", "forgejo"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in &env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    // bash may exit before reading the end of the script; a closed pipe is not a failure here.
    let _ = child.stdin.take().unwrap().write_all(script.replace("\r\n", "\n").as_bytes());
    let out = child.wait_with_output().unwrap();
    let from_stdin = log(&base);
    let created = base.join("root").join("apps").join("forgejo").is_dir();
    // `bash -c` (DistroWriter): the same string again, with its arguments; stdin stays the data.
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let work = b64("read -r data; echo \"work $* $data\" >> \"$FAKE_LOG\"\n");
    let mut cmd = Command::new(&bash);
    cmd.args(["-c", &crate::shell::writer_command(), "konak", &work, "one", "two"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in &env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"payload\n").unwrap();
    let writer_out = child.wait_with_output().unwrap();
    let from_c = log(&base);
    // PID 1 is not systemd yet (the first setup steps): nothing is re-entered.
    std::fs::write(proc_dir.join("1").join("comm"), "init\n").unwrap();
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let (early, early_text) = run(&bash, &base, &script, &["app-create", "immich"], &env, &[]);
    let before_systemd = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert!(writer_out.status.success(), "{}", String::from_utf8_lossy(&writer_out.stderr));
    assert_eq!(count(&from_c, "nsenter --target 1 --mount -- bash -c "), 1, "{from_c}");
    assert!(from_c.lines().any(|l| l == "work one two payload"), "{from_c}");
    assert_eq!(early, 0, "{early_text}");
    assert!(!before_systemd.contains("nsenter"), "{before_systemd}");
    assert_eq!(code, 0, "{text}");
    assert_eq!(count(&from_file, "nsenter --target 1 --mount -- bash "), 1, "{from_file}");
    assert!(from_file.contains("mkfs.btrfs"), "the work ran after the re-entry: {from_file}");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(count(&from_stdin, "nsenter --target 1 --mount -- bash -s -- app-create forgejo"), 1, "{from_stdin}");
    assert!(created && from_stdin.contains("btrfs subvolume create"), "{from_stdin}");
}

/// Retry on the panel's storage notice: the store is mounted even over stray files (they are only
/// hidden, nothing is deleted), and their names are printed for Konak's log.
#[test]
fn ensure_retry_mounts_over_stray_files() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env) = setup(&bash, "storage-retry");
    let (code, text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    assert_eq!(code, 0, "{text}");
    unmount(&base);
    let apps = base.join("root").join("apps");
    std::fs::create_dir_all(apps.join("forgejo")).unwrap();
    std::fs::write(apps.join("stray.txt"), "x").unwrap();
    let (code, text) = run(&bash, &base, STORAGE_SH, &["ensure", "--retry"], &env, &[]);
    let log = log(&base);
    let mounted = base.join("fake").join("mounted").is_file();
    let kept = apps.join("stray.txt").is_file() && apps.join("forgejo").is_dir();
    // Retry never turns a legacy layout (no store image) into a new store.
    let (base2, env2) = setup(&bash, "storage-retry-legacy");
    std::fs::create_dir_all(base2.join("root").join("apps").join("forgejo")).unwrap();
    let (legacy, legacy_text) = run(&bash, &base2, STORAGE_SH, &["ensure", "--retry"], &env2, &[]);
    let legacy_img = base2.join("root").join("state.img").exists();
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&base2);
    assert_eq!(code, 0, "{text}");
    assert!(mounted && kept);
    assert!(text.contains("stray files hidden under the state store: forgejo stray.txt"), "{text}");
    assert_eq!(count(&log, "mkfs.btrfs "), 1, "the existing image is never formatted again: {log}");
    assert_eq!(legacy, 3, "{legacy_text}");
    assert!(!legacy_img);
}

fn b64(s: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(s)
}

fn mount_unit(base: &Path, name: &str) -> String {
    std::fs::read_to_string(base.join("etc").join("systemd").join("system").join(name)).unwrap_or_default()
}

fn has_line(text: &str, line: &str) -> bool {
    text.lines().any(|l| l == line)
}

/// One oneshot unit per content or library entry: drvfs with the declared owner as uid and gid,
/// metadata, the umask the mode leaves, `ro` for a read-only library; enabled for boot, not started.
#[test]
fn mount_units_written_with_owner_mode_ro() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env) = setup(&bash, "storage-units");
    // Backslashes, `%` and `$` are escaped for systemd; a quote-free path needs nothing else.
    let spec = b64("FILES\t33\t0770\trw\tD:\\Konak Data\\100%\\$HOME\\it's\n\nMEDIA\t1000\t0755\tro\tC:\\Users\\u\\Konak\\Media\n");
    let (code, text) = run(&bash, &base, STORAGE_SH, &["mounts-write", "nextcloud", &spec], &env, &[]);
    let files = mount_unit(&base, "konak-mount-nextcloud-files.service");
    let media = mount_unit(&base, "konak-mount-nextcloud-media.service");
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    for line in [
        "Before=konak-boot.service",
        "Type=oneshot",
        "RemainAfterExit=yes",
        "ExecStartPre=/bin/mkdir -p /mnt/konak/nextcloud/files",
        r#"ExecStart=/bin/mount -t drvfs "D:\\Konak Data\\100%%\\$$HOME\\it's" /mnt/konak/nextcloud/files -o uid=33,gid=33,metadata,case=dir,nosuid,nodev,noexec,umask=007"#,
        "ExecStop=/bin/umount /mnt/konak/nextcloud/files",
        "WantedBy=multi-user.target",
        r"# Windows folder: D:\Konak Data\100%\$HOME\it's",
    ] {
        assert!(has_line(&files, line), "{line} in\n{files}");
    }
    assert!(has_line(&media, r#"ExecStart=/bin/mount -t drvfs "C:\\Users\\u\\Konak\\Media" /mnt/konak/nextcloud/media -o uid=1000,gid=1000,metadata,case=dir,nosuid,nodev,noexec,umask=022,ro"#), "{media}");
    assert!(log.contains("systemctl daemon-reload\n"), "{log}");
    assert!(log.contains("systemctl enable konak-mount-nextcloud-files.service konak-mount-nextcloud-media.service\n"), "{log}");
    assert!(!log.contains("systemctl start"), "written only: {log}");
}

/// Nothing but a validated spec reaches a unit file: a bad id, name, owner, mode, access or Windows
/// path (relative, a share, a quote, a control character, a tab that adds a field) writes nothing.
#[test]
fn mount_specs_are_validated() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env) = setup(&bash, "storage-units-bad");
    let good = "FILES\t33\t0770\trw\tC:\\Data";
    let mut bad: Vec<(&str, String)> = vec![("../x", b64(good)), ("Nextcloud", b64(good))];
    for line in [
        "files\t33\t0770\trw\tC:\\Data",
        "FILES\t-1\t0770\trw\tC:\\Data",
        "FILES\t33\t0870\trw\tC:\\Data",
        "FILES\t33\t770\trw\tC:\\Data",
        "FILES\t33\t0770\trx\tC:\\Data",
        "FILES\t33\t0770\trw\tData",
        "FILES\t33\t0770\trw\t\\\\server\\share",
        "FILES\t33\t0770\trw\tC:\\a\"b",
        "FILES\t33\t0770\trw\tC:\\a\u{1}b",
        "FILES\t33\t0770\trw\tC:\\a\tb",
        "FILES\t33\t0770\trw\tC:\\a\rb",
        "FILES\t33\t0770\trw\tC:\\a\\..\\b",
        "FILES\t33\t0770\trw\tC:\\a\\..",
        "FILES\t33\t0770\trw\tC:\\.\\b",
        "FILES\t33\t0770\trw\tC:\\a/b",
        "FILES\t33\t0770\trw",
    ] {
        bad.push(("nextcloud", b64(&format!("{good}\n{line}\n"))));
    }
    let mut results = vec![];
    for (id, spec) in &bad {
        results.push(run(&bash, &base, STORAGE_SH, &["mounts-write", id, spec], &env, &[]));
    }
    let units = std::fs::read_dir(base.join("etc").join("systemd").join("system")).map(|d| d.count()).unwrap_or(0);
    let _ = std::fs::remove_dir_all(&base);
    for ((id, _), (code, text)) in bad.iter().zip(&results) {
        assert_eq!(*code, 2, "{id}: {text}");
    }
    assert_eq!(units, 0, "no unit written");
}

/// The same Windows folder for two apps, each with its own owner: two units, two mount points.
/// Writing one app's units never touches another's, also when one id is a prefix of the other.
#[test]
fn same_folder_two_owners() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env) = setup(&bash, "storage-two-owners");
    let (c1, t1) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app-two", &b64("FILES\t999\t0770\trw\tC:\\Shared\n")], &env, &[]);
    let (c2, t2) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &b64("FILES\t33\t0770\trw\tC:\\Shared\n")], &env, &[]);
    let one = mount_unit(&base, "konak-mount-app-files.service");
    let two = mount_unit(&base, "konak-mount-app-two-files.service");
    // An update drops an entry: its unit goes, the other app's stays.
    let (c3, t3) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", "-"], &env, &[]);
    let one_after = base.join("etc").join("systemd").join("system").join("konak-mount-app-files.service").exists();
    let two_after = mount_unit(&base, "konak-mount-app-two-files.service");
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!((c1, c2, c3), (0, 0, 0), "{t1}\n{t2}\n{t3}");
    assert!(has_line(&one, r#"ExecStart=/bin/mount -t drvfs "C:\\Shared" /mnt/konak/app/files -o uid=33,gid=33,metadata,case=dir,nosuid,nodev,noexec,umask=007"#), "{one}");
    assert!(has_line(&two, r#"ExecStart=/bin/mount -t drvfs "C:\\Shared" /mnt/konak/app-two/files -o uid=999,gid=999,metadata,case=dir,nosuid,nodev,noexec,umask=007"#), "{two}");
    assert!(!one_after);
    assert_eq!(two_after, two);
    assert!(log.contains("systemctl disable --now konak-mount-app-files.service\n"), "{log}");
    assert!(!log.contains("disable --now konak-mount-app-two-files.service"), "{log}");
}

/// A oneshot mount unit stays active after its folder was unmounted underneath it (a drvfs mount
/// that went away): mounts-start finds the folder not mounted and restarts that unit, and leaves
/// one whose folder is mounted alone.
#[test]
fn mounts_start_restarts_an_active_unit_whose_folder_is_not_mounted() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-stale");
    let spec = b64("FILES\t33\t0770\trw\tE:\\Files\nMEDIA\t0\t0777\tro\tC:\\Media\n");
    assert_eq!(run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &spec], &env, &[]).0, 0);
    env.push(("FAKE_ACTIVE", "konak-mount-app-files.service konak-mount-app-media.service".to_string()));
    env.push(("FAKE_MOUNTED", "/mnt/konak/app/media".to_string()));
    let _ = std::fs::remove_file(base.join("fake.log"));
    let (code, text) = run(&bash, &base, STORAGE_SH, &["mounts-start", "app"], &env, &[]);
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert!(log.contains("systemctl restart konak-mount-app-files.service"), "{log}");
    assert!(!log.contains("systemctl restart konak-mount-app-media.service"), "{log}");
    assert!(text.contains("konak-mount-app-files.service was active, but /mnt/konak/app/files is not mounted; restarted"), "{text}");
}

/// A missing Windows folder fails its own unit: the app's install or start is refused with the
/// folder named, another app's mounts start, and konak-boot starts every app but that one.
#[test]
fn missing_folder_fails_only_that_app() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-missing");
    let (c1, t1) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &b64("FILES\t33\t0770\trw\tE:\\Gone\\files\n")], &env, &[]);
    let (c2, t2) = run(&bash, &base, STORAGE_SH, &["mounts-write", "other", &b64("MEDIA\t0\t0777\tro\tC:\\Media\n")], &env, &[]);
    assert_eq!((c1, c2), (0, 0), "{t1}\n{t2}");
    env.push(("FAKE_FAIL_UNITS", "konak-mount-app-files.service".to_string()));
    let (write_start, write_text) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &b64("FILES\t33\t0770\trw\tE:\\Gone\\files\n"), "start"], &env, &[]);
    let (start, start_text) = run(&bash, &base, STORAGE_SH, &["mounts-start", "app"], &env, &[]);
    let (other, other_text) = run(&bash, &base, STORAGE_SH, &["mounts-start", "other"], &env, &[]);
    // At boot: app's unit failed, other's is active; a container outside any app has no units.
    env.push(("FAKE_ACTIVE", "konak-mount-other-media.service".to_string()));
    std::fs::write(base.join("fake").join("ps"), "c1 app\nc2 other\nc3 \nc4 app\n").unwrap();
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let (boot, boot_text) = run(&bash, &base, BOOT_SH, &[], &env, &[]);
    let log = log(&base);
    let skipped = base.join("root").join("boot-skipped");
    let reason = std::fs::read_to_string(skipped.join("app")).unwrap_or_default();
    let others_skipped = skipped.join("other").exists();
    // The folder is back: the app's mounts start, and its skip reason goes.
    env.retain(|(k, _)| *k != "FAKE_FAIL_UNITS");
    let (back, back_text) = run(&bash, &base, STORAGE_SH, &["mounts-start", "app"], &env, &[]);
    let reason_left = skipped.join("app").exists();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(reason.trim_end(), r"storage_folder_missing: E:\Gone\files");
    assert!(!others_skipped);
    assert_eq!(back, 0, "{back_text}");
    assert!(!reason_left, "cleared once the mounts start");
    assert_eq!(write_start, 5, "{write_text}");
    assert!(write_text.contains(r"storage_folder_missing: E:\Gone\files"), "{write_text}");
    assert_eq!(start, 5, "{start_text}");
    assert!(start_text.contains(r"storage_folder_missing: E:\Gone\files"), "{start_text}");
    assert_eq!(other, 0, "{other_text}");
    assert_eq!(boot, 0, "{boot_text}");
    assert!(boot_text.contains("app not started: konak-mount-app-files.service is not active"), "{boot_text}");
    assert!(log.contains("podman ps -a --filter restart-policy=always --filter restart-policy=unless-stopped"), "{log}");
    let started: Vec<&str> = log.lines().filter(|l| l.starts_with("podman start")).collect();
    assert_eq!(started, ["podman start c2 c3"], "{log}");
    assert!(log.contains("podman network reload --all"), "{log}");
    // The unit runs the script; no blanket start of every container is left.
    assert!(has_line(ENGINE_SH, "ExecStart=/usr/local/lib/konak/boot.sh"), "{ENGINE_SH}");
    assert!(!ENGINE_SH.contains("podman start --all"));
}

/// Keep-data removal disables an app's units (stopped, kept on disk); delete-data removes them and
/// their empty mount points. Neither ever deletes inside a mount point, nor another app's units.
#[test]
fn mounts_disable_and_remove() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-mounts-rm");
    let mnt = base.join("mnt");
    env.push(("KONAK_MNT", slash(&mnt)));
    let spec = b64("FILES\t33\t0770\trw\tC:\\Files\nMEDIA\t0\t0777\tro\tC:\\Media\n");
    let (c1, t1) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &spec], &env, &[]);
    let (c2, t2) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app-two", &spec], &env, &[]);
    std::fs::create_dir_all(mnt.join("app").join("files")).unwrap();
    // Still mounted (umount failed): what is inside is the user's folder.
    std::fs::create_dir_all(mnt.join("app").join("media")).unwrap();
    std::fs::write(mnt.join("app").join("media").join("film.mkv"), "x").unwrap();
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let (d, dt) = run(&bash, &base, STORAGE_SH, &["mounts-disable", "app"], &env, &[]);
    let disabled_log = log(&base);
    let kept = !mount_unit(&base, "konak-mount-app-files.service").is_empty();
    let (r, rt) = run(&bash, &base, STORAGE_SH, &["mounts-remove", "app"], &env, &[]);
    let removed_log = log(&base);
    let gone = mount_unit(&base, "konak-mount-app-files.service").is_empty() && mount_unit(&base, "konak-mount-app-media.service").is_empty();
    let other = !mount_unit(&base, "konak-mount-app-two-files.service").is_empty();
    let (files_dir, film) = (mnt.join("app").join("files").exists(), mnt.join("app").join("media").join("film.mkv").is_file());
    let (bad, _) = run(&bash, &base, STORAGE_SH, &["mounts-remove", "../x"], &env, &[]);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!((c1, c2, d, r), (0, 0, 0, 0), "{t1}\n{t2}\n{dt}\n{rt}");
    assert!(disabled_log.contains("systemctl disable --now konak-mount-app-files.service konak-mount-app-media.service\n"), "{disabled_log}");
    assert!(kept, "keep-data leaves the units on disk");
    assert!(gone && other);
    assert!(removed_log.contains("systemctl daemon-reload"), "{removed_log}");
    assert!(!removed_log.contains("app-two"), "{removed_log}");
    assert!(!files_dir, "an empty mount point is removed");
    assert!(film, "never deletes inside a mount point");
    assert_eq!(bad, 2);
}

/// app-install.sh writes each storage variable's path into `.env`, makes the state and cache folders
/// (not the mount points) inside the app's subvolume and cache folder, refuses a path outside the
/// app's own places, and refuses to run when the app folder does not exist.
#[test]
fn install_writes_storage_paths_to_env() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let install_sh = crate::apps::INSTALL_SH;
    let base = temp("install-storage");
    let (apps, cache) = (base.join("apps"), base.join("cache"));
    let env = [("KONAK_APPS_DIR", slash(&apps)), ("KONAK_CACHE_DIR", slash(&cache)), install_fakes(&base)];
    let storage = "STATE_DIR\t/var/lib/konak/apps/nextcloud/state\nTHUMBS\t/var/lib/konak/cache/nextcloud/thumbs/x\nNC_FILES\t/mnt/konak/nextcloud/nc_files\n";
    let args = ["nextcloud", "17103", "/", &b64("services: {}"), &b64("KONAK_HOST=nc.local"), "-", &b64(storage), "-", "render"];
    // The app folder is the subvolume storage.sh app-create makes; the script never makes it.
    let (missing, missing_text) = run(&bash, &base, install_sh, &args, &env, &[]);
    let made_without = apps.join("nextcloud").exists() || cache.join("nextcloud").exists();
    std::fs::create_dir_all(apps.join("nextcloud")).unwrap();
    std::fs::create_dir_all(cache.join("nextcloud")).unwrap();
    let (code, text) = run(&bash, &base, install_sh, &args, &env, &[]);
    let dotenv = std::fs::read_to_string(apps.join("nextcloud").join(".env")).unwrap_or_default();
    let made = apps.join("nextcloud").join("state").is_dir() && cache.join("nextcloud").join("thumbs").join("x").is_dir();
    let mut refused = vec![];
    for line in [
        "X\t/var/lib/konak/apps/other/state",
        "X\t/var/lib/konak/apps/nextcloud/../other",
        "X\t/var/lib/konak/apps/nextcloud",
        "X\t/mnt/konak/nextcloud/y",
        "X\t/mnt/konak/other/x",
        "X\t/mnt/c/Users",
        "x\t/var/lib/konak/apps/nextcloud/state",
        "X\t/var/lib/konak/cache/nextcloud/a b",
        // The app's whole folder (its .env secrets) or cache folder.
        "X\t/var/lib/konak/apps/nextcloud/",
        "X\t/var/lib/konak/cache/nextcloud/",
    ] {
        let args = ["nextcloud", "17103", "/", &b64("services: {}"), "-", "-", &b64(line), "-", "render"];
        refused.push((line, run(&bash, &base, install_sh, &args, &env, &[])));
    }
    // A storage argument that does not decode stops the script; the app is never rendered without it.
    std::fs::remove_file(apps.join("nextcloud").join(".env")).unwrap();
    let bad_args = ["nextcloud", "17103", "/", &b64("services: {}"), "-", "-", "%%%", "-", "render"];
    let (bad_b64, bad_b64_text) = run(&bash, &base, install_sh, &bad_args, &env, &[]);
    let rendered_anyway = apps.join("nextcloud").join(".env").exists();
    let _ = std::fs::remove_dir_all(&base);
    assert_ne!(bad_b64, 0, "{bad_b64_text}");
    assert!(!rendered_anyway, "{bad_b64_text}");
    assert_eq!(missing, 3, "{missing_text}");
    assert!(missing_text.contains("storage.sh app-create"), "{missing_text}");
    assert!(!made_without, "no plain app folder is made");
    assert_eq!(code, 0, "{text}");
    assert_eq!(dotenv, "KONAK_HOST=nc.local\nKONAK_TZ=UTC\nSTATE_DIR=/var/lib/konak/apps/nextcloud/state\nTHUMBS=/var/lib/konak/cache/nextcloud/thumbs/x\nNC_FILES=/mnt/konak/nextcloud/nc_files\n");
    assert!(made);
    assert!(!install_sh.contains("wslpath"), "no Windows path reaches the install script");
    for (line, (code, text)) in refused {
        assert_eq!(code, 2, "{line}: {text}");
    }
}

/// app-install.sh makes a cache entry's seed files, empty, in its folder when they are missing, on
/// every run; an existing file is never touched; a seed on a state or mount line, or one that is not
/// a plain file name, is refused before anything is written.
#[test]
fn install_seeds_cache_files_only_when_missing() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let install_sh = crate::apps::INSTALL_SH;
    let base = temp("install-seed");
    let (apps, cache) = (base.join("apps"), base.join("cache"));
    std::fs::create_dir_all(apps.join("immich")).unwrap();
    std::fs::create_dir_all(cache.join("immich")).unwrap();
    // A fake ln (in install_fakes's shim folder, first on PATH) logs the temp file it links from and
    // fails with FAKE_LN_FAIL set; otherwise it hands over to the real one.
    let tz = install_fakes(&base);
    let ln_log = base.join("ln.log");
    let fake_ln = r#"#!/bin/bash
echo "${@: -2:1}" >> "$FAKE_LN_LOG"
[ -z "${FAKE_LN_FAIL:-}" ] || { echo 'ln: Operation not permitted' >&2; exit 1; }
exec /usr/bin/ln "$@"
"#;
    std::fs::write(base.join("tz-shim").join("ln"), fake_ln).unwrap();
    let env = vec![("KONAK_APPS_DIR", slash(&apps)), ("KONAK_CACHE_DIR", slash(&cache)), tz, ("FAKE_LN_LOG", slash(&ln_log))];
    let render_with = |storage: &str, env: &[(&str, String)]| {
        let args = ["immich", "17102", "/", &b64("services: {}"), "-", "-", &b64(storage), "-", "render"];
        run(&bash, &base, install_sh, &args, env, &[])
    };
    let render = |storage: &str| render_with(storage, &env);
    let seeded = "THUMBS\t/var/lib/konak/cache/immich/thumbs\t.immich other\nDB\t/var/lib/konak/apps/immich/postgres\n";
    let (thumbs, marker) = (cache.join("immich").join("thumbs"), cache.join("immich").join("thumbs").join(".immich"));
    let first = render(seeded);
    let made = (std::fs::read(&marker).ok(), thumbs.join("other").is_file());
    // The app wrote its marker; the next run leaves it as it is and makes only what is missing.
    std::fs::write(&marker, b"1733400000000").unwrap();
    std::fs::remove_file(thumbs.join("other")).unwrap();
    let second = render(seeded);
    let kept = std::fs::read(&marker).unwrap();
    let remade = thumbs.join("other").is_file();
    let mut left: Vec<String> = std::fs::read_dir(&thumbs).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    left.sort();
    let mut refused = vec![];
    for line in [
        "S\t/var/lib/konak/apps/immich/x\t.immich",
        "M\t/mnt/konak/immich/m\t.immich",
        "C\t/var/lib/konak/cache/immich/c\t../x",
        "C\t/var/lib/konak/cache/immich/c\ta/b",
        "C\t/var/lib/konak/cache/immich/c\t..",
        "C\t/var/lib/konak/cache/immich/c\t.immich\textra",
    ] {
        refused.push((line, render(line)));
    }
    let stray = cache.join("immich").join("c").exists() || cache.join("immich").join("x").exists();
    let temps = std::fs::read_to_string(&ln_log).unwrap_or_default();
    let cache_root = slash(&cache.join("immich"));
    // An ln failure other than "the name exists" stops the install.
    std::fs::remove_file(&marker).unwrap();
    let mut failing = env.clone();
    failing.push(("FAKE_LN_FAIL", "1".into()));
    let failed = render_with(seeded, &failing);
    let marker_after_failure = marker.exists();
    let root_left: Vec<String> = std::fs::read_dir(cache.join("immich")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(first.0, 0, "{}", first.1);
    assert_eq!(made, (Some(vec![]), true), "empty seed files are made");
    assert_eq!(second.0, 0, "{}", second.1);
    assert_eq!(kept, b"1733400000000", "an existing seed file is never touched");
    assert!(remade, "a missing one is made again");
    assert_eq!(left, [".immich", "other"], "no temp file is left");
    for (line, (code, text)) in refused {
        assert_eq!(code, 2, "{line}: {text}");
    }
    assert!(!stray, "nothing made for a refused line");
    // Three seeds made (two, then one again), each from a temp file in the cache root, which no
    // container sees, never in the seed's own folder.
    assert_eq!(temps.lines().count(), 3, "{temps}");
    for t in temps.lines() {
        assert_eq!(t.rsplit_once('/').map(|(dir, _)| dir.to_lowercase()), Some(cache_root.to_lowercase()), "{t}");
    }
    assert_eq!(failed.0, 1, "{}", failed.1);
    assert!(failed.1.contains("could not make the seed file") && failed.1.contains("Operation not permitted"), "{}", failed.1);
    assert!(!marker_after_failure);
    assert_eq!(root_left, ["thumbs"], "no temp file is left in the cache root, also after a failure");
}

/// app-install.sh writes the distro's time zone into `.env` as KONAK_TZ (composes read
/// `${KONAK_TZ}` instead of binding /etc/localtime): timedatectl's answer, else the zone the
/// /etc/localtime link names, else UTC; anything that is not a zone name is never written.
#[test]
fn install_writes_the_time_zone_to_env() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let install_sh = crate::apps::INSTALL_SH;
    let base = temp("install-tz");
    let (apps, shim) = (base.join("apps"), base.join("shim"));
    std::fs::create_dir_all(apps.join("forgejo")).unwrap();
    std::fs::create_dir_all(&shim).unwrap();
    // Git's bash.exe puts /usr/bin before the inherited PATH; BASH_ENV puts the fakes first.
    let first = base.join("path-first.sh");
    std::fs::write(&first, format!("PATH=\"$(cygpath -u '{}'):$PATH\"\n", slash(&shim))).unwrap();
    std::fs::write(shim.join("flock"), "#!/bin/bash
exit 0
").unwrap();
    std::fs::create_dir_all(base.join("run")).unwrap();
    let env = [("KONAK_APPS_DIR", slash(&apps)), ("BASH_ENV", slash(&first)), ("KONAK_RUN_DIR", slash(&base.join("run")))];
    let args = ["forgejo", "17105", "/", &b64("services: {}"), &b64("KONAK_HOST=git.local"), "-", "-", "-", "render"];
    let tz = |timedatectl: &str, readlink: &str| -> (i32, String) {
        std::fs::write(shim.join("timedatectl"), format!("#!/bin/bash\n[ \"$*\" = 'show -p Timezone --value' ] || exit 9\n{timedatectl}\n")).unwrap();
        std::fs::write(shim.join("readlink"), format!("#!/bin/bash\n[ \"$*\" = /etc/localtime ] || exit 9\n{readlink}\n")).unwrap();
        let (code, text) = run(&bash, &base, install_sh, &args, &env, &[]);
        let dotenv = std::fs::read_to_string(apps.join("forgejo").join(".env")).unwrap_or_default();
        let lines: Vec<&str> = dotenv.lines().filter(|l| l.starts_with("KONAK_TZ=")).collect();
        assert_eq!(code, 0, "{text}");
        assert_eq!(lines.len(), 1, "{dotenv}");
        (code, lines[0].trim_start_matches("KONAK_TZ=").to_string())
    };
    let cases = [
        ("echo Europe/Istanbul", "exit 1", "Europe/Istanbul"),
        ("exit 1", "echo /usr/share/zoneinfo/America/New_York", "America/New_York"),
        ("echo", "echo ../usr/share/zoneinfo/Etc/GMT+3", "Etc/GMT+3"),
        ("echo 'Europe/X; rm -rf /'", "echo /usr/share/zoneinfo/Asia/Tokyo", "Asia/Tokyo"),
        ("echo 'not set'", "echo /etc/other", "UTC"),
        ("exit 1", "exit 1", "UTC"),
        ("echo ../x", "echo /usr/share/zoneinfo/../../etc/passwd", "UTC"),
    ];
    let got: Vec<(String, &str)> = cases.iter().map(|(t, r, want)| (tz(t, r).1, *want)).collect();
    let dotenv = std::fs::read_to_string(apps.join("forgejo").join(".env")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&base);
    for (got, want) in got {
        assert_eq!(got, want);
    }
    assert!(dotenv.starts_with("KONAK_HOST=git.local\nKONAK_TZ="), "{dotenv}");
}

/// A unit whose owner or mode changed is mounted again only while the app has no running container
/// (an update or repair stopped it); an unchanged one is left alone. A dropped unit that cannot be
/// stopped stays on disk and is named. A trailing backslash never continues the comment line.
#[test]
fn changed_units_remount_while_stopped_and_unstoppable_units_stay() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-units-changed");
    let first = b64("FILES\t33\t0770\trw\tC:\\Files\nMEDIA\t0\t0777\tro\tE:\\\n");
    let (c1, t1) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &first], &env, &[]);
    let media = mount_unit(&base, "konak-mount-app-media.service");
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let changed = b64("FILES\t999\t0770\trw\tC:\\Files\nMEDIA\t0\t0777\tro\tE:\\\n");
    let (c2, t2) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &changed], &env, &[]);
    let stopped_log = log(&base);
    std::fs::remove_file(base.join("fake.log")).unwrap();
    env.push(("FAKE_RUNNING", "c1\n".to_string()));
    let (c3, t3) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &first], &env, &[]);
    let running_log = log(&base);
    env.push(("FAKE_FAIL_STOP", "konak-mount-app-media.service".to_string()));
    let (c4, t4) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &b64("FILES\t33\t0770\trw\tC:\\Files\n")], &env, &[]);
    let media_kept = !mount_unit(&base, "konak-mount-app-media.service").is_empty();
    // The change made while the app ran (c3) is applied by the next mounts-start once it is stopped.
    let pending = base.join("root").join("mounts-pending").join("konak-mount-app-files.service");
    let pending_after_write = pending.is_file();
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let (s1, st1) = run(&bash, &base, STORAGE_SH, &["mounts-start", "app"], &env, &[]);
    let start_running_log = log(&base);
    env.retain(|(k, _)| *k != "FAKE_RUNNING");
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let (s2, st2) = run(&bash, &base, STORAGE_SH, &["mounts-start", "app"], &env, &[]);
    let start_stopped_log = log(&base);
    let pending_after_start = pending.exists();
    // `podman ps` failing counts as running: no remount, the change waits.
    env.push(("FAKE_PS_FAIL", "1".to_string()));
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let (c5, t5) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &b64("FILES\t1000\t0770\trw\tC:\\Files\n")], &env, &[]);
    let ps_failed_log = log(&base);
    let pending_after_ps_fail = pending.is_file();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!((s1, s2, c5), (0, 0, 0), "{st1}\n{st2}\n{t5}");
    assert!(pending_after_write, "a change made while the app runs is remembered");
    assert!(!start_running_log.contains("try-restart"), "{start_running_log}");
    assert!(start_stopped_log.contains("systemctl try-restart konak-mount-app-files.service\n"), "{start_stopped_log}");
    assert!(!pending_after_start);
    assert!(!ps_failed_log.contains("try-restart") && pending_after_ps_fail, "{ps_failed_log}");
    assert_eq!((c1, c2, c3, c4), (0, 0, 0, 0), "{t1}\n{t2}\n{t3}\n{t4}");
    assert!(has_line(&media, "# Windows folder: E:"), "{media}");
    assert!(has_line(&media, r#"ExecStart=/bin/mount -t drvfs "E:\\" /mnt/konak/app/media -o uid=0,gid=0,metadata,case=dir,nosuid,nodev,noexec,umask=000,ro"#), "{media}");
    assert!(stopped_log.contains("systemctl try-restart konak-mount-app-files.service\n"), "{stopped_log}");
    assert!(!running_log.contains("try-restart"), "{running_log}");
    assert!(t3.contains("applies at its next start: konak-mount-app-files.service"), "{t3}");
    assert!(media_kept && t4.contains("kept konak-mount-app-media.service"), "{t4}");
}

/// Logging fakes of the tools that could touch a folder: each call goes to the fake log, then the
/// real tool runs (mount, umount and docker-compose only log).
fn trace_file_tools(base: &Path) {
    let shim = base.join("shim");
    for tool in ["rm", "rmdir", "mv", "cp", "find", "chown", "chmod"] {
        std::fs::write(shim.join(tool), format!("#!/bin/bash\necho \"{tool} $*\" >> \"$FAKE_LOG\"\nexec /usr/bin/{tool} \"$@\"\n")).unwrap();
    }
    for tool in ["mount", "umount", "docker-compose"] {
        std::fs::write(shim.join(tool), format!("#!/bin/bash\necho \"{tool} $*\" >> \"$FAKE_LOG\"\nexit 0\n")).unwrap();
    }
    // `mountpoint -q <dir>` succeeds only for the folders named in FAKE_MOUNTED.
    std::fs::write(shim.join("mountpoint"), "#!/bin/bash\necho \"mountpoint $*\" >> \"$FAKE_LOG\"\ncase \" ${FAKE_MOUNTED:-} \" in *\" ${@: -1} \"*) exit 0 ;; *) exit 1 ;; esac\n").unwrap();
}

/// The logged commands that name a Windows folder's mount point, a drvfs path (`/mnt/<drive>`) or
/// Konak's mount root, other than unmounting it, checking it is unmounted or removing it when empty.
fn touches_windows_folders(log: &str, mnt: &Path) -> Vec<String> {
    let mnt = slash(mnt);
    log.lines()
        .filter(|l| l.contains(&mnt) || l.contains("/mnt/"))
        .filter(|l| !l.starts_with("umount ") && !l.starts_with("rmdir ") && !l.starts_with("mountpoint "))
        .map(str::to_string)
        .collect()
}

/// A removal with "delete data" runs exactly `apps::remove_steps`: containers and volumes down,
/// the app's mount units removed, then its subvolume, snapshots and cache. No command names a
/// Windows folder (only `umount` and an empty mount point's `rmdir` may), and a file in a mount
/// point that is still mounted survives. "Keep data" keeps the subvolume, the cache and the units.
#[test]
fn remove_delete_data_never_touches_windows_folders() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-remove");
    let mnt = base.join("mnt");
    env.push(("KONAK_MNT", slash(&mnt)));
    let root = base.join("root");
    let apps = slash(&root.join("apps"));
    let spec = b64("FILES\t33\t0770\trw\tC:\\Users\\u\\Konak\\Data\\cloud\nMEDIA\t0\t0755\tro\tC:\\Users\\u\\Konak\\Media\n");
    for args in [vec!["ensure"], vec!["app-create", "nextcloud"], vec!["mounts-write", "nextcloud", &spec], vec!["app-create", "jellyfin"], vec!["mounts-write", "jellyfin", &spec]] {
        let (code, text) = run(&bash, &base, STORAGE_SH, &args, &env, &[]);
        assert_eq!(code, 0, "{args:?}: {text}");
    }
    std::fs::write(root.join("apps").join("nextcloud").join(".env"), "A=1").unwrap();
    std::fs::create_dir_all(root.join("apps").join("nextcloud@pre-update")).unwrap();
    let subvols = base.join("fake").join("subvols");
    let list = std::fs::read_to_string(&subvols).unwrap() + &format!("{apps}/nextcloud@pre-update\n");
    std::fs::write(&subvols, list).unwrap();
    // A mount point whose folder is still mounted (its content is the user's), and an empty one.
    std::fs::create_dir_all(mnt.join("nextcloud").join("files")).unwrap();
    std::fs::write(mnt.join("nextcloud").join("files").join("doc.txt"), "mine").unwrap();
    std::fs::create_dir_all(mnt.join("nextcloud").join("media")).unwrap();
    trace_file_tools(&base);
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let run_steps = |id: &str, delete_data: bool| {
        let mut results = vec![];
        for (script, args) in crate::apps::remove_steps(id, delete_data) {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            results.push(run(&bash, &base, script, &args, &env, &[]));
        }
        results
    };
    let deleted = run_steps("nextcloud", true);
    let delete_log = log(&base);
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let kept = run_steps("jellyfin", false);
    let keep_log = log(&base);
    let left: Vec<String> = std::fs::read_dir(root.join("apps")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    let cache = (root.join("cache").join("nextcloud").exists(), root.join("cache").join("jellyfin").exists());
    let units = (mount_unit(&base, "konak-mount-nextcloud-files.service").is_empty(), mount_unit(&base, "konak-mount-jellyfin-files.service").is_empty());
    let doc = std::fs::read_to_string(mnt.join("nextcloud").join("files").join("doc.txt")).ok();
    let empty_point = mnt.join("nextcloud").join("media").exists();
    let _ = std::fs::remove_dir_all(&base);
    for (code, text) in deleted.iter().chain(&kept) {
        assert_eq!(*code, 0, "{text}");
    }
    assert_eq!(deleted.len(), 3);
    assert!(delete_log.contains("docker-compose -p nextcloud down --remove-orphans --volumes"), "{delete_log}");
    assert!(delete_log.contains("systemctl disable --now konak-mount-nextcloud-files.service konak-mount-nextcloud-media.service\n"), "{delete_log}");
    assert!(delete_log.contains(&format!("btrfs subvolume delete {apps}/nextcloud\n")) && delete_log.contains(&format!("btrfs subvolume delete {apps}/nextcloud@pre-update\n")), "{delete_log}");
    assert_eq!(touches_windows_folders(&delete_log, &mnt), Vec::<String>::new());
    assert!(!delete_log.contains("/var/lib/konak/apps"), "the app folder goes only through app-delete: {delete_log}");
    assert_eq!(touches_windows_folders(&keep_log, &mnt), Vec::<String>::new());
    assert_eq!(left, ["jellyfin"], "keep data keeps the subvolume");
    assert_eq!(cache, (false, false), "the cache is rebuildable: it goes in both modes");
    assert_eq!(units, (true, false), "keep data leaves the units on disk");
    assert!(keep_log.contains("systemctl disable --now konak-mount-jellyfin-files.service konak-mount-jellyfin-media.service\n"), "{keep_log}");
    assert!(!keep_log.contains("subvolume delete") && !keep_log.contains("--volumes"), "{keep_log}");
    assert_eq!(doc.as_deref(), Some("mine"), "a file in a Windows folder is never deleted");
    assert!(!empty_point, "an empty mount point is removed");
}

/// Uninstalling Konak with its data: every app's mount units are stopped and removed, the store is
/// unmounted and its unit and file deleted. Windows folders are only unmounted: no command names
/// one, and what a still-mounted folder holds survives. A unit that cannot be stopped stops the
/// rest, with the store left in place.
#[test]
fn uninstall_keeps_windows_folders() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-uninstall");
    let mnt = base.join("mnt");
    env.push(("KONAK_MNT", slash(&mnt)));
    let root = base.join("root");
    let spec = b64("FILES\t33\t0770\trw\tD:\\Cloud\nMEDIA\t0\t0755\tro\tC:\\Users\\u\\Konak\\Media\n");
    for args in [vec!["ensure"], vec!["app-create", "nextcloud"], vec!["mounts-write", "nextcloud", &spec], vec!["app-create", "jellyfin"], vec!["mounts-write", "jellyfin", &b64("MEDIA\t0\t0755\tro\tC:\\Users\\u\\Konak\\Media\n")]] {
        let (code, text) = run(&bash, &base, STORAGE_SH, &args, &env, &[]);
        assert_eq!(code, 0, "{args:?}: {text}");
    }
    std::fs::create_dir_all(mnt.join("nextcloud").join("files")).unwrap();
    std::fs::write(mnt.join("nextcloud").join("files").join("doc.txt"), "mine").unwrap();
    trace_file_tools(&base);
    // A unit that cannot be stopped: nothing of the store is removed.
    let mut busy = env.clone();
    busy.push(("FAKE_FAIL_STOP", "konak-mount-nextcloud-files.service".to_string()));
    let (busy_code, busy_text) = run(&bash, &base, STORAGE_SH, &["uninstall"], &busy, &[]);
    let busy_store = root.join("state.img").is_file() && unit(&base).is_file();
    // A unit that stopped but left its folder mounted: its unit files stay, the store too.
    let mut mounted = env.clone();
    mounted.push(("FAKE_MOUNTED", slash(&mnt.join("nextcloud").join("files"))));
    let (mounted_code, mounted_text) = run(&bash, &base, STORAGE_SH, &["uninstall"], &mounted, &[]);
    let mounted_kept = !mount_unit(&base, "konak-mount-nextcloud-files.service").is_empty() && root.join("state.img").is_file() && unit(&base).is_file();
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let (code, text) = run(&bash, &base, STORAGE_SH, &["uninstall"], &env, &[]);
    let log = log(&base);
    let units: Vec<String> = std::fs::read_dir(base.join("etc").join("systemd").join("system")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    let img = root.join("state.img").exists();
    let doc = std::fs::read_to_string(mnt.join("nextcloud").join("files").join("doc.txt")).ok();
    let _ = std::fs::remove_dir_all(&base);
    assert_ne!(busy_code, 0, "{busy_text}");
    assert!(busy_store, "{busy_text}");
    assert_ne!(mounted_code, 0, "{mounted_text}");
    assert!(mounted_text.contains("still mounted"), "{mounted_text}");
    assert!(mounted_kept, "{mounted_text}");
    assert_eq!(code, 0, "{text}");
    assert!(log.contains("systemctl disable --now konak-mount-jellyfin-media.service konak-mount-nextcloud-files.service konak-mount-nextcloud-media.service\n"), "{log}");
    assert!(log.contains("systemctl disable --now var-lib-konak-apps.mount\n"), "{log}");
    assert!(units.is_empty(), "{units:?}");
    assert!(!img, "the store's file is deleted");
    assert_eq!(touches_windows_folders(&log, &mnt), Vec::<String>::new());
    assert_eq!(doc.as_deref(), Some("mine"));
}

/// A remount waiting for its app to stop is void after a boot (every unit mounted afresh with its
/// current owner and mode): konak-boot clears the markers before it starts the apps.
#[test]
fn boot_clears_pending_remounts() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env) = setup(&bash, "storage-boot-pending");
    let pending = base.join("root").join("mounts-pending");
    std::fs::create_dir_all(&pending).unwrap();
    std::fs::write(pending.join("konak-mount-app-files.service"), "").unwrap();
    let (code, text) = run(&bash, &base, BOOT_SH, &[], &env, &[]);
    let left = pending.join("konak-mount-app-files.service").exists();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert!(!left);
}

/// When the store did not mount at boot, konak-boot.service failed with it; an ensure that mounts
/// the store runs it again, so the apps start. An ensure that finds the store mounted does not.
#[test]
fn ensure_runs_boot_again_when_it_mounted_the_store() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env) = setup(&bash, "storage-boot-again");
    // First setup: konak-boot.service is not installed yet.
    let (c1, t1) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let first_log = log(&base);
    std::fs::write(base.join("etc").join("systemd").join("system").join("konak-boot.service"), "[Unit]\n").unwrap();
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let (c2, t2) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let mounted_log = log(&base);
    unmount(&base);
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let (c3, t3) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let remounted_log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!((c1, c2, c3), (0, 0, 0), "{t1}\n{t2}\n{t3}");
    assert!(!first_log.contains("konak-boot"), "{first_log}");
    assert!(!mounted_log.contains("konak-boot"), "{mounted_log}");
    assert!(remounted_log.contains("systemctl start --no-block konak-boot.service\n"), "{remounted_log}");
}

/// A unit that stops while its folder stays mounted (umount failed: the folder is in use) is not
/// taken for stopped: keep-data and delete-data removals fail with the folder named and remove no
/// unit, and a unit an update dropped stays.
#[test]
fn a_folder_still_mounted_keeps_its_unit() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-still-mounted");
    let mnt = base.join("mnt");
    env.push(("KONAK_MNT", slash(&mnt)));
    let spec = b64("FILES\t33\t0770\trw\tC:\\Files\nMEDIA\t0\t0777\tro\tC:\\Media\n");
    let (c1, t1) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &spec], &env, &[]);
    let mut busy = env.clone();
    let media = slash(&mnt.join("app").join("media"));
    busy.push(("FAKE_MOUNTED", media.clone()));
    let (disable, disable_text) = run(&bash, &base, STORAGE_SH, &["mounts-disable", "app"], &busy, &[]);
    let (remove, remove_text) = run(&bash, &base, STORAGE_SH, &["mounts-remove", "app"], &busy, &[]);
    let kept = !mount_unit(&base, "konak-mount-app-files.service").is_empty() && !mount_unit(&base, "konak-mount-app-media.service").is_empty();
    let (write, write_text) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &b64("FILES\t33\t0770\trw\tC:\\Files\n")], &busy, &[]);
    let dropped_kept = !mount_unit(&base, "konak-mount-app-media.service").is_empty();
    // Unmounted at last: the removal goes through.
    let (removed, removed_text) = run(&bash, &base, STORAGE_SH, &["mounts-remove", "app"], &env, &[]);
    let gone = mount_unit(&base, "konak-mount-app-files.service").is_empty() && mount_unit(&base, "konak-mount-app-media.service").is_empty();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(c1, 0, "{t1}");
    assert_eq!(disable, 1, "{disable_text}");
    assert!(disable_text.contains(&format!("{media} is still mounted")), "{disable_text}");
    assert_eq!(remove, 1, "{remove_text}");
    assert!(kept, "{remove_text}");
    assert_eq!(write, 0, "{write_text}");
    assert!(dropped_kept && write_text.contains("kept konak-mount-app-media.service"), "{write_text}");
    assert_eq!(removed, 0, "{removed_text}");
    assert!(gone);
}

/// A drive root is named with its backslash when its mount fails, at start and at boot.
#[test]
fn a_missing_drive_root_is_named_with_its_backslash() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-drive-root");
    let (c1, t1) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &b64("MEDIA\t0\t0777\tro\tE:\\\n")], &env, &[]);
    env.push(("FAKE_FAIL_UNITS", "konak-mount-app-media.service".to_string()));
    let (start, start_text) = run(&bash, &base, STORAGE_SH, &["mounts-start", "app"], &env, &[]);
    std::fs::write(base.join("fake").join("ps"), "c1 app\n").unwrap();
    let (boot, boot_text) = run(&bash, &base, BOOT_SH, &[], &env, &[]);
    let reason = std::fs::read_to_string(base.join("root").join("boot-skipped").join("app")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!((c1, boot), (0, 0), "{t1}\n{boot_text}");
    assert_eq!(start, 5, "{start_text}");
    assert!(start_text.lines().any(|l| l == r"storage_folder_missing: E:\"), "{start_text}");
    assert_eq!(reason, "storage_folder_missing: E:\\\n");
}

/// Runs `storage.sh <args>` and returns its exit code and text.
fn store(bash: &Path, base: &Path, env: &[(&'static str, String)], args: &[&str]) -> (i32, String) {
    run(bash, base, STORAGE_SH, args, env, &[])
}

/// A mounted store holding app `a`'s subvolume, with the fake btrfs log cleared.
fn store_with_app(bash: &Path, tag: &str) -> (PathBuf, Vec<(&'static str, String)>, String) {
    let (base, env) = setup(bash, tag);
    assert_eq!(store(bash, &base, &env, &["ensure"]).0, 0);
    assert_eq!(store(bash, &base, &env, &["app-create", "a"]).0, 0);
    let _ = std::fs::remove_file(base.join("fake.log"));
    let apps = slash(&base.join("root").join("apps"));
    (base, env, apps)
}

#[test]
fn snapshot_is_read_only_and_named() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env, apps) = store_with_app(&bash, "snap-ro");
    let (code, text) = store(&bash, &base, &env, &["snapshot", "a", "update-100"]);
    let (again, _) = store(&bash, &base, &env, &["snapshot", "a", "update-100"]);
    let (missing, _) = store(&bash, &base, &env, &["snapshot", "b", "update-100"]);
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert!(log.contains(&format!("btrfs subvolume snapshot -r {apps}/a {apps}/a@update-100\n")), "{log}");
    assert_eq!((again, missing), (6, 6), "an existing snapshot or a missing app is exit 6");
    assert_eq!(count(&log, "btrfs subvolume snapshot"), 1, "{log}");
}

#[test]
fn snapshot_refuses_bad_names() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env, _) = store_with_app(&bash, "snap-bad");
    let mut codes = vec![];
    for sub in ["snapshot", "revert", "snapshot-delete"] {
        // `x/update-1` and `../update-1` end like a good name: only the `^` anchor refuses them.
        for name in ["../x", "update-", "foo-1", "update-1/x", "update-1x", "x/update-1", "../update-1", ""] {
            codes.push(store(&bash, &base, &env, &[sub, "a", name]).0);
        }
    }
    let bad_id = store(&bash, &base, &env, &["snapshot", "../a", "update-1"]).0;
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert!(codes.iter().all(|c| *c == 2), "{codes:?}");
    assert_eq!(bad_id, 2);
    assert!(!log.contains("btrfs"), "no btrfs call for a bad name: {log}");
}

#[test]
fn revert_swaps_and_keeps_the_snapshot() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env, apps) = store_with_app(&bash, "snap-revert");
    let dir = base.join("root").join("apps").join("a");
    std::fs::write(dir.join("f"), "old").unwrap();
    assert_eq!(store(&bash, &base, &env, &["snapshot", "a", "update-100"]).0, 0);
    std::fs::write(dir.join("f"), "new").unwrap();
    let _ = std::fs::remove_file(base.join("fake.log"));
    let (code, text) = store(&bash, &base, &env, &["revert", "a", "update-100"]);
    let content = std::fs::read_to_string(dir.join("f")).unwrap_or_default();
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert_eq!(content, "old");
    let snap = log.find(&format!("btrfs subvolume snapshot {apps}/a@update-100 {apps}/a.revert-new\n")).expect(&log);
    let del = log.find(&format!("btrfs subvolume delete {apps}/a\n")).expect(&log);
    let moved = log.find(&format!("mv -T -- {apps}/a.revert-new {apps}/a\n")).expect(&log);
    assert!(snap < del && del < moved, "the copy is made first, then the live one goes, then the swap: {log}");
    assert_eq!(count(&log, &format!("btrfs subvolume delete {apps}/a@")), 0, "{log}");
}

/// A copy an earlier failed revert left (`a.revert-new`, not cleared since: `ensure` clears it only
/// at start) goes first, so a retry in the same session works.
#[test]
fn revert_clears_a_leftover_copy_first() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env, _) = store_with_app(&bash, "snap-revert-leftover");
    let dir = base.join("root").join("apps").join("a");
    std::fs::write(dir.join("f"), "old").unwrap();
    assert_eq!(store(&bash, &base, &env, &["snapshot", "a", "update-100"]).0, 0);
    std::fs::write(dir.join("f"), "new").unwrap();
    let leftover = base.join("root").join("apps").join("a.revert-new");
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("f"), "half").unwrap();
    let (code, text) = store(&bash, &base, &env, &["revert", "a", "update-100"]);
    let content = std::fs::read_to_string(dir.join("f")).unwrap_or_default();
    let left = leftover.exists();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert_eq!(content, "old", "the snapshot's content, not the leftover's");
    assert!(!left);
}

#[test]
fn revert_without_the_snapshot_touches_nothing() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env, _) = store_with_app(&bash, "snap-revert-missing");
    let (code, text) = store(&bash, &base, &env, &["revert", "a", "update-100"]);
    let log = log(&base);
    let kept = base.join("root").join("apps").join("a").is_dir();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 6, "{text}");
    assert!(kept);
    assert_eq!(count(&log, "btrfs subvolume delete"), 0, "{log}");
    assert_eq!(count(&log, "btrfs subvolume snapshot"), 0, "{log}");
}

#[test]
fn two_kinds_of_snapshots_coexist() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env, _) = store_with_app(&bash, "snap-kinds");
    assert_eq!(store(&bash, &base, &env, &["snapshot", "a", "update-1"]).0, 0);
    assert_eq!(store(&bash, &base, &env, &["snapshot", "a", "backup-2"]).0, 0);
    // Names that are not snapshots of Konak's are never listed.
    for stray in ["a@foo", "a@update-1x", "a@backup-"] {
        std::fs::create_dir_all(base.join("root").join("apps").join(stray)).unwrap();
    }
    let (_, both) = store(&bash, &base, &env, &["snapshots", "a"]);
    let (d, dt) = store(&bash, &base, &env, &["snapshot-delete", "a", "backup-2"]);
    let (d2, _) = store(&bash, &base, &env, &["snapshot-delete", "a", "backup-2"]);
    let (_, rest) = store(&bash, &base, &env, &["snapshots", "a"]);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(both, "backup-2\nupdate-1\n");
    assert_eq!((d, d2), (0, 0), "{dt}");
    assert_eq!(rest, "update-1\n");
}

#[test]
fn snapshot_commands_need_the_mounted_store() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env, _) = store_with_app(&bash, "snap-unmounted");
    unmount(&base);
    let codes: Vec<i32> = [["snapshot", "a", "update-1"], ["revert", "a", "update-1"], ["snapshot-delete", "a", "update-1"]].iter().map(|a| store(&bash, &base, &env, a).0).collect();
    let list = store(&bash, &base, &env, &["snapshots", "a"]).0;
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(codes, [5, 5, 5]);
    assert_eq!(list, 5);
}

#[test]
fn ensure_removes_stale_backup_snapshots_only() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env, apps) = store_with_app(&bash, "snap-stale");
    assert_eq!(store(&bash, &base, &env, &["snapshot", "a", "update-1"]).0, 0);
    assert_eq!(store(&bash, &base, &env, &["snapshot", "a", "backup-2"]).0, 0);
    // A copy an earlier failed revert left beside the live subvolume.
    std::fs::create_dir(base.join("root").join("apps").join("a.revert-new")).unwrap();
    let (code, text) = store(&bash, &base, &env, &["ensure"]);
    let stale_gone = !base.join("root").join("apps").join("a.revert-new").exists();
    let (_, rest) = store(&bash, &base, &env, &["snapshots", "a"]);
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert!(stale_gone, "{text}");
    assert!(text.contains("removed stale backup snapshot: a@backup-2"), "{text}");
    assert!(log.contains(&format!("btrfs subvolume delete {apps}/a@backup-2\n")), "{log}");
    assert_eq!(count(&log, &format!("btrfs subvolume delete {apps}/a@update-1")), 0, "{log}");
    assert_eq!(rest, "update-1\n");
}

/// A leftover that cannot be deleted (a busy subvolume, an I/O error) never fails `ensure`: each
/// is named in a line for Konak's log and tried again at the next start; the store is ready.
#[test]
fn ensure_goes_on_when_a_leftover_cannot_be_deleted() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env, apps) = store_with_app(&bash, "stale-busy");
    let root = base.join("root").join("apps");
    assert_eq!(store(&bash, &base, &env, &["snapshot", "a", "backup-2"]).0, 0);
    assert_eq!(store(&bash, &base, &env, &["snapshot", "a", "update-1"]).0, 0);
    std::fs::create_dir(root.join("a.revert-new")).unwrap();
    std::fs::create_dir_all(root.join(".staging-b").join("b")).unwrap();
    let subvols = base.join("fake").join("subvols");
    let mut list = std::fs::read_to_string(&subvols).unwrap();
    list.push_str(&format!("{apps}/a.revert-new
{apps}/.staging-b/b
"));
    std::fs::write(&subvols, list).unwrap();
    env.push(("FAKE_DELETE_FAIL", "1".into()));
    let (code, text) = store(&bash, &base, &env, &["ensure"]);
    let left = (root.join("a@backup-2").exists(), root.join("a.revert-new").exists(), root.join(".staging-b").join("b").exists());
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    for line in ["could not remove stale revert copy: a.revert-new", "could not remove stale backup snapshot: a@backup-2", "could not remove stale restore staging: .staging-b"] {
        assert!(text.contains(line), "{line} in {text}");
    }
    assert!(!text.contains("removed stale"), "{text}");
    assert_eq!(left, (true, true, true), "a failed delete leaves its leftover for the next start");
}

/// A restore's staging folder (`apps/.staging-<id>`, the staging subvolume inside) is only there
/// while its extract runs: one left at start is deleted, with a line for Konak's log. app-delete
/// removes the app's own leftover too.
#[test]
fn ensure_removes_a_leftover_staging_subvolume() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env, apps) = store_with_app(&bash, "staging-stale");
    let root = base.join("root").join("apps");
    let subvols = base.join("fake").join("subvols");
    for id in ["a", "b"] {
        std::fs::create_dir_all(root.join(format!(".staging-{id}")).join(id).join("data")).unwrap();
        let mut list = std::fs::read_to_string(&subvols).unwrap();
        list.push_str(&format!("{apps}/.staging-{id}/{id}\n"));
        std::fs::write(&subvols, list).unwrap();
    }
    let (code, text) = store(&bash, &base, &env, &["ensure"]);
    let after_ensure = (root.join(".staging-a").exists(), root.join(".staging-b").exists(), root.join("a").is_dir());
    std::fs::create_dir_all(root.join(".staging-a").join("a")).unwrap();
    let (dcode, dtext) = store(&bash, &base, &env, &["app-delete", "a"]);
    let after_delete = root.join(".staging-a").exists();
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("removed stale restore staging: .staging-a") && text.contains("removed stale restore staging: .staging-b"), "{text}");
    assert!(log.contains(&format!("btrfs subvolume delete {apps}/.staging-a/a\n")) && log.contains(&format!("btrfs subvolume delete {apps}/.staging-b/b\n")), "{log}");
    assert_eq!(after_ensure, (false, false, true), "the app's own subvolume stays");
    assert_eq!(dcode, 0, "{dtext}");
    assert!(!after_delete);
}

/// Adds subvolumes (paths inside the store) to the fakes: a folder each, listed as a subvolume.
fn nested(base: &Path, rels: &[&str]) {
    let apps = base.join("root").join("apps");
    let subvols = base.join("fake").join("subvols");
    let mut list = std::fs::read_to_string(&subvols).unwrap_or_default();
    for rel in rels {
        std::fs::create_dir_all(apps.join(rel)).unwrap();
        std::fs::write(apps.join(rel).join("f"), "x").unwrap();
        list.push_str(&format!("{}/{rel}\n", slash(&apps)));
    }
    std::fs::write(&subvols, list).unwrap();
}

/// The container names its subvolumes and owns its folder: a name holding " path " and a link
/// (a junction here) to another app's subvolume never lead a delete outside the app. Its own
/// nested subvolume goes; the other app's stays whole. (A name holding a newline cannot be made on
/// NTFS; nested_subvols never reads names from a listing, and passes paths NUL-ended.)
#[test]
fn nested_subvolume_names_and_links_never_lead_outside_the_app() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env, apps) = store_with_app(&bash, "nested-hostile");
    assert_eq!(store(&bash, &base, &env, &["app-create", "ab"]).0, 0);
    nested(&base, &["a/data/x path ab", "ab/data/z"]);
    let root = base.join("root").join("apps");
    let link = root.join("a").join("data").join("link");
    let made = Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(root.join("ab")).stdout(Stdio::null()).status().unwrap();
    assert!(made.success(), "junction");
    // As if the walk and `subvolume show` named the link: the script's own checks must drop it.
    let subvols = base.join("fake").join("subvols");
    let list = std::fs::read_to_string(&subvols).unwrap() + &format!("{apps}/a/data/link\n");
    std::fs::write(&subvols, list).unwrap();
    // (The fake still lists the link as a subvolume inside `a`, so it refuses to delete `a` itself;
    // what counts here is that nothing outside `a` is deleted.)
    let (_, text) = store(&bash, &base, &env, &["app-delete", "a"]);
    let log = log(&base);
    let other = root.join("ab").join("data").join("z").join("f").is_file();
    let _ = std::fs::remove_dir(&link);
    let _ = std::fs::remove_dir_all(&base);
    let deletes: Vec<String> = log.lines().filter_map(|l| l.strip_prefix("btrfs subvolume delete ")).map(|p| p.replace(&format!("{apps}/"), "")).collect();
    assert!(deletes.iter().all(|d| d == "a" || d.starts_with("a/")), "{log}");
    assert!(deletes.iter().any(|d| d == "a/data/x path ab"), "{log}");
    assert!(!deletes.iter().any(|d| d.contains("link") || d.starts_with("ab")), "{log}");
    assert!(other, "the other app's files stay: {text}");
}

/// A container can make a btrfs subvolume inside its folder (no capability is needed), and btrfs
/// never deletes a subvolume that holds one: app-delete and revert delete the nested ones first,
/// deepest first. Only those inside the app's subvolume: another app's stay.
#[test]
fn app_delete_and_revert_delete_nested_subvolumes_first() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env, apps) = store_with_app(&bash, "nested");
    assert_eq!(store(&bash, &base, &env, &["app-create", "ab"]).0, 0);
    assert_eq!(store(&bash, &base, &env, &["snapshot", "a", "update-1"]).0, 0);
    nested(&base, &["a/data/x", "a/data/x/y", "ab/data/z"]);
    let (rcode, rtext) = store(&bash, &base, &env, &["revert", "a", "update-1"]);
    let rlog = log(&base);
    let _ = std::fs::remove_file(base.join("fake.log"));
    nested(&base, &["a/data/x"]);
    let (dcode, dtext) = store(&bash, &base, &env, &["app-delete", "a"]);
    let dlog = log(&base);
    let (gone, other) = (!base.join("root").join("apps").join("a").exists(), base.join("root").join("apps").join("ab").join("data").join("z").join("f").is_file());
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(rcode, 0, "{rtext}");
    let deletes = |log: &str| log.lines().filter_map(|l| l.strip_prefix("btrfs subvolume delete ")).map(|p| p.replace(&format!("{apps}/"), "")).collect::<Vec<_>>();
    assert_eq!(deletes(&rlog), ["a/data/x/y", "a/data/x", "a"], "{rlog}");
    // The revert says which nested subvolumes went with the state it replaced (Konak logs them).
    let said: Vec<&str> = rtext.lines().filter_map(|l| l.strip_prefix(crate::apps::NESTED_DELETED)).collect();
    assert_eq!(said, ["data/x/y", "data/x"], "{rtext}");
    assert_eq!(dcode, 0, "{dtext}");
    assert_eq!(deletes(&dlog), ["a/data/x", "a", "a@update-1"], "{dlog}");
    assert!(gone && other);
}

/// A staging folder whose extract still runs (an orphaned `app-restore.sh extract` holds the app's
/// lock, app-lock.sh) is left to it: deleting it could make its rename into place fail half-way.
/// It goes at a later start, once the lock is free.
#[test]
fn ensure_leaves_a_staging_folder_whose_extract_still_runs() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env, _) = store_with_app(&bash, "staging-busy");
    let root = base.join("root").join("apps");
    std::fs::create_dir_all(root.join(".staging-a").join("a")).unwrap();
    env.push(("FAKE_LOCK_BUSY", "1".into()));
    let (code, text) = store(&bash, &base, &env, &["ensure"]);
    let kept = root.join(".staging-a").join("a").exists();
    env.pop();
    let (code2, text2) = store(&bash, &base, &env, &["ensure"]);
    let gone = !root.join(".staging-a").exists();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!((code, code2), (0, 0), "{text}\n{text2}");
    assert!(kept && text.contains("kept restore staging, its restore still runs: .staging-a"), "{text}");
    assert!(gone && text2.contains("removed stale restore staging: .staging-a"), "{text2}");
}

/// An earlier Konak staged restores in `<root>/restore-staging`, outside the store: ensure removes
/// what it left, with a line for Konak's log.
#[test]
fn ensure_removes_the_old_restore_staging_folder() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env, _) = store_with_app(&bash, "staging-old");
    let old = base.join("root").join("restore-staging");
    std::fs::create_dir_all(old.join("a").join("data")).unwrap();
    std::fs::write(old.join("a").join("data").join("f"), "x").unwrap();
    let (code, text) = store(&bash, &base, &env, &["ensure"]);
    let gone = !old.exists();
    let (code2, text2) = store(&bash, &base, &env, &["ensure"]);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!((code, code2), (0, 0), "{text}");
    assert!(gone && text.contains("removed the restore staging folder of an earlier Konak"), "{text}");
    assert!(!text2.contains("restore staging"), "once: {text2}");
}

/// A store that btrfs turned read-only (a write error such as a full disk) is refused with
/// `storage_read_only` (exit 9): by ensure, so Konak's start reports it instead of opening the
/// gate, and by every command that writes into it. Nothing is changed in it.
#[test]
fn a_read_only_store_is_refused() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env, _) = store_with_app(&bash, "store-ro");
    env.push(("FAKE_RO", "1".into()));
    let mut answers = vec![];
    for args in [&["ensure"][..], &["app-create", "b"], &["app-delete", "a"], &["snapshot", "a", "update-1"], &["revert", "a", "update-1"], &["snapshot-delete", "a", "update-1"]] {
        let (code, text) = store(&bash, &base, &env, args);
        answers.push((args.join(" "), code, text.lines().any(|l| l.starts_with("storage_read_only: "))));
    }
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    for (args, code, marked) in answers {
        assert_eq!((code, marked), (9, true), "{args}");
    }
    assert_eq!(count(&log, "btrfs subvolume"), 0, "{log}");
    assert_eq!(crate::installer::storage_result(&crate::shell::Out { ok: false, code: Some(9), text: "storage_read_only: the state store is read-only\n".into() }), Err("storage_read_only".into()));
}

/// N16-1 (VM round 16): after `wsl --terminate`, the VM kernel kept netavark's rules of the last
/// run, and the port forward to a container's old address came before the one to its new address.
/// konak-boot deletes, by handle, only the rules in netavark's table that forward one of Konak's app
/// ports to an address in 10.234.0.0/16 that no running container has; it lists the rules before
/// it reads the addresses.
const NFT_AFTER_TERMINATE: &str = include_str!("testdata/nft-after-terminate.txt");

/// konak-boot with `NFT_AFTER_TERMINATE` in the kernel and 10.234.0.5 and 10.234.1.3 as the
/// addresses of the running containers: exit code, output, fake log.
fn boot_with_rules(tag: &str, extra: &[(&'static str, &str)]) -> (i32, String, String) {
    boot_with_these_rules(tag, NFT_AFTER_TERMINATE, extra)
}

/// `boot_with_rules` with `rules` as the kernel's netavark table.
fn boot_with_these_rules(tag: &str, rules: &str, extra: &[(&'static str, &str)]) -> (i32, String, String) {
    let bash = git_bash().unwrap();
    let (base, mut env) = setup(&bash, tag);
    std::fs::write(base.join("fake").join("nft"), rules).unwrap();
    std::fs::write(base.join("fake").join("inspect"), "10.234.0.5 \n10.234.1.3 \n").unwrap();
    std::fs::write(base.join("fake").join("ps"), "c1 nextcloud\nc2 immich\n").unwrap();
    env.extend(extra.iter().map(|(k, v)| (*k, v.to_string())));
    let (code, text) = run(&bash, &base, BOOT_SH, &[], &env, &[]);
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    (code, text, log)
}

fn deleted(log: &str) -> Vec<&str> {
    log.lines().filter(|l| l.starts_with("nft delete")).collect()
}

#[test]
fn boot_removes_port_forwards_to_old_container_addresses() {
    if git_bash().is_none() {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    }
    let (code, text, log) = boot_with_rules("boot-stale-dnat", &[("FAKE_RUNNING", "c1\nc2\n")]);
    assert_eq!(code, 0, "{text}");
    let chain = "nft delete rule inet netavark nv_a3e980c3_10_234_0_0_nm24_dnat handle";
    assert_eq!(deleted(&log), [31, 32, 33].map(|h| format!("{chain} {h}")), "{log}");
    assert!(text.contains("konak-boot: removed a stale port forward: nv_a3e980c3_10_234_0_0_nm24_dnat: ip daddr 127.0.0.1 tcp dport 17103 dnat ip to 10.234.0.9:80\n"), "{text}");
    // After the containers started and the reload; the rules are listed before the addresses.
    let at = |p: &str| log.find(p).unwrap_or_else(|| panic!("{p}: {log}"));
    assert!(at("podman start") < at("nft -a list table inet netavark"), "{log}");
    assert!(at("podman network reload --all") < at("nft -a list table inet netavark"), "{log}");
    assert!(at("nft -a list table inet netavark") < at("podman inspect"), "{log}");
    // Every container's address, not only the running ones: a container that is starting has its
    // forward already, and that new rule must never go.
    assert!(log.contains("podman ps -aq
") && !log.contains("podman ps -q
"), "{log}");
}

#[test]
fn boot_keeps_every_forward_when_the_addresses_are_unknown() {
    if git_bash().is_none() {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    }
    let (code, text, log) = boot_with_rules("boot-stale-dnat-ps-fails", &[("FAKE_RUNNING", "c1\n"), ("FAKE_PS_FAIL", "1")]);
    assert_eq!(code, 0, "{text}");
    assert!(deleted(&log).is_empty(), "{log}");
    // No container runs: every forward of a Konak port into 10.234.0.0/16 is stale.
    let (code, text, log) = boot_with_rules("boot-stale-dnat-none", &[]);
    assert_eq!(code, 0, "{text}");
    let chain = "nft delete rule inet netavark nv_a3e980c3_10_234_0_0_nm24_dnat handle";
    assert_eq!(deleted(&log), [31, 32, 33, 40, 41].map(|h| format!("{chain} {h}")), "{log}");
    assert!(!log.contains("podman inspect"), "{log}");
}

/// Item 45.23: the ports konak-boot prunes are the app port block (`catalog::PORT_RANGE`) and the old
/// 47100-47199 block (`catalog::OLD_PORT_RANGE`) an install made before 2026-11-27 keeps, so a PC
/// upgraded from then still loses its stale forwards; the ports just outside each block are never
/// touched. The rules are built from the two ranges, so a changed range fails here until the
/// script's pattern follows it.
#[test]
fn boot_prunes_stale_forwards_of_both_port_blocks_only() {
    if git_bash().is_none() {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    }
    let blocks = [crate::catalog::PORT_RANGE, crate::catalog::OLD_PORT_RANGE];
    let inside: Vec<u16> = blocks.iter().flat_map(|r| [*r.start(), *r.end()]).collect();
    let outside: Vec<u16> = blocks.iter().flat_map(|r| [r.start() - 1, r.end() + 1]).collect();
    let mut rules = String::from("table inet netavark { # handle 7\n\tchain nv_a3e980c3_10_234_0_0_nm24_dnat { # handle 30\n");
    for (i, port) in inside.iter().chain(&outside).enumerate() {
        rules.push_str(&format!("\t\ttcp dport {port} dnat ip to 10.234.0.9:80 # handle {}\n", 100 + i));
    }
    rules.push_str("\t}\n}\n");
    let (code, text, log) = boot_with_these_rules("boot-stale-dnat-blocks", &rules, &[]);
    assert_eq!(code, 0, "{text}");
    let chain = "nft delete rule inet netavark nv_a3e980c3_10_234_0_0_nm24_dnat handle";
    let want: Vec<String> = (0..inside.len()).map(|i| format!("{chain} {}", 100 + i)).collect();
    assert_eq!(deleted(&log), want, "inside {inside:?}, outside {outside:?}: {log}");
}

/// VM16 review I-2: the boot script and its unit are written again at every Konak start, each only
/// when it differs, with a daemon-reload only then; nothing else is touched.
#[test]
fn boot_files_are_refreshed_only_when_they_differ() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "boot-files");
    env.push(("KONAK_LIB", slash(&base.join("lib"))));
    let b64 = |s: &str| {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(s)
    };
    let script = base.join("lib").join("boot.sh");
    let unit = base.join("etc").join("systemd").join("system").join("konak-boot.service");
    // An older Konak's script and unit.
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    std::fs::write(&script, "#!/bin/bash\npodman network reload --all\nexit 0\n").unwrap();
    std::fs::write(&unit, "[Unit]\nDescription=old\n").unwrap();
    let (first, first_text) = run(&bash, &base, BOOT_FILES_SH, &[&b64(BOOT_SH)], &env, &[]);
    let first_log = log(&base);
    let (script_now, unit_now) = (std::fs::read_to_string(&script).unwrap(), std::fs::read_to_string(&unit).unwrap());
    let _ = std::fs::remove_file(base.join("fake.log"));
    let (again, again_text) = run(&bash, &base, BOOT_FILES_SH, &[&b64(BOOT_SH)], &env, &[]);
    let again_log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!((first, again), (0, 0), "{first_text}\n{again_text}");
    assert_eq!(script_now, BOOT_SH);
    assert!(has_line(&unit_now, "ExecStart=/usr/local/lib/konak/boot.sh") && has_line(&unit_now, "RequiresMountsFor=/var/lib/konak/apps"), "{unit_now}");
    assert_eq!(first_text.lines().filter(|l| l.starts_with("refreshed ")).count(), 2, "{first_text}");
    assert!(first_log.contains("systemctl daemon-reload"), "{first_log}");
    assert!(!again_text.contains("refreshed"), "{again_text}");
    assert!(!again_log.contains("daemon-reload"), "{again_log}");
    // Setup writes the same files: engine.sh runs this script too.
    assert!(ENGINE_SH.contains(BOOT_FILES_SH));
}

/// Item 40.3: an uninstall (also one that keeps the data) disables konak-boot.service before it
/// stops the containers, so a later boot of the kept distro starts no app; it leaves a marker.
#[test]
fn an_uninstall_disables_the_boot_unit() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "uninstall-boot-off");
    env.push(("KONAK_LIB", slash(&base.join("lib"))));
    let (code, text) = run(&bash, &base, crate::uninstall::STOP_CONTAINERS_SH, &[], &env, &[]);
    let log = log(&base);
    let marked = base.join("lib").join("boot-disabled-by-uninstall").exists();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    let disable = log.find("systemctl disable konak-boot.service").unwrap_or_else(|| panic!("{log}"));
    assert!(disable < log.find("podman stop --all").unwrap_or_else(|| panic!("{log}")), "{log}");
    assert!(marked, "{text}");
}

/// Item 40.3: the next Konak start (a reinstall that kept the data) enables konak-boot.service
/// again and, when an uninstall had disabled it, starts it now: this boot of the distro ran without
/// it. Without the marker nothing is started.
#[test]
fn a_start_after_a_keep_data_uninstall_starts_the_boot_unit() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "boot-files-after-uninstall");
    env.push(("KONAK_LIB", slash(&base.join("lib"))));
    env.push(("FAKE_BOOT_DISABLED", "1".into()));
    let b64 = |s: &str| {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(s)
    };
    let marker = base.join("lib").join("boot-disabled-by-uninstall");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, "").unwrap();
    let (code, text) = run(&bash, &base, BOOT_FILES_SH, &[&b64(BOOT_SH)], &env, &[]);
    let after_uninstall = log(&base);
    let marker_left = marker.exists();
    let _ = std::fs::remove_file(base.join("fake.log"));
    let (again, again_text) = run(&bash, &base, BOOT_FILES_SH, &[&b64(BOOT_SH)], &env, &[]);
    let plain = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!((code, again), (0, 0), "{text}\n{again_text}");
    assert!(after_uninstall.contains("systemctl enable konak-boot.service"), "{after_uninstall}");
    assert!(after_uninstall.contains("systemctl start --no-block konak-boot.service"), "{after_uninstall}");
    assert!(!marker_left, "the marker goes once used");
    assert!(plain.contains("systemctl enable konak-boot.service") && !plain.contains("systemctl start"), "{plain}");
}

/// VM16 review M-2: `mounts-write ... check` tells whether a write would change the app's units
/// (a unit's text, a missing unit, a unit the spec no longer names) and writes nothing.
#[test]
fn mounts_write_check_only_compares() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, env) = setup(&bash, "storage-mounts-check");
    let spec = b64("FILES\t33\t0770\trw\tE:\\Files\nMEDIA\t0\t0777\tro\tC:\\Media\n");
    let check = |spec: &str| run(&bash, &base, STORAGE_SH, &["mounts-write", "app", spec, "check"], &env, &[]);
    let before = check(&spec);
    let (w, wt) = run(&bash, &base, STORAGE_SH, &["mounts-write", "app", &spec], &env, &[]);
    let units = base.join("etc").join("systemd").join("system");
    let files = std::fs::read_to_string(units.join("konak-mount-app-files.service")).unwrap();
    let _ = std::fs::remove_file(base.join("fake.log"));
    let same = check(&spec);
    let mode = check(&b64("FILES\t33\t0750\trw\tE:\\Files\nMEDIA\t0\t0777\tro\tC:\\Media\n"));
    let dropped = check(&b64("FILES\t33\t0770\trw\tE:\\Files\n"));
    let files_after = std::fs::read_to_string(units.join("konak-mount-app-files.service")).unwrap();
    let media_left = units.join("konak-mount-app-media.service").exists();
    let log = log(&base);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(w, 0, "{wt}");
    assert_eq!(before, (0, "units differ\n".to_string()), "no unit written yet");
    assert_eq!(same, (0, "units same\n".to_string()));
    assert_eq!(mode, (0, "units differ\n".to_string()));
    assert_eq!(dropped, (0, "units differ\n".to_string()));
    assert_eq!(files, files_after, "a check writes nothing");
    assert!(media_left && log.is_empty(), "a check runs no systemctl: {log}");
}
