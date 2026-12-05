//! storage.sh under Git for Windows' bash on a temp folder (no distro), with fakes of the btrfs,
//! mount, loop and systemd tools. The fakes keep their state in `<base>/fake`: `mounted` once the
//! mount unit is started (the image is then attached to /dev/loop7), `subvols` one subvolume path
//! per line; every call is logged to `<base>/fake.log`. `FAKE_NO_MOUNT=1` makes the mount unit fail,
//! `FAKE_SOURCE` names another device mounted there. Git's bash cannot make symlinks, so
//! app-delete's symlink rule is not exercised here.

use super::*;
use crate::restore::script_tests::{git_bash, run, slash, temp};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const FAKES: &[(&str, &str)] = &[
    ("modprobe", "echo \"modprobe $*\" >> \"$FAKE_LOG\"\n"),
    ("flock", "exit 0\n"),
    ("truncate", "echo \"truncate $*\" >> \"$FAKE_LOG\"\n: > \"${@: -1}\"\n"),
    ("mkfs.btrfs", "echo \"mkfs.btrfs $*\" >> \"$FAKE_LOG\"\n[ -f \"${@: -1}\" ]\n"),
    (
        "systemctl",
        "echo \"systemctl $*\" >> \"$FAKE_LOG\"\n[ \"$*\" != 'enable --now var-lib-konak-apps.mount' ] || [ -n \"${FAKE_NO_MOUNT:-}\" ] || : > \"$FAKE_STATE/mounted\"\n",
    ),
    ("findmnt", "[ -f \"$FAKE_STATE/mounted\" ] || exit 1\ncase \"$*\" in\n  *FSTYPE*) echo btrfs ;;\n  *SOURCE*) echo \"${FAKE_SOURCE:-/dev/loop7}\" ;;\nesac\n"),
    ("losetup", "[ -f \"$FAKE_STATE/mounted\" ] && echo /dev/loop7\nexit 0\n"),
    (
        "btrfs",
        "echo \"btrfs $*\" >> \"$FAKE_LOG\"\ncase \"$1 $2\" in\n  'subvolume create') mkdir \"$3\" && echo \"$3\" >> \"$FAKE_STATE/subvols\" ;;\n  'subvolume show') grep -qxF \"$3\" \"$FAKE_STATE/subvols\" 2>/dev/null ;;\n  'subvolume delete') rm -rf \"$3\"; grep -vxF \"$3\" \"$FAKE_STATE/subvols\" > \"$FAKE_STATE/s.tmp\"; mv \"$FAKE_STATE/s.tmp\" \"$FAKE_STATE/subvols\" ;;\n  *) exit 1 ;;\nesac\n",
    ),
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
        "Options=loop,noatime",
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
    let (c3, t3) = run(&bash, &base, STORAGE_SH, &["app-create", "immich"], &env, &[]);
    let created = root.join("apps").join("forgejo").is_dir() && root.join("cache").join("forgejo").is_dir();
    // A snapshot of forgejo, as a later update would take it.
    std::fs::create_dir_all(root.join("apps").join("forgejo@pre")).unwrap();
    let subvols = base.join("fake").join("subvols");
    let mut list = std::fs::read_to_string(&subvols).unwrap();
    list.push_str(&format!("{apps}/forgejo@pre\n"));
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
    assert_ne!(early, 0, "{early_text}");
    assert!(!early_dir);
    assert_eq!((c1, c2, c3), (0, 0, 0), "{t1}\n{t2}\n{t3}");
    assert!(created);
    assert_eq!(count(&log, &format!("btrfs subvolume create {apps}/forgejo")), 1, "the second create is a no-op: {log}");
    assert_eq!(d, 0, "{dt}");
    assert!(log.contains(&format!("btrfs subvolume delete {apps}/forgejo\n")) && log.contains(&format!("btrfs subvolume delete {apps}/forgejo@pre\n")), "{log}");
    assert_eq!(left, ["immich"], "the other app is untouched");
    assert!(cache_gone);
    assert_eq!((bad, bad_del), (2, 2), "{bad_text}");
    assert_eq!(unmounted_del, 1, "{unmounted_text}");
    assert!(immich_kept);
    assert_eq!(count(&log, &format!("btrfs subvolume delete {apps}/immich")), 0, "{log}");
}

/// Mounts made in a `wsl -d` shell's own namespace are not seen by systemd or Podman, so the script
/// re-enters PID 1's, both run from a file and fed through stdin (`shell::distro_script`), once.
#[test]
fn runs_in_pid1_mount_namespace() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let (base, mut env) = setup(&bash, "storage-ns");
    // Two different namespaces: `self` and PID 1 point at different files.
    let proc_dir = base.join("proc");
    for p in ["self", "1"] {
        std::fs::create_dir_all(proc_dir.join(p).join("ns")).unwrap();
        std::fs::write(proc_dir.join(p).join("ns").join("mnt"), p).unwrap();
    }
    env.push(("KONAK_PROC", slash(&proc_dir)));
    let (code, text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let from_file = log(&base);
    std::fs::remove_file(base.join("fake.log")).unwrap();
    let mut cmd = Command::new(&bash);
    cmd.args(["-s", "--", "app-create", "forgejo"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in &env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    // bash may exit before reading the end of the script; a closed pipe is not a failure here.
    let _ = child.stdin.take().unwrap().write_all(STORAGE_SH.replace("\r\n", "\n").as_bytes());
    let out = child.wait_with_output().unwrap();
    let from_stdin = log(&base);
    let created = base.join("root").join("apps").join("forgejo").is_dir();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert_eq!(count(&from_file, "nsenter --target 1 --mount -- bash "), 1, "{from_file}");
    assert!(from_file.contains("mkfs.btrfs"), "the work ran after the re-entry: {from_file}");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(count(&from_stdin, "nsenter --target 1 --mount -- bash -s -- app-create forgejo"), 1, "{from_stdin}");
    assert!(created && from_stdin.contains("btrfs subvolume create"), "{from_stdin}");
}
