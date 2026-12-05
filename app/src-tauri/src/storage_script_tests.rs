//! storage.sh under Git for Windows' bash on a temp folder (no distro), with fakes of the btrfs,
//! mount and systemd tools. The fakes keep their state in `<base>/fake`: `mounted` once the mount
//! unit is started, `subvols` one subvolume path per line; every call is logged to `<base>/fake.log`.

use super::*;
use crate::restore::script_tests::{git_bash, run, slash, temp};
use std::path::{Path, PathBuf};
use std::io::Write;
use std::process::{Command, Stdio};

const FAKES: &[(&str, &str)] = &[
    ("modprobe", "echo \"modprobe $*\" >> \"$FAKE_LOG\"\n"),
    ("truncate", "echo \"truncate $*\" >> \"$FAKE_LOG\"\n: > \"${@: -1}\"\n"),
    ("mkfs.btrfs", "echo \"mkfs.btrfs $*\" >> \"$FAKE_LOG\"\n[ -f \"${@: -1}\" ]\n"),
    ("systemctl", "echo \"systemctl $*\" >> \"$FAKE_LOG\"\n[ \"$*\" != 'enable --now var-lib-konak-apps.mount' ] || : > \"$FAKE_STATE/mounted\"\n"),
    ("findmnt", "[ -f \"$FAKE_STATE/mounted\" ] && echo btrfs\n"),
    (
        "btrfs",
        "echo \"btrfs $*\" >> \"$FAKE_LOG\"\ncase \"$1 $2\" in\n  'subvolume create') mkdir \"$3\" && echo \"$3\" >> \"$FAKE_STATE/subvols\" ;;\n  'subvolume show') grep -qxF \"$3\" \"$FAKE_STATE/subvols\" 2>/dev/null ;;\n  'subvolume delete') rm -rf \"$3\"; grep -vxF \"$3\" \"$FAKE_STATE/subvols\" > \"$FAKE_STATE/s.tmp\"; mv \"$FAKE_STATE/s.tmp\" \"$FAKE_STATE/subvols\" ;;\n  *) exit 1 ;;\nesac\n",
    ),
    // Runs the command after `--`, as nsenter does once it entered the namespace.
    ("nsenter", "echo \"nsenter $*\" >> \"$FAKE_LOG\"\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n"),
];

/// The environment for storage.sh in `base`: its root, `/etc`, and the fakes first on PATH.
fn storage_env(base: &Path) -> Vec<(&'static str, String)> {
    let shim = base.join("shim");
    std::fs::create_dir_all(&shim).unwrap();
    for (name, body) in FAKES {
        std::fs::write(shim.join(name), format!("#!/bin/bash\n{body}")).unwrap();
    }
    std::fs::create_dir_all(base.join("fake")).unwrap();
    // Git's bash.exe puts /usr/bin before the inherited PATH, which would let the real `truncate`
    // make a 1 TB file; every bash (also the re-entered one) puts the fakes first itself.
    let first = base.join("path-first.sh");
    std::fs::write(&first, format!("PATH=\"$(cygpath -u '{}'):$PATH\"
", slash(&shim))).unwrap();
    let path = format!("{};{}", shim.display(), std::env::var("PATH").unwrap_or_default());
    vec![
        ("BASH_ENV", slash(&first)),
        ("KONAK_ROOT", slash(&base.join("root"))),
        ("KONAK_ETC", slash(&base.join("etc"))),
        ("FAKE_LOG", slash(&base.join("fake.log"))),
        ("FAKE_STATE", slash(&base.join("fake"))),
        ("PATH", path),
    ]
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

#[test]
fn ensure_creates_store_once() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("storage-create");
    let env = storage_env(&base);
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
}

#[test]
fn ensure_is_idempotent() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("storage-again");
    let env = storage_env(&base);
    let (code1, text1) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let unit1 = std::fs::read_to_string(unit(&base)).unwrap_or_default();
    let (code2, text2) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    let unit2 = std::fs::read_to_string(unit(&base)).unwrap_or_default();
    let log = log(&base);
    let img = base.join("root").join("state.img").is_file();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!((code1, code2), (0, 0), "{text1}\n{text2}");
    assert!(img);
    assert_eq!(count(&log, "truncate "), 1, "the file is made once: {log}");
    assert_eq!(count(&log, "mkfs.btrfs "), 1, "formatted once: {log}");
    assert!(!unit1.is_empty() && unit1 == unit2);
}

#[test]
fn ensure_refuses_legacy_layout() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("storage-legacy");
    let env = storage_env(&base);
    let apps = base.join("root").join("apps");
    // An empty apps folder (left by an earlier step) is not a legacy layout.
    std::fs::create_dir_all(&apps).unwrap();
    let (empty_code, empty_text) = run(&bash, &base, STORAGE_SH, &["ensure"], &env, &[]);
    // An app folder that is not on the store is.
    let base2 = temp("storage-legacy2");
    let env2 = storage_env(&base2);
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
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("legacy layout"), "{text}");
    assert!(kept, "nothing of the old layout is touched");
    assert!(!img2 && !log2.contains("mkfs.btrfs") && !log2.contains("enable"), "{log2}");
}

#[test]
fn app_create_and_delete() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("storage-apps");
    let env = storage_env(&base);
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
}

/// Mounts made in a `wsl -d` shell's own namespace are not seen by systemd or Podman, so the script
/// re-enters PID 1's, both run from a file and fed through stdin (`shell::distro_script`), once.
#[test]
fn runs_in_pid1_mount_namespace() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("storage-ns");
    let mut env = storage_env(&base);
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
