//! The restore and install scripts run under Git for Windows' bash on a temp folder (no distro).
//! Git's bash cannot make symlinks, device nodes or setuid files, so those cases run only in
//! `extract_refuses_links_devices_and_setuid_in_a_distro`, in a throwaway distro.

use super::*;
use std::process::{Command, Stdio};

/// Git for Windows' bash, never System32's bash.exe (that one is WSL); `None` when Git is not
/// installed, and the script tests then skip (`skip_or_fail`: in CI, or with
/// `KONAK_REQUIRE_SCRIPT_TESTS=1`, a missing bash fails the test instead). `KONAK_TEST_BASH`
/// overrides the path.
pub(crate) fn git_bash() -> Option<PathBuf> {
    let p = std::env::var_os("KONAK_TEST_BASH").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files\Git\bin\bash.exe"));
    let low = p.to_string_lossy().to_lowercase();
    assert!(!low.contains("system32") && !low.contains("windowsapps"), "{low} is WSL's bash");
    let found = p.is_file();
    if !found {
        skip_or_fail(&format!("no Git for Windows bash at {low}"));
    }
    found.then_some(p)
}

/// Whether a test that misses a tool (Git's bash, a LAN IP) must fail instead of skipping:
/// `KONAK_REQUIRE_SCRIPT_TESTS=1`, or any CI (`CI` set and not "false"), where a skip would let a
/// mutation the test kills survive with the suite green.
fn tool_required(require: Option<&str>, ci: Option<&str>) -> bool {
    require == Some("1") || ci.is_some_and(|v| !v.is_empty() && v != "false")
}

/// A test that misses `what` skips, loudly; fails where it must run (`tool_required`).
pub(crate) fn skip_or_fail(what: &str) {
    let required = tool_required(std::env::var("KONAK_REQUIRE_SCRIPT_TESTS").ok().as_deref(), std::env::var("CI").ok().as_deref());
    assert!(!required, "{what}, and this test must run here (CI or KONAK_REQUIRE_SCRIPT_TESTS=1)");
    eprintln!("SKIPPED: {what}");
}

#[test]
fn a_missing_test_tool_fails_in_ci() {
    assert!(!tool_required(None, None));
    assert!(tool_required(Some("1"), None));
    assert!(tool_required(None, Some("true")) && tool_required(None, Some("1")));
    assert!(!tool_required(None, Some("false")) && !tool_required(None, Some("")) && !tool_required(Some("0"), None));
}

pub(crate) fn slash(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// A `BASH_ENV` entry for app-install.sh: fakes of timedatectl and readlink first on PATH, both
/// knowing no time zone, so it writes `KONAK_TZ=UTC` whatever the host has, and a `flock` that
/// always gets the app's lock (Git's bash has none), with the lock files in `<base>/run`. (Git's
/// bash.exe puts /usr/bin before the inherited PATH, so PATH is set inside each bash.)
pub(crate) fn install_fakes(base: &Path) -> (&'static str, String) {
    let shim = base.join("tz-shim");
    std::fs::create_dir_all(&shim).unwrap();
    for tool in ["timedatectl", "readlink"] {
        std::fs::write(shim.join(tool), "#!/bin/bash\nexit 1\n").unwrap();
    }
    std::fs::write(shim.join("flock"), "#!/bin/bash\nexit 0\n").unwrap();
    std::fs::create_dir_all(base.join("run")).unwrap();
    let first = base.join("tz-first.sh");
    std::fs::write(&first, format!("PATH=\"$(cygpath -u '{}'):$PATH\"\nexport KONAK_RUN_DIR='{}'\n", slash(&shim), slash(&base.join("run")))).unwrap();
    ("BASH_ENV", slash(&first))
}

/// Runs `script` with `args`, `stdin` as its input and `env`; the exit code and the output.
pub(crate) fn run(bash: &Path, dir: &Path, script: &str, args: &[&str], env: &[(&str, String)], stdin: &[u8]) -> (i32, String) {
    let file = dir.join("script.sh");
    std::fs::write(&file, script.replace("\r\n", "\n")).unwrap();
    let mut cmd = Command::new(bash);
    cmd.arg(slash(&file)).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let data = stdin.to_vec();
    let feeder = std::thread::spawn(move || {
        let _ = input.write_all(&data);
    });
    let out = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    (out.status.code().unwrap_or(-1), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

enum M<'a> {
    Dir(&'a str),
    File(&'a str, &'a [u8]),
    Fifo(&'a str),
    Link(&'a str, &'a str),
}

fn archive(members: &[M]) -> Vec<u8> {
    let mut b = tar::Builder::new(vec![]);
    for m in members {
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o755);
        let (path, data): (&str, &[u8]) = match m {
            M::Dir(p) => {
                h.set_entry_type(tar::EntryType::Directory);
                (p, b"")
            }
            M::File(p, d) => {
                h.set_entry_type(tar::EntryType::Regular);
                (p, d)
            }
            M::Fifo(p) => {
                h.set_entry_type(tar::EntryType::Fifo);
                (p, b"")
            }
            M::Link(p, target) => {
                h.set_entry_type(tar::EntryType::Link);
                h.set_link_name(target).unwrap();
                (p, b"")
            }
        };
        h.set_size(data.len() as u64);
        b.append_data(&mut h, path, data).unwrap();
    }
    b.into_inner().unwrap()
}

pub(crate) fn temp(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("konak-script-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    // The long form: a runner's TEMP is an 8.3 short path (RUNNER~1), but the scripts compare it
    // with what `readlink /proc/<pid>/fd/N` reports, which is always the long form.
    let long = std::fs::canonicalize(&base).unwrap();
    match long.to_string_lossy().strip_prefix(r"\\?\") {
        Some(plain) => PathBuf::from(plain),
        None => long,
    }
}

/// The environment for app-restore.sh in `base`: its root and run folders, and a `flock` that
/// always gets the lock (Git's bash has none; the lock itself is tested in the distro test).
fn restore_env(base: &Path) -> Vec<(&'static str, String)> {
    let shim = base.join("shim");
    std::fs::create_dir_all(&shim).unwrap();
    std::fs::write(shim.join("flock"), "#!/bin/sh\nexit 0\n").unwrap();
    // The state store is mounted at the apps folder (and only there) unless FAKE_NO_STORE is set.
    // FAKE_RO: the store is mounted read-only.
    std::fs::write(shim.join("findmnt"), "#!/bin/sh\n[ -z \"$FAKE_NO_STORE\" ] || exit 1\ncase \"$*\" in *OPTIONS*\"--mountpoint $KONAK_ROOT/apps\") if [ -n \"$FAKE_RO\" ]; then echo ro,noatime; else echo rw,noatime; fi ;; *\"--mountpoint $KONAK_ROOT/apps\") echo btrfs ;; *) exit 1 ;; esac\n").unwrap();
    // btrfs: a subvolume is a folder listed in `<base>/subvols`; every call is logged to
    // `<base>/btrfs.log`. `list -o` names the subvolumes right inside one (as paths in the store),
    // and `delete` refuses one that holds another, as btrfs does.
    std::fs::write(
        shim.join("btrfs"),
        r#"#!/bin/bash
b="$KONAK_ROOT/.."
echo "btrfs $*" >> "$b/btrfs.log"
case "$1 $2" in
  'subvolume create') mkdir "$3" && echo "$3" >> "$b/subvols" ;;
  'subvolume show') grep -qxF "$3" "$b/subvols" 2>/dev/null ;;
  'subvolume list')
    p="${@: -1}"
    while IFS= read -r q; do
      [[ "$q" == "$p"/* ]] || continue
      mid=0
      while IFS= read -r o; do if [[ "$o" == "$p"/* && "$q" == "$o"/* ]]; then mid=1; fi; done < "$b/subvols"
      [ $mid = 1 ] || echo "ID 300 gen 9 top level 256 path ${q#"$KONAK_ROOT/apps/"}"
    done < "$b/subvols" 2>/dev/null ;;
  'subvolume delete')
    while IFS= read -r q; do [[ "$q" != "$3"/* ]] || { echo "ERROR: Could not destroy subvolume: Directory not empty" >&2; exit 1; }; done < "$b/subvols" 2>/dev/null
    rm -rf "$3"
    grep -vxF "$3" "$b/subvols" > "$b/s.tmp" 2>/dev/null; /usr/bin/mv "$b/s.tmp" "$b/subvols" ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    std::fs::create_dir_all(base.join("run")).unwrap();
    let path = format!("{};{}", shim.display(), std::env::var("PATH").unwrap_or_default());
    vec![("KONAK_ROOT", slash(&base.join("root"))), ("KONAK_RUN_DIR", slash(&base.join("run"))), ("PATH", path)]
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default();
    v.sort();
    v
}

/// `restore_env` plus fakes of `podman` (volumes are the folders in `<base>/vols`, all labelled
/// with the app's project; `FAKE_FAIL` names one whose inspect fails) and `docker-compose` (logs its
/// arguments and `COMPOSE_FILE`); both log to `<base>/fake.log`.
fn fake_env(base: &Path, fail: &str) -> Vec<(&'static str, String)> {
    let shim = base.join("shim");
    std::fs::create_dir_all(base.join("vols")).unwrap();
    let mut env = restore_env(base);
    std::fs::write(
        shim.join("podman"),
        "#!/bin/bash\ncase \"$1 $2\" in\n  'volume ls') ls -1 \"$FAKE_VOLS\" ;;\n  'volume inspect') [ \"$3\" != \"$FAKE_FAIL\" ] || exit 1; echo \"$FAKE_VOLS/$3\" ;;\n  'volume rm') rm -rf \"$FAKE_VOLS/$4\"; echo \"volume rm $4\" >> \"$FAKE_LOG\" ;;\n  'volume exists') [ -d \"$FAKE_VOLS/$3\" ] ;;\nesac\n",
    )
    .unwrap();
    std::fs::write(shim.join("docker-compose"), "#!/bin/bash\necho \"docker-compose $* (COMPOSE_FILE=${COMPOSE_FILE-unset})\" >> \"$FAKE_LOG\"\n").unwrap();
    env.extend([("FAKE_VOLS", slash(&base.join("vols"))), ("FAKE_LOG", slash(&base.join("fake.log"))), ("FAKE_FAIL", fail.to_string()), ("COMPOSE_FILE", "compose.override.yml".to_string())]);
    env
}

fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
}

/// Every file under `dir` with its content, `/`-separated.
fn tree(dir: &Path) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((slash(p.strip_prefix(dir).unwrap()), std::fs::read_to_string(&p).unwrap_or_default()));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn a_rollback_after_an_interrupted_aside_keeps_every_volume_it_had_not_moved() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("aside-cut");
    let env = fake_env(&base, "nextcloud_b");
    let (vols, app) = (base.join("vols"), base.join("root").join("apps").join("nextcloud"));
    let before = [("nextcloud_a/a.txt", "a"), ("nextcloud_b/files/user.txt", "user files"), ("nextcloud_c/c.txt", "c")];
    write_tree(&vols, &before);
    write_tree(&app, &[("compose.yml", "services: {}"), (".env", "A=1"), ("compose.override.yml", "hostile")]);
    // `aside` stops at the second volume (its inspect fails), after it moved the first one.
    let (aside_code, aside_text) = run(&bash, &base, RESTORE_SH, &["aside", "nextcloud"], &env, &[]);
    let vaside = base.join("root").join("apps").join("nextcloud.before-restore-volumes");
    let record = std::fs::read_to_string(vaside.join(".volumes")).unwrap_or_default();
    let (code, text) = run(&bash, &base, RESTORE_SH, &["rollback", "nextcloud", "1"], &env, &[]);
    let after = tree(&vols);
    let app_back = names(&app);
    let log = std::fs::read_to_string(base.join("fake.log")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&base);
    assert_ne!(aside_code, 0, "{aside_text}");
    assert_eq!(record, "nextcloud_a\nnextcloud_b\nnextcloud_c\n", "recorded before anything moved");
    assert_eq!(code, 0, "{text}");
    let want: Vec<(String, String)> = before.iter().map(|(p, b)| (p.to_string(), b.to_string())).collect();
    assert_eq!(after, want, "no volume removed, the moved one put back");
    assert_eq!(app_back, [".env", "compose.override.yml", "compose.yml"]);
    assert!(!log.contains("volume rm"), "{log}");
    // Only the catalog's file, whatever the folder or the environment holds.
    assert!(log.contains("docker-compose -f compose.yml -p nextcloud down") && log.contains("COMPOSE_FILE=unset") && !log.contains("COMPOSE_FILE=compose"), "{log}");
}

#[test]
fn a_rollback_removes_only_volumes_the_restore_made_and_refuses_without_the_record() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("aside-full");
    let env = fake_env(&base, "-");
    let vols = base.join("vols");
    write_tree(&vols, &[("nextcloud_db/pg.txt", "old db"), ("nextcloud_nextcloud/f.txt", "old files")]);
    let (code, text) = run(&bash, &base, RESTORE_SH, &["aside", "nextcloud"], &env, &[]);
    assert_eq!(code, 0, "{text}");
    // The restore imports into the recorded volumes and makes one the app did not have.
    write_tree(&vols, &[("nextcloud_db/new.txt", "restored db"), ("nextcloud_extra/x.txt", "restored")]);
    let (code, text) = run(&bash, &base, RESTORE_SH, &["rollback", "nextcloud", "1"], &env, &[]);
    let after = tree(&vols);
    let apps_left = names(&base.join("root").join("apps"));
    // A set-aside folder without the record (an older Konak's): nothing is changed.
    let vaside = base.join("root").join("apps").join("nextcloud.before-restore-volumes");
    write_tree(&vaside, &[("nextcloud_db/pg.txt", "old db")]);
    write_tree(&vols, &[("nextcloud_new/n.txt", "restored")]);
    let (code2, text2) = run(&bash, &base, RESTORE_SH, &["rollback", "nextcloud", "1"], &env, &[]);
    let after2 = tree(&vols);
    let kept = vaside.join("nextcloud_db").join("pg.txt").is_file();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    let s = |v: &[(&str, &str)]| v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
    assert_eq!(after, s(&[("nextcloud_db/pg.txt", "old db"), ("nextcloud_nextcloud/f.txt", "old files")]));
    assert!(apps_left.is_empty(), "{apps_left:?}");
    assert_eq!(code2, 7, "{text2}");
    assert!(text2.contains("no record of the app's volumes"), "{text2}");
    assert!(after2.iter().any(|(p, _)| p == "nextcloud_new/n.txt") && kept);
}

#[test]
fn a_rollback_of_a_half_moved_volume_never_empties_it() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    // What a power cut in the middle of `aside`'s move leaves: part of the volume set aside, the
    // rest still in it, no `.complete`.
    let base = temp("aside-half");
    let env = fake_env(&base, "-");
    let vols = base.join("vols");
    let vaside = base.join("root").join("apps").join("nextcloud.before-restore-volumes");
    write_tree(&vols, &[("nextcloud_nextcloud/b.txt", "not moved yet")]);
    write_tree(&vaside, &[(".volumes", "nextcloud_nextcloud\n"), (".no-folder", ""), ("nextcloud_nextcloud/a.txt", "moved")]);
    let (code, text) = run(&bash, &base, RESTORE_SH, &["rollback", "nextcloud", "1"], &env, &[]);
    let after = tree(&vols);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert_eq!(after, [("nextcloud_nextcloud/a.txt".to_string(), "moved".to_string()), ("nextcloud_nextcloud/b.txt".to_string(), "not moved yet".to_string())]);
}

#[test]
fn a_rollback_cut_off_while_moving_back_never_empties_the_volume_again() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    // `aside` completed and the restore imported its data; the rollback's move back is cut after the
    // first entry (a fake `mv`), then the rollback runs again at the next start.
    let base = temp("rollback-twice");
    let mut env = fake_env(&base, "-");
    std::fs::write(base.join("shim").join("mv"), "#!/bin/bash
if [ \"$FAKE_MV_CUT\" = 1 ] && [ \"$1\" = -t ]; then /usr/bin/mv -t \"$2\" \"$3\"; exit 1; fi
exec /usr/bin/mv \"$@\"
").unwrap();
    let vols = base.join("vols");
    let vaside = base.join("root").join("apps").join("nextcloud.before-restore-volumes");
    write_tree(&vols, &[("nextcloud_db/restored.txt", "restored")]);
    write_tree(&vaside, &[(".volumes", "nextcloud_db
"), (".no-folder", ""), (".complete", ""), ("nextcloud_db/a.txt", "old a"), ("nextcloud_db/b.txt", "old b")]);
    // Git's bash puts /usr/bin first; BASH_ENV runs before the script and puts the fake `mv` first.
    std::fs::write(base.join("bash_env"), format!("export PATH=\"$(cygpath -u '{}'):$PATH\"
", slash(&base.join("shim")))).unwrap();
    env.push(("BASH_ENV", slash(&base.join("bash_env"))));
    env.push(("FAKE_MV_CUT", "1".into()));
    let (code1, text1) = run(&bash, &base, RESTORE_SH, &["rollback", "nextcloud", "1"], &env, &[]);
    let half = tree(&vols);
    env.pop();
    let (code2, text2) = run(&bash, &base, RESTORE_SH, &["rollback", "nextcloud", "1"], &env, &[]);
    let after = tree(&vols);
    let vaside_left = vaside.exists();
    let _ = std::fs::remove_dir_all(&base);
    assert_ne!(code1, 0, "the first run is cut: {text1}");
    assert_eq!(half.len(), 1, "one entry was moved back before the cut: {half:?}");
    assert_eq!(code2, 0, "{text2}");
    assert_eq!(after, [("nextcloud_db/a.txt".to_string(), "old a".to_string()), ("nextcloud_db/b.txt".to_string(), "old b".to_string())], "both halves of the old data");
    assert!(!vaside_left);
}

#[test]
fn aside_keeps_a_volume_the_backup_has_no_data_for() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("aside-keep");
    let env = fake_env(&base, "-");
    let vols = base.join("vols");
    let vaside = base.join("root").join("apps").join("nextcloud.before-restore-volumes");
    write_tree(&vols, &[("nextcloud_db/pg.txt", "old db"), ("nextcloud_nextcloud/user.txt", "user files")]);
    let (code, text) = run(&bash, &base, RESTORE_SH, &["aside", "nextcloud", "nextcloud_nextcloud"], &env, &[]);
    let set_aside = tree(&vaside);
    let in_place = tree(&vols);
    // A rollback leaves the kept volume as it is; a commit too.
    let (rcode, rtext) = run(&bash, &base, RESTORE_SH, &["rollback", "nextcloud", "1"], &env, &[]);
    let rolled = tree(&vols);
    let (bad, _) = run(&bash, &base, RESTORE_SH, &["aside", "nextcloud", "../x"], &env, &[]);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    let s = |v: &[(&str, &str)]| v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
    assert_eq!(set_aside, s(&[(".complete", ""), (".no-folder", ""), (".volumes", "nextcloud_db
nextcloud_nextcloud
"), ("nextcloud_db/pg.txt", "old db")]));
    assert_eq!(in_place, s(&[("nextcloud_nextcloud/user.txt", "user files")]), "the kept volume is not moved");
    assert_eq!(rcode, 0, "{rtext}");
    assert_eq!(rolled, s(&[("nextcloud_db/pg.txt", "old db"), ("nextcloud_nextcloud/user.txt", "user files")]));
    assert_eq!(bad, 2, "kept names are checked like volume names");
}

/// Every docker-compose call Konak makes names compose.yml (`-f`), with `COMPOSE_FILE` unset:
/// without `-f`, docker-compose prefers a compose.yaml and merges a compose.override.yml.
#[test]
fn every_compose_call_names_the_rendered_compose_yml() {
    let scripts = [
        ("app-install.sh", include_str!("../scripts/app-install.sh").to_string()),
        ("app-remove.sh", include_str!("../scripts/app-remove.sh").to_string()),
        ("app-restore.sh", RESTORE_SH.to_string()),
        ("apps::compose", crate::apps::compose_script("logs")),
    ];
    for (name, text) in &scripts {
        let calls: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.starts_with('#') && l.contains("docker-compose ")).collect();
        assert!(!calls.is_empty(), "{name}");
        for c in &calls {
            assert!(c.contains("docker-compose -f compose.yml -p ") || c.starts_with("(cd / && docker-compose -p "), "{name}: {c}");
        }
        let unset = text.find("unset COMPOSE_FILE COMPOSE_PATH_SEPARATOR").unwrap_or(usize::MAX);
        assert!(unset < text.find(calls[0]).unwrap(), "{name}: COMPOSE_FILE unset first");
    }
}

/// entry-rule.sh's test of a link's target, on text only: relative, no more `../` than folders
/// above the link inside the app folder, then plain names; never at the top. Nextcloud's
/// `*.js.map.license -> *.js.license` passes.
#[test]
fn which_links_stay_inside_the_app_folder() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let cases: &[(&str, &str, bool)] = &[
        ("html/apps/files/js/main.js.map.license", "main.js.license", true),
        ("data/current", "v2", true),
        ("a/b/c", "../x", true),
        ("a/b/c", "../../x", true),
        ("a/b/c", "../../../x", false),
        ("a/b/c", "..", true),
        ("a/b/c", "../..", true),
        ("a/b/c", "../../..", false),
        ("a/b", "/etc/passwd", false),
        ("a/b", "x/../../y", false),
        ("a/b", "./x", false),
        ("a/b", "x/./y", false),
        ("a/b", "x//y", false),
        ("a/b", "", false),
        ("top", "a", false),
        ("a/b", "sub/dir/file", true),
    ];
    let base = temp("link-rule");
    let mut script = String::from(include_str!("../scripts/entry-rule.sh"));
    for (p, t, _) in cases {
        script.push_str(&format!("if link_inside '{p}' '{t}'; then echo yes; else echo no; fi\n"));
    }
    let (code, out) = run(&bash, &base, &script, &[], &[], b"");
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{out}");
    let got: Vec<&str> = out.lines().collect();
    for ((p, t, want), g) in cases.iter().zip(&got) {
        assert_eq!(*g == "yes", *want, "{p} -> {t}");
    }
    assert_eq!(got.len(), cases.len(), "{out}");
}

/// The extract rules Git's bash cannot exercise (symlinks, devices, setuid, xattrs), pinned as text;
/// `extract_refuses_links_devices_and_setuid_in_a_distro` runs them. Each must be a whole line of
/// its own, so a rule commented out (or merged into another line) fails here.
#[test]
fn the_extract_rules_stay_in_the_script() {
    for rule in [
        "members=$(tar -C \"$staging\" --no-overwrite-dir --numeric-owner --xattrs --xattrs-include='user.*' --acls -xpvf - | wc -l)",
        "[ \"$members\" -gt 0 ] || { echo \"the archive holds nothing\" >&2; exit 4; }",
        "bad=$(not_app_entries \"$staging/$id\" | tr '\\0' '\\n')",
        "bad=$(find \"$staging/$id\" -type f -links +1 -printf '%i %n\\n' </dev/null | sort | uniq -c | awk '$1 != $3 { print $2; exit }')",
        "find \"$staging/$id\" -type f -perm /6000 -exec chmod ug-s {} + </dev/null",
        "[ -d \"$dir\" ] && [ ! -L \"$dir\" ] && [ -z \"$(ls -A -- \"$dir\")\" ] || { echo \"$dir is not the empty app folder storage.sh app-create makes\" >&2; exit 3; }",
    ] {
        assert!(RESTORE_SH.lines().any(|l| l.trim() == rule), "not a line of its own: {rule}");
    }
}

#[test]
fn extract_keeps_files_and_folders_and_refuses_the_rest() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let good: &[M] = &[
        M::Dir("forgejo"),
        M::File("forgejo/compose.yml", b"services: {}\n"),
        M::File("forgejo/.env", b"A=1\n"),
        // What an interrupted install leaves: dropped with the archive's compose.yml.
        M::File("forgejo/.env.new", b"B=2\n"),
        M::File("forgejo/.compose.yml.Ab12Cd", b"services: {}\n"),
        M::File("forgejo/.env.Xy34Zw", b"C=3\n"),
        M::Dir("forgejo/forgejo"),
        M::File("forgejo/forgejo/a", b"data"),
        // A hard link between two files of the folder is fine.
        M::Link("forgejo/forgejo/b", "forgejo/forgejo/a"),
        // Below a bind source anything goes (the app's own data).
        M::File("forgejo/forgejo/compose.override.yml", b"x"),
    ];
    let hostile = |name: &'static str| -> Vec<M<'static>> { vec![M::Dir("forgejo"), M::File("forgejo/compose.yml", b"services: {}\n"), M::File(name, b"services: { app: { privileged: true } }\n")] };
    let (override_yml, compose_yaml, docker_compose, other) = (hostile("forgejo/compose.override.yml"), hostile("forgejo/compose.yaml"), hostile("forgejo/docker-compose.yml"), hostile("forgejo/notes.txt"));
    let cases: [(&str, &[M], i32, &str); 9] = [
        ("good", good, 0, "extracted"),
        ("fifo", &[M::Dir("forgejo"), M::Fifo("forgejo/pipe")], 4, "something other than files, folders and links: forgejo/pipe"),
        ("compose-dir", &[M::Dir("forgejo"), M::Dir("forgejo/compose.yml")], 4, "compose.yml is not a regular file"),
        ("bind-file", &[M::Dir("forgejo"), M::File("forgejo/forgejo", b"x")], 4, "forgejo is not a folder"),
        ("two-folders", &[M::Dir("forgejo"), M::Dir("other")], 4, "does not hold just the folder forgejo/"),
        // docker-compose would merge these on top of, or take them over, the catalog's compose.yml.
        ("override", &override_yml, 4, "holds compose.override.yml, which is not part of a Konak app folder"),
        ("compose-yaml", &compose_yaml, 4, "holds compose.yaml, which is not part of a Konak app folder"),
        ("docker-compose", &docker_compose, 4, "holds docker-compose.yml, which is not part of a Konak app folder"),
        ("other-name", &other, 4, "holds notes.txt, which is not part of a Konak app folder"),
    ];
    for (tag, members, want_code, want_text) in cases {
        let base = temp(&format!("extract-{tag}"));
        let root = base.join("root");
        // The app's subvolume, made by storage.sh app-create before the extract.
        std::fs::create_dir_all(root.join("apps").join("forgejo")).unwrap();
        let (code, text) = run(&bash, &base, RESTORE_SH, &["extract", "forgejo", "forgejo"], &restore_env(&base), &archive(members));
        let dir = root.join("apps").join("forgejo");
        let placed = !names(&dir).is_empty();
        let staging_left = root.join("apps").join(".staging-forgejo").exists() || root.join("restore-staging").exists();
        let b = std::fs::read(dir.join("forgejo").join("b")).ok();
        let top = if placed { names(&dir) } else { vec![] };
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(code, want_code, "{tag}: {text}");
        assert!(text.contains(want_text), "{tag}: {text}");
        assert_eq!(placed, want_code == 0, "{tag}: the folder's content is moved into place only when it passes");
        assert!(!staging_left, "{tag}: no staging folder is left");
        if want_code == 0 {
            assert_eq!(b.as_deref(), Some(&b"data"[..]));
            assert_eq!(top, [".env", "forgejo"], "the archive's compose.yml and install leftovers are dropped");
        }
    }
    // A hard link to a file outside the folder is never placed (GNU tar refuses such targets).
    for (tag, target) in [("link-up", "forgejo/../../outside/victim"), ("link-abs", "/outside/victim")] {
        let base = temp(&format!("extract-{tag}"));
        std::fs::create_dir_all(base.join("outside")).unwrap();
        std::fs::write(base.join("outside").join("victim"), b"victim").unwrap();
        let members = [M::Dir("forgejo"), M::Dir("forgejo/forgejo"), M::Link("forgejo/forgejo/b", target)];
        std::fs::create_dir_all(base.join("root").join("apps").join("forgejo")).unwrap();
        let (code, text) = run(&bash, &base, RESTORE_SH, &["extract", "forgejo", "forgejo"], &restore_env(&base), &archive(&members));
        let placed = !names(&base.join("root").join("apps").join("forgejo")).is_empty();
        let _ = std::fs::remove_dir_all(&base);
        assert_ne!(code, 0, "{tag}: {text}");
        assert!(!placed, "{tag}: {text}");
    }
    // Without the app's (empty) subvolume nothing is extracted: no plain folder is made, and an app
    // folder that holds anything is never extracted into.
    let good_archive = archive(good);
    for (tag, prepare) in [("no-subvolume", None), ("not-empty", Some("left.txt"))] {
        let base = temp(&format!("extract-{tag}"));
        let dir = base.join("root").join("apps").join("forgejo");
        if let Some(f) = prepare {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(f), "x").unwrap();
        }
        let (code, text) = run(&bash, &base, RESTORE_SH, &["extract", "forgejo", "forgejo"], &restore_env(&base), &good_archive);
        let after = names(&dir);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(code, 3, "{tag}: {text}");
        assert!(text.contains("is not the empty app folder storage.sh app-create makes"), "{tag}: {text}");
        assert_eq!(after, prepare.map(|f| vec![f.to_string()]).unwrap_or_default(), "{tag}");
    }
    // State folder names are checked like volume names.
    let base = temp("extract-badbind");
    let (code, text) = run(&bash, &base, RESTORE_SH, &["extract", "forgejo", "../x"], &restore_env(&base), &[]);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 2, "{text}");
}

/// The extract stages in a subvolume inside the state store (`apps/.staging-<id>/<id>`), never on
/// the distro's ext4, and puts it in place with one rename: the app's data is written once. A fake
/// `mv` (first on PATH through BASH_ENV) logs every move.
#[test]
fn extract_stages_inside_the_store() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("extract-in-store");
    let mut env = restore_env(&base);
    std::fs::write(base.join("shim").join("mv"), "#!/bin/bash\necho \"mv $*\" >> \"$KONAK_ROOT/../mv.log\"\nexec /usr/bin/mv \"$@\"\n").unwrap();
    std::fs::write(base.join("bash_env"), format!("export PATH=\"$(cygpath -u '{}'):$PATH\"\n", slash(&base.join("shim")))).unwrap();
    env.push(("BASH_ENV", slash(&base.join("bash_env"))));
    let apps = base.join("root").join("apps");
    // The app's subvolume, made by storage.sh app-create before the extract.
    std::fs::create_dir_all(apps.join("forgejo")).unwrap();
    std::fs::write(base.join("subvols"), format!("{}/forgejo\n", slash(&apps))).unwrap();
    let tar = archive(&[M::Dir("forgejo"), M::File("forgejo/.env", b"A=1\n"), M::Dir("forgejo/forgejo"), M::File("forgejo/forgejo/a", b"data")]);
    let (code, text) = run(&bash, &base, RESTORE_SH, &["extract", "forgejo", "forgejo"], &env, &tar);
    let btrfs = std::fs::read_to_string(base.join("btrfs.log")).unwrap_or_default();
    let mv = std::fs::read_to_string(base.join("mv.log")).unwrap_or_default();
    let placed = tree(&apps.join("forgejo"));
    let left = names(&apps);
    let outer = base.join("root").join("restore-staging").exists();
    let _ = std::fs::remove_dir_all(&base);
    let a = slash(&apps);
    assert_eq!(code, 0, "{text}");
    assert!(btrfs.contains(&format!("btrfs subvolume create {a}/.staging-forgejo/forgejo\n")), "{btrfs}");
    assert!(btrfs.contains(&format!("btrfs subvolume delete {a}/forgejo\n")), "the app's empty subvolume makes way: {btrfs}");
    assert!(!btrfs.contains("restore-staging") && !mv.contains("restore-staging") && !outer, "{btrfs}{mv}");
    assert_eq!(mv, format!("mv -T {a}/.staging-forgejo/forgejo {a}/forgejo\n"), "one rename within apps/");
    assert_eq!(placed, [(".env".to_string(), "A=1\n".to_string()), ("forgejo/a".to_string(), "data".to_string())]);
    assert_eq!(left, ["forgejo"], "no staging folder is left");
}

/// An archive without a single member (cut off, or written by something else) is refused: the
/// staging subvolume alone would pass for an empty app folder.
#[test]
fn an_archive_without_members_is_refused() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("extract-empty");
    let apps = base.join("root").join("apps");
    std::fs::create_dir_all(apps.join("forgejo")).unwrap();
    let (code, text) = run(&bash, &base, RESTORE_SH, &["extract", "forgejo", "forgejo"], &restore_env(&base), &archive(&[]));
    let left = (names(&apps), names(&apps.join("forgejo")));
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 4, "{text}");
    assert!(text.contains("the archive holds nothing"), "{text}");
    assert_eq!(left, (vec!["forgejo".to_string()], vec![]), "the staging folder is gone, the app's subvolume untouched");
}

/// A refused extract deletes its staging subvolume, and the app's empty subvolume stays as it was.
#[test]
fn a_failed_extract_removes_its_staging_subvolume() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("extract-in-store-fails");
    let apps = base.join("root").join("apps");
    std::fs::create_dir_all(apps.join("forgejo")).unwrap();
    let tar = archive(&[M::Dir("forgejo"), M::File("forgejo/notes.txt", b"x")]);
    let (code, text) = run(&bash, &base, RESTORE_SH, &["extract", "forgejo", "forgejo"], &restore_env(&base), &tar);
    let btrfs = std::fs::read_to_string(base.join("btrfs.log")).unwrap_or_default();
    let left = (names(&apps), names(&apps.join("forgejo")));
    let _ = std::fs::remove_dir_all(&base);
    let a = slash(&apps);
    assert_eq!(code, 4, "{text}");
    assert!(btrfs.contains(&format!("btrfs subvolume delete {a}/.staging-forgejo/forgejo\n")), "{btrfs}");
    assert_eq!(left, (vec!["forgejo".to_string()], vec![]), "the staging folder is gone, the app's subvolume untouched");
}

/// A backup of a real catalog app's folder, made the way a backup reads it (`FOLDER_SH` over the
/// layout app-install.sh leaves: `.env`, `compose.yml` and the state folders), is extracted with the
/// arguments Konak passes (`Manifest::state_dirs`). Without them it is refused: the extract is told
/// the folders its top may hold.
#[test]
fn extract_takes_the_backup_of_every_catalog_apps_folder() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    for m in catalog::all() {
        let id = m.id();
        let base = temp(&format!("extract-layout-{id}"));
        // The app's folder as an install leaves it, in its own root, as a backup's snapshot of it.
        let src = base.join("src");
        let app = src.join("apps").join(format!("{id}@backup-1"));
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join(".env"), "A=1\n").unwrap();
        std::fs::write(app.join("compose.yml"), "services: {}\n").unwrap();
        let mut files = vec![];
        for s in m.storage().values() {
            if let catalog::Storage::State { path } = s {
                std::fs::create_dir_all(app.join(path)).unwrap();
                std::fs::write(app.join(path).join("kept"), path.as_bytes()).unwrap();
                files.push(path.clone());
            }
        }
        let script = base.join("folder.sh");
        std::fs::write(&script, crate::backup::FOLDER_SH.replace("\r\n", "\n")).unwrap();
        let out = Command::new(&bash).arg(slash(&script)).arg(id).arg("backup-1").env("KONAK_ROOT", slash(&src)).stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{id}: {}", String::from_utf8_lossy(&out.stderr));
        let tar = out.stdout;
        // Named by the app, never by its snapshot: the extract takes `<id>/...` only.
        let members: Vec<String> = tar::Archive::new(tar.as_slice()).entries().unwrap().map(|e| String::from_utf8_lossy(&e.unwrap().path_bytes()).into_owned()).collect();
        assert!(!members.is_empty() && members.iter().all(|n| n.starts_with(&format!("{id}/"))), "{id}: {members:?}");
        let dirs = m.state_dirs();
        let args: Vec<&str> = ["extract", id].into_iter().chain(dirs.iter().map(String::as_str)).collect();
        let dest = base.join("root").join("apps").join(id);
        // The app's empty subvolume, made by storage.sh app-create before the extract.
        std::fs::create_dir_all(&dest).unwrap();
        let (code, text) = run(&bash, &base, RESTORE_SH, &args, &restore_env(&base), &tar);
        let top = names(&dest);
        let kept: Vec<Option<Vec<u8>>> = files.iter().map(|p| std::fs::read(dest.join(p).join("kept")).ok()).collect();
        // Told no state folders (the old rule's arguments for these definitions), the same file is refused.
        let refused_base = base.join("refused");
        std::fs::create_dir_all(refused_base.join("root").join("apps").join(id)).unwrap();
        let (refused_code, refused_text) = run(&bash, &refused_base, RESTORE_SH, &["extract", id], &restore_env(&refused_base), &tar);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(code, 0, "{id}: {text}");
        let mut want: Vec<String> = dirs.clone();
        want.push(".env".into());
        want.sort();
        assert_eq!(top, want, "{id}: compose.yml is dropped, the state folders and .env are placed");
        for (p, k) in files.iter().zip(kept) {
            assert_eq!(k.as_deref(), Some(p.as_bytes()), "{id}: {p}");
        }
        assert_eq!(refused_code, 4, "{id}: {refused_text}");
        assert!(refused_text.contains("which is not part of a Konak app folder"), "{id}: {refused_text}");
    }
}

#[test]
fn install_writes_never_go_through_what_sits_at_compose_yml_and_env() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    use base64::Engine;
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let install_sh = crate::apps::INSTALL_SH;
    let base = temp("install-links");
    let apps_dir = base.join("apps");
    let dir = apps_dir.join("forgejo");
    std::fs::create_dir_all(&dir).unwrap();
    // compose.yml and .env are hard links to files outside the app folder (Git's bash cannot make
    // symlinks; a write through either kind of link would change the outside file).
    let (victim, victim_env) = (base.join("victim.conf"), base.join("victim.env"));
    std::fs::write(&victim, b"[interop]\nenabled=false\n").unwrap();
    std::fs::write(&victim_env, b"FORGEJO_SECRET_KEY=kept\n").unwrap();
    std::fs::hard_link(&victim, dir.join("compose.yml")).unwrap();
    std::fs::hard_link(&victim_env, dir.join(".env")).unwrap();
    std::fs::write(dir.join(".env.new"), b"left over").unwrap();
    let env = [("KONAK_APPS_DIR", slash(&apps_dir)), install_fakes(&base)];
    let (compose_b64, env_b64) = (b64("services: {}"), b64("KONAK_HOST=git.local"));
    let args = ["forgejo", "17101", "/", &compose_b64, &env_b64, "FORGEJO_SECRET_KEY", "-", "-", "render"];
    let (code, text) = run(&bash, &base, install_sh, &args, &env, &[]);
    let (victim_after, victim_env_after) = (std::fs::read_to_string(&victim).unwrap(), std::fs::read_to_string(&victim_env).unwrap());
    let (compose, dotenv) = (std::fs::read_to_string(dir.join("compose.yml")).unwrap(), std::fs::read_to_string(dir.join(".env")).unwrap());
    let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    names.sort();
    // A folder named compose.yml: refused, nothing written into it, no temp file left.
    let dir2 = apps_dir.join("vaultwarden");
    std::fs::create_dir_all(dir2.join("compose.yml")).unwrap();
    let args2 = ["vaultwarden", "17104", "/", &compose_b64, "-", "-", "-", "-", "render"];
    let (code2, text2) = run(&bash, &base, install_sh, &args2, &env, &[]);
    let inside: Vec<_> = std::fs::read_dir(dir2.join("compose.yml")).unwrap().flatten().collect();
    let left2: Vec<String> = std::fs::read_dir(&dir2).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("rendered"), "{text}");
    assert_eq!(victim_after, "[interop]\nenabled=false\n", "compose.yml was written through the link");
    assert_eq!(victim_env_after, "FORGEJO_SECRET_KEY=kept\n", ".env was written through the link");
    assert_eq!(compose, "services: {}\n");
    assert_eq!(dotenv, "KONAK_HOST=git.local\nKONAK_TZ=UTC\nFORGEJO_SECRET_KEY=kept\n");
    assert_eq!(names, [".env", "compose.yml"], "no temp files, no .env.new");
    assert_ne!(code2, 0, "{text2}");
    assert!(inside.is_empty(), "{inside:?}");
    assert_eq!(left2, ["compose.yml"], "{text2}");
}

/// For the distro tests, whose temp folders are on ext4: `btrfs subvolume create` makes a folder,
/// and nothing is a subvolume (they are deleted with rm).
const FAKE_BTRFS_FN: &str = "btrfs() { [ \"$1 $2\" = 'subvolume create' ] && mkdir \"$3\"; }\n";

/// The cases Git's bash cannot make, in a throwaway distro:
/// `KONAK_TEST_DISTRO=konak-<name> cargo test extract_refuses_links -- --ignored`. It works in a
/// temp folder of that distro (`KONAK_ROOT`), never in /var/lib/konak.
#[test]
#[ignore]
fn extract_refuses_links_devices_and_setuid_in_a_distro() {
    let distro = std::env::var("KONAK_TEST_DISTRO").expect("set KONAK_TEST_DISTRO");
    assert!(distro.starts_with("konak-") && distro != "konak", "only a throwaway Konak distro");
    // The app folder stands for the subvolume storage.sh app-create makes, a folder for the staging
    // subvolume (/tmp is no btrfs).
    let script = format!("export KONAK_ROOT=/tmp/konak-extract-test KONAK_RUN_DIR=/tmp\nfindmnt() {{ echo btrfs; }}\n{FAKE_BTRFS_FN}rm -rf /tmp/konak-extract-test\nmkdir -p /tmp/konak-extract-test/apps/vaultwarden\n{RESTORE_SH}");
    let header = |kind: tar::EntryType, mode: u32, size: u64| {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_size(size);
        h.set_mode(mode);
        h
    };
    let sym = |path: &str, target: &str| {
        let mut h = header(tar::EntryType::Symlink, 0o777, 0);
        h.set_link_name(target).unwrap();
        (h, path.to_string())
    };
    let file = |path: &str, mode: u32| (header(tar::EntryType::Regular, mode, 1), path.to_string());
    let dev = |path: &str| {
        let mut h = header(tar::EntryType::Char, 0o666, 0);
        h.set_device_major(1).unwrap();
        h.set_device_minor(3).unwrap();
        (h, path.to_string())
    };
    let top = (header(tar::EntryType::Directory, 0o755, 0), "vaultwarden".to_string());
    type Members = Vec<(tar::Header, String)>;
    let cases: Vec<(&str, Members, bool)> = vec![
        ("bind source to /", vec![top.clone(), sym("vaultwarden/vw-data", "/")], false),
        ("compose.yml to wsl.conf", vec![top.clone(), sym("vaultwarden/compose.yml", "/etc/wsl.conf")], false),
        // At the top (where .env and the state folders are) no link at all.
        ("relative link at the top", vec![top.clone(), file("vaultwarden/a", 0o644), sym("vaultwarden/b", "a")], false),
        // Below it, a link that stays inside comes back as a link (entry-rule.sh).
        ("inside link", vec![top.clone(), (header(tar::EntryType::Directory, 0o755, 0), "vaultwarden/vw-data".to_string()), file("vaultwarden/vw-data/a.license", 0o644), sym("vaultwarden/vw-data/a.map.license", "a.license")], true),
        ("escaping link", vec![top.clone(), (header(tar::EntryType::Directory, 0o755, 0), "vaultwarden/vw-data".to_string()), sym("vaultwarden/vw-data/up", "../../x")], false),
        ("char device", vec![top.clone(), dev("vaultwarden/null")], false),
        // Inside a bind source: a file at the top of the folder would be refused for its name.
        ("setuid stripped", vec![top.clone(), (header(tar::EntryType::Directory, 0o755, 0), "vaultwarden/vw-data".to_string()), file("vaultwarden/vw-data/su", 0o4755)], true),
    ];
    for (what, members, ok) in cases {
        let mut b = tar::Builder::new(vec![]);
        for (mut h, p) in members {
            let body = vec![b'x'; h.size().unwrap() as usize];
            b.append_data(&mut h, p, body.as_slice()).unwrap();
        }
        let data = b.into_inner().unwrap();
        let mut w = shell::DistroWriter::start(&distro, &script, &["extract", "vaultwarden", "vw-data"]).unwrap();
        w.write_all(&data).unwrap();
        let r = w.finish();
        assert_eq!(r.is_ok(), ok, "{what}: {r:?}");
    }
    let out = shell::distro_script(&distro, "stat -c %a /tmp/konak-extract-test/apps/vaultwarden/vw-data/su; rm -rf /tmp/konak-extract-test\n", &[]);
    assert_eq!(out.text.trim(), "755", "setuid bit stripped");

    // A member whose path passes through an inside link: GNU tar makes a relative link without
    // `..` at once and writes the member through it, into the folder the link names, which is
    // inside too. Accepted: the file is in `real`, `l` is still a link.
    let mut b = tar::Builder::new(vec![]);
    let dir = |p: &str| (header(tar::EntryType::Directory, 0o755, 0), p.to_string());
    for (mut h, p) in [top.clone(), dir("vaultwarden/vw-data"), dir("vaultwarden/vw-data/real"), sym("vaultwarden/vw-data/l", "real"), file("vaultwarden/vw-data/l/x", 0o644)] {
        let body = vec![b'x'; h.size().unwrap() as usize];
        b.append_data(&mut h, p, body.as_slice()).unwrap();
    }
    let mut w = shell::DistroWriter::start(&distro, &script, &["extract", "vaultwarden", "vw-data"]).unwrap();
    w.write_all(&b.into_inner().unwrap()).unwrap();
    let through = w.finish();
    let out = shell::distro_script(&distro, "d=/tmp/konak-extract-test/apps/vaultwarden/vw-data; [ -f $d/real/x ] && [ -L $d/l ] && echo inside; rm -rf /tmp/konak-extract-test\n", &[]);
    assert!(through.is_ok(), "through an inside link: {through:?}");
    assert_eq!(out.text.trim(), "inside");

    // An extract cut off mid-stream on a header boundary: Konak kills wsl.exe, then `stop` ends
    // the Linux side, so nothing is moved into place behind the rollback's back.
    let mut b = tar::Builder::new(vec![]);
    let (mut h, p) = top.clone();
    b.append_data(&mut h, p, &[][..]).unwrap();
    let (mut h, p) = file("vaultwarden/a", 0o644);
    b.append_data(&mut h, p, &b"x"[..]).unwrap();
    let partial = b.into_inner().unwrap();
    let mut w = shell::DistroWriter::start(&distro, &script, &["extract", "vaultwarden", "vw-data"]).unwrap();
    w.write_all(&partial).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));
    let _ = w.abort();
    let stop = shell::distro_script(&distro, &script, &["stop", "vaultwarden"]);
    assert!(stop.ok && stop.text.contains("stopped"), "{}", stop.text);
    std::thread::sleep(std::time::Duration::from_secs(2));
    let out = shell::distro_script(&distro, "test -e /tmp/konak-extract-test/apps/vaultwarden/a && echo placed || echo absent; rm -rf /tmp/konak-extract-test\n", &[]);
    assert_eq!(out.text.trim(), "absent");
}

/// A backup of an app's state (`FOLDER_SH`) whose folder holds a link that stays inside, one that
/// escapes, a fifo, an empty folder, a hard link, a name with a newline and a setuid file, extracted
/// again (`extract`): the escaping link and the fifo are left out and named (`NOT_FILES_SH`),
/// everything else comes back (the inside link as a link), the hard link still one file, the setuid
/// bit stripped. In a throwaway distro:
/// `KONAK_TEST_DISTRO=konak-<name> cargo test a_backup_with_links_restores -- --ignored`. It works
/// in temp folders of that distro, never in /var/lib/konak.
#[test]
#[ignore]
fn a_backup_with_links_restores_in_a_distro() {
    let distro = std::env::var("KONAK_TEST_DISTRO").expect("set KONAK_TEST_DISTRO");
    assert!(distro.starts_with("konak-") && distro != "konak", "only a throwaway Konak distro");
    let setup = r#"set -e
r=/tmp/konak-folder-test; rm -rf "$r"; d=$r/apps/vaultwarden@backup-1/vw-data; mkdir -p "$d/empty"
echo A=1 > "$r/apps/vaultwarden@backup-1/.env"
echo a > "$d/file"; ln -s file "$d/link"; ln -s ../../../etc "$d/escape"; mkfifo "$d/fifo"; ln "$d/file" "$d/hard"
printf x > "$d/new"$'\n'"line"; printf x > "$d/su"; chmod 4755 "$d/su"
"#;
    let made = shell::distro_script(&distro, setup, &[]);
    assert!(made.ok, "{}", made.text);
    let src = "export KONAK_ROOT=/tmp/konak-folder-test\n";
    // Read as Konak reads it (`DistroApps::not_files`), with the test's root.
    let mut not_files = crate::backup::not_files_in(&distro, &format!("{src}{}", crate::backup::NOT_FILES_SH), "vaultwarden", "backup-1").unwrap();
    not_files.sort();
    let archive = shell::distro_read(&distro, &format!("{src}{}", crate::backup::FOLDER_SH), &["vaultwarden", "backup-1"], |out| {
        let mut v = vec![];
        out.read_to_end(&mut v).map_err(|e| e.to_string())?;
        Ok(v)
    })
    .unwrap();
    let dest = format!("export KONAK_ROOT=/tmp/konak-folder-out KONAK_RUN_DIR=/tmp\nfindmnt() {{ echo btrfs; }}\n{FAKE_BTRFS_FN}rm -rf /tmp/konak-folder-out\nmkdir -p /tmp/konak-folder-out/apps/vaultwarden\n{RESTORE_SH}");
    let mut w = shell::DistroWriter::start(&distro, &dest, &["extract", "vaultwarden", "vw-data"]).unwrap();
    w.write_all(&archive).unwrap();
    let extracted = w.finish();
    let check = r#"o=/tmp/konak-folder-out/apps/vaultwarden/vw-data
for n in file empty hard su link escape fifo; do if [ -e "$o/$n" ] || [ -L "$o/$n" ]; then echo "$n yes"; else echo "$n no"; fi; done
echo "link $(readlink "$o/link")"
if [ -f "$o/new"$'\n'"line" ]; then echo "newline yes"; else echo "newline no"; fi
echo "links $(stat -c %h "$o/file")"; echo "su $(stat -c %a "$o/su")"
rm -rf /tmp/konak-folder-test /tmp/konak-folder-out
"#;
    let seen = shell::distro_script(&distro, check, &[]);
    assert_eq!(not_files, ["vw-data/escape", "vw-data/fifo"]);
    assert!(extracted.is_ok(), "{extracted:?}");
    let lines: Vec<&str> = seen.text.lines().collect();
    assert_eq!(lines, ["file yes", "empty yes", "hard yes", "su yes", "link yes", "escape no", "fifo no", "link file", "newline yes", "links 2", "su 755"], "{}", seen.text);
}

/// app-install.sh in `up` mode against stub docker-compose, podman and curl: the health timeout
/// and the migration probe (`.env` exported, retried until it passes or the same deadline ends).
#[test]
fn install_waits_for_the_migration_probe_within_the_health_timeout() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    use base64::Engine;
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let install_sh = crate::apps::INSTALL_SH;
    let base = temp("install-probe");
    let stubs = base.join("stubs");
    std::fs::create_dir_all(&stubs).unwrap();
    for tool in ["docker-compose", "podman", "curl", "flock"] {
        std::fs::write(stubs.join(tool), "#!/bin/bash\nexit 0\n").unwrap();
    }
    let apps_dir = base.join("apps");
    // The app's subvolume, made by storage.sh app-create.
    std::fs::create_dir_all(apps_dir.join("forgejo")).unwrap();
    // Git's bash puts its own folders first in PATH, so the stubs go first inside the script.
    let stub_dir = slash(&stubs);
    let stub_dir = match stub_dir.split_once(":/") {
        Some((drive, rest)) => format!("/{}/{rest}", drive.to_lowercase()),
        None => stub_dir,
    };
    let install_sh = format!("PATH=\"{stub_dir}:$PATH\"
{install_sh}");
    let install_sh = install_sh.as_str();
    std::fs::create_dir_all(base.join("run")).unwrap();
    let env = [("KONAK_APPS_DIR", slash(&apps_dir)), ("KONAK_RUN_DIR", slash(&base.join("run")))];
    let (compose, dotenv) = (b64("services: {}"), b64("KONAK_HOST=git.local"));
    let common = ["forgejo", "17101", "/", compose.as_str(), dotenv.as_str(), "-", "-", "-", "up"];
    let with = |timeout: &str, probe: &str| -> (i32, String) {
        let mut args: Vec<&str> = common.to_vec();
        let probe = if probe == "-" { "-".to_string() } else { b64(probe) };
        args.extend([timeout, probe.as_str()]);
        run(&bash, &base, install_sh, &args, &env, &[])
    };
    // Today's callers: nine arguments, the five-minute default, no probe.
    let (legacy, legacy_text) = run(&bash, &base, install_sh, &common, &env, &[]);
    // Passes on its second try, and only with .env exported.
    let probe = "n=$(cat .tries 2>/dev/null || echo 0); echo $((n + 1)) > .tries; [ \"$KONAK_HOST\" = git.local ] && [ \"$n\" -ge 1 ]";
    let (passed, passed_text) = with("300", probe);
    let tries = std::fs::read_to_string(apps_dir.join("forgejo").join(".tries")).unwrap_or_default();
    let (never, never_text) = with("1", "echo still migrating; exit 3");
    let t0 = std::time::Instant::now();
    let (hung, hung_text) = with("2", "sleep 60");
    let hung_for = t0.elapsed();
    let (bad, _) = with("soon", "-");
    let (no_probe, no_probe_text) = with("60", "-");
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(legacy, 0, "{legacy_text}");
    assert!(legacy_text.contains("healthy after"), "{legacy_text}");
    assert_eq!(passed, 0, "{passed_text}");
    assert_eq!(tries.trim(), "2");
    assert_eq!(never, 1, "{never_text}");
    assert!(never_text.contains("forgejo migration probe did not pass within 1 seconds"), "{never_text}");
    assert!(never_text.contains("still migrating"), "the probe's last words: {never_text}");
    assert_eq!(hung, 1, "{hung_text}");
    assert!(hung_text.contains("migration probe did not pass within 2 seconds"), "{hung_text}");
    assert!(hung_for < std::time::Duration::from_secs(30), "a hanging probe is cut at the deadline: {hung_for:?}");
    assert_eq!(bad, 2, "a timeout that is not a number is refused");
    assert_eq!(no_probe, 0, "{no_probe_text}");
}

/// A mount unit that storage.sh left pending (rewritten while the app ran) is mounted again before
/// `up`, with the app's containers stopped first, so they never come back on the old mount. Another
/// app's pending unit (`forgejo-x`) is left alone.
#[test]
fn install_remounts_pending_units_with_the_containers_stopped() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    use base64::Engine;
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let base = temp("install-pending");
    let stubs = base.join("stubs");
    std::fs::create_dir_all(&stubs).unwrap();
    let log = slash(&base.join("calls.log"));
    for tool in ["docker-compose", "systemctl"] {
        std::fs::write(stubs.join(tool), format!("#!/bin/bash\necho \"{tool} $*\" >> '{log}'\nexit 0\n")).unwrap();
    }
    for tool in ["podman", "curl", "flock"] {
        std::fs::write(stubs.join(tool), "#!/bin/bash\nexit 0\n").unwrap();
    }
    let root = base.join("root");
    std::fs::create_dir_all(root.join("apps").join("forgejo")).unwrap();
    let pending = root.join("mounts-pending");
    std::fs::create_dir_all(&pending).unwrap();
    std::fs::write(pending.join("konak-mount-forgejo-data.service"), "").unwrap();
    std::fs::write(pending.join("konak-mount-forgejo-x-data.service"), "").unwrap();
    let stub_dir = slash(&stubs);
    let stub_dir = match stub_dir.split_once(":/") {
        Some((drive, rest)) => format!("/{}/{rest}", drive.to_lowercase()),
        None => stub_dir,
    };
    let install_sh = format!("PATH=\"{stub_dir}:$PATH\"\n{}", crate::apps::INSTALL_SH);
    std::fs::create_dir_all(base.join("run")).unwrap();
    let env = [("KONAK_APPS_DIR", slash(&root.join("apps"))), ("KONAK_ROOT", slash(&root)), ("KONAK_RUN_DIR", slash(&base.join("run")))];
    let (compose, dotenv) = (b64("services: {}"), b64("KONAK_HOST=git.local"));
    let args = ["forgejo", "17101", "/", compose.as_str(), dotenv.as_str(), "-", "-", "-", "up"];
    let (code, text) = run(&bash, &base, &install_sh, &args, &env, &[]);
    let calls = std::fs::read_to_string(base.join("calls.log")).unwrap_or_default();
    let (ours_left, other_left) = (pending.join("konak-mount-forgejo-data.service").exists(), pending.join("konak-mount-forgejo-x-data.service").exists());
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    let calls: Vec<&str> = calls.lines().collect();
    assert_eq!(calls, ["docker-compose -f compose.yml -p forgejo stop", "systemctl try-restart konak-mount-forgejo-data.service", "docker-compose -f compose.yml -p forgejo up -d --quiet-pull --remove-orphans"]);
    assert!(!ours_left, "the applied marker goes");
    assert!(other_left, "another app's marker stays");
}

/// An empty app folder (the subvolume a failed removal left, or one `storage.sh app-create` just
/// made) is no data: the restore needs no Replace for it. One that holds anything is data.
#[test]
fn an_empty_app_folder_is_no_data() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("probe-empty");
    let env = fake_env(&base, "");
    let app = base.join("root").join("apps").join("nextcloud");
    std::fs::create_dir_all(&app).unwrap();
    let (code, empty) = run(&bash, &base, RESTORE_SH, &["probe", "nextcloud"], &env, &[]);
    std::fs::write(app.join(".env"), "A=1").unwrap();
    let (_, full) = run(&bash, &base, RESTORE_SH, &["probe", "nextcloud"], &env, &[]);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{empty}");
    assert_eq!(parse_probe(&empty).map(|p| p.folder), Ok(false), "{empty}");
    assert_eq!(parse_probe(&full).map(|p| p.folder), Ok(true), "{full}");
}

/// `apps::HOOK_SH` (an app's `after_state_rewind`): a bad id is refused; the hook runs in the app
/// folder with `.env` exported line by line, never run as shell code; its exit code and output come
/// back; one that runs too long is ended with exit 124; one killed (by timeout's KILL or the
/// out-of-memory killer) says so with exit 137.
#[test]
fn the_hook_script_runs_in_the_app_folder_with_its_env_and_a_time_limit() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("hook");
    let marker = base.join("pwned");
    let app = base.join("apps").join("nextcloud");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join(".env"), format!("A=1\n\nB=two words\nX=$(touch {})\n", slash(&marker))).unwrap();
    let env = [("KONAK_APPS_DIR", slash(&base.join("apps")))];
    let b64 = |h: &str| base64::Engine::encode(&base64::engine::general_purpose::STANDARD, h);
    let hook = |h: &str, limit: &str| run(&bash, &base, crate::apps::HOOK_SH, &["nextcloud", &b64(h), limit], &env, &[]);
    let (code, out) = hook("basename \"$PWD\"; echo \"A=$A B=$B\"; echo \"X=$X\"; exit 3", "60");
    let (bad_code, bad) = run(&bash, &base, crate::apps::HOOK_SH, &["../x", &b64("true"), "60"], &env, &[]);
    let (bad_limit, _) = hook("true", "0");
    let (slow_code, slow) = hook("sleep 5", "1");
    let (ok_code, ok) = hook("echo scanned", "60");
    let (killed_code, killed) = hook("kill -9 $$", "60");
    let pwned = marker.exists();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 3, "the hook's exit code: {out}");
    assert!(out.contains("nextcloud\n") && out.contains("A=1 B=two words") && out.contains("X=$(touch"), "{out}");
    assert!(!pwned, ".env values are never run");
    assert_eq!(bad_code, 2, "{bad}");
    assert_eq!(bad_limit, 2);
    assert!(slow_code == 124 && slow.contains("timed out after 1 seconds"), "{slow_code} {slow}");
    assert_eq!((ok_code, ok.trim()), (0, "scanned"));
    assert!(killed_code == 137 && killed.contains("hook killed (time limit or out of memory)"), "{killed_code} {killed}");
}

/// Nextcloud's `after_state_rewind` (through `HOOK_SH`) rescans only a Nextcloud that is set up:
/// before its own setup finished, `occ files:scan` fails, so the hook says so and succeeds; set up,
/// both scans run. A failing `occ status` still fails the hook.
#[test]
fn nextcloud_rescans_only_when_it_is_set_up() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("nextcloud-rewind");
    let app = base.join("apps").join("nextcloud");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join(".env"), "A=1\n").unwrap();
    let shim = base.join("shim");
    std::fs::create_dir_all(&shim).unwrap();
    // docker-compose answers `occ status` with FAKE_STATUS (fails when FAKE_STATUS_FAIL is set).
    std::fs::write(
        shim.join("docker-compose"),
        "#!/bin/bash\necho \"compose $*\" >> \"$FAKE_LOG\"\ncase \" $* \" in *\" status \"*) [ -z \"$FAKE_STATUS_FAIL\" ] || exit 1; echo \"$FAKE_STATUS\" ;; esac\n",
    )
    .unwrap();
    let first = base.join("path-first.sh");
    std::fs::write(&first, format!("PATH=\"$(cygpath -u '{}'):$PATH\"\n", slash(&shim))).unwrap();
    let hook = crate::catalog::get("nextcloud").unwrap().hook(crate::catalog::Moment::AfterRewind).unwrap().to_string();
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &hook);
    let log = base.join("fake.log");
    let go = |status: &str, fail: &str| {
        let _ = std::fs::remove_file(&log);
        let env = [
            ("KONAK_APPS_DIR", slash(&base.join("apps"))),
            ("BASH_ENV", slash(&first)),
            ("FAKE_LOG", slash(&log)),
            ("FAKE_STATUS", status.to_string()),
            ("FAKE_STATUS_FAIL", fail.to_string()),
        ];
        let (code, out) = run(&bash, &base, crate::apps::HOOK_SH, &["nextcloud", &b64, "60"], &env, &[]);
        (code, out, std::fs::read_to_string(&log).unwrap_or_default())
    };
    let fresh = go(r#"{"installed":false,"version":"35.0.3.1"}"#, "");
    let set_up = go(r#"{"installed":true,"version":"35.0.3.1"}"#, "");
    let broken = go("", "1");
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(fresh.0, 0, "{}", fresh.1);
    assert!(fresh.1.contains("not set up yet") && !fresh.2.contains("files:scan"), "{:?}", fresh);
    assert_eq!(set_up.0, 0, "{}", set_up.1);
    assert!(set_up.2.contains("occ files:scan --all") && set_up.2.contains("occ files:scan-app-data"), "{}", set_up.2);
    assert_ne!(broken.0, 0, "{:?}", broken);
    assert!(!broken.2.contains("files:scan"), "{}", broken.2);
}

/// An app folder that cannot be listed counts as data (fails closed), never as empty.
#[test]
fn an_unreadable_app_folder_is_not_taken_for_empty() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("probe-unreadable");
    let mut env = fake_env(&base, "");
    std::fs::create_dir_all(base.join("root").join("apps").join("nextcloud")).unwrap();
    // `ls` fails, as on a folder that cannot be read (a function: Git's bash puts /usr/bin first).
    std::fs::write(base.join("ls-fails.sh"), "ls() { echo 'ls: cannot open directory' >&2; return 2; }\n").unwrap();
    env.push(("BASH_ENV", slash(&base.join("ls-fails.sh"))));
    let (code, out) = run(&bash, &base, RESTORE_SH, &["probe", "nextcloud"], &env, &[]);
    let _ = std::fs::remove_dir_all(&base);
    assert!(code != 0 && out.contains("cannot read"), "{code} {out}");
}

/// The app's old subvolume a restore set aside may hold a subvolume its containers made: commit
/// deletes that one first (btrfs refuses its parent otherwise), and a rollback without an old app
/// does the same with the restored folder.
#[test]
fn commit_and_rollback_delete_nested_subvolumes_first() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("nested-commit");
    let mut env = fake_env(&base, "-");
    // The storage tests' `find` (subvol.sh's walk), first on PATH, reading `<base>/subvols`.
    std::fs::write(base.join("shim").join("find"), format!("#!/bin/bash\n{}", crate::installer::storage_script_tests::FAKE_FIND)).unwrap();
    std::fs::write(base.join("bash_env"), format!("export PATH=\"$(cygpath -u '{}'):$PATH\"\n", slash(&base.join("shim")))).unwrap();
    env.extend([("BASH_ENV", slash(&base.join("bash_env"))), ("FAKE_STATE", slash(&base))]);
    let apps = base.join("root").join("apps");
    let a = slash(&apps);
    for rel in ["forgejo.before-restore/data/x", "nextcloud/data/y"] {
        std::fs::create_dir_all(apps.join(rel)).unwrap();
        std::fs::write(apps.join(rel).join("f"), "x").unwrap();
    }
    std::fs::write(base.join("subvols"), format!("{a}/forgejo.before-restore\n{a}/forgejo.before-restore/data/x\n{a}/nextcloud\n{a}/nextcloud/data/y\n")).unwrap();
    let commit = run(&bash, &base, RESTORE_SH, &["commit", "forgejo"], &env, &[]);
    let rollback = run(&bash, &base, RESTORE_SH, &["rollback", "nextcloud", "0"], &env, &[]);
    let left = names(&apps);
    let log = std::fs::read_to_string(base.join("btrfs.log")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(commit.0, 0, "{}", commit.1);
    assert_eq!(rollback.0, 0, "{}", rollback.1);
    assert!(left.is_empty(), "{left:?}");
    let deletes: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix("btrfs subvolume delete ")).collect();
    assert_eq!(deletes, [format!("{a}/forgejo.before-restore/data/x"), format!("{a}/forgejo.before-restore"), format!("{a}/nextcloud/data/y"), format!("{a}/nextcloud")], "{log}");
}

/// While the state store is not mounted at the apps folder, aside, extract, rollback and commit refuse
/// (exit 8) and move nothing: they would write app data on the bare mountpoint, which the store
/// hides once it mounts.
#[test]
fn aside_extract_and_rollback_refuse_without_the_store() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("no-store");
    let mut env = fake_env(&base, "-");
    env.push(("FAKE_NO_STORE", "1".to_string()));
    let apps = base.join("root").join("apps");
    write_tree(&apps, &[("nextcloud/.env", "A=1")]);
    write_tree(&base.join("vols"), &[("nextcloud_db/pg.txt", "old db")]);
    std::fs::create_dir_all(apps.join("forgejo")).unwrap();
    // A set-aside copy a commit would delete.
    std::fs::create_dir_all(apps.join("forgejo.before-restore")).unwrap();
    let tar = archive(&[M::Dir("forgejo/"), M::File("forgejo/.env", b"A=1")]);
    let results = [
        run(&bash, &base, RESTORE_SH, &["aside", "nextcloud"], &env, &[]),
        run(&bash, &base, RESTORE_SH, &["extract", "forgejo"], &env, &tar),
        run(&bash, &base, RESTORE_SH, &["rollback", "nextcloud", "0"], &env, &[]),
        run(&bash, &base, RESTORE_SH, &["commit", "forgejo"], &env, &[]),
    ];
    let left = (names(&apps), tree(&apps.join("nextcloud")), tree(&base.join("vols")), names(&apps.join("forgejo")));
    let _ = std::fs::remove_dir_all(&base);
    for (code, text) in &results {
        assert_eq!(*code, 8, "{text}");
        assert!(text.contains("the state store is not mounted"), "{text}");
    }
    let s = |v: &[(&str, &str)]| v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
    assert_eq!(left.0, ["forgejo", "forgejo.before-restore", "nextcloud"], "nothing set aside, nothing committed");
    assert_eq!(left.1, s(&[(".env", "A=1")]));
    assert_eq!(left.2, s(&[("nextcloud_db/pg.txt", "old db")]));
    assert!(left.3.is_empty(), "nothing extracted");
}

/// A `podman ps -aq` that fails is an error of the rewind's DOWN_SH and of app-restore.sh's
/// `remove_containers` (aside, rollback), never an empty list: the state would be swapped under
/// containers that may still run.
#[test]
fn a_failing_container_listing_stops_the_down_steps() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("ps-fails");
    let fakes = base.join("fakes.sh");
    std::fs::write(&fakes, "docker-compose() { :; }\npodman() { if [ \"$1 $2\" = 'ps -aq' ]; then echo 'cannot connect to Podman' >&2; return 125; fi; }\nflock() { :; }\n").unwrap();
    let apps = base.join("root").join("apps");
    std::fs::create_dir_all(apps.join("jellyfin")).unwrap();
    std::fs::create_dir_all(base.join("run")).unwrap();
    let mut env = restore_env(&base);
    env.extend([("KONAK_APPS_DIR", slash(&apps)), ("BASH_ENV", slash(&fakes))]);
    let down = run(&bash, &base, crate::update::DOWN_SH, &["jellyfin"], &env, &[]);
    let aside = run(&bash, &base, RESTORE_SH, &["aside", "jellyfin"], &env, &[]);
    let left = names(&apps);
    let _ = std::fs::remove_dir_all(&base);
    assert!(down.0 != 0 && !down.1.contains("down\n"), "{down:?}");
    assert!(aside.0 != 0, "{aside:?}");
    assert_eq!(left, ["jellyfin"], "nothing set aside");
}

/// app-remove.sh without the app's compose file removes whatever carries the project label, and a
/// listing that fails stops the removal: the app's folder is deleted next, and a container still
/// running with a bind mount into it could race that delete (subvol.sh).
#[test]
fn app_remove_without_a_compose_file_removes_the_containers_by_label() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("remove-by-label");
    let log = base.join("calls.log");
    let fakes = |fail: bool| format!(
        "docker-compose() {{ echo \"compose $*\" >> '{l}'; }}\npodman() {{ echo \"podman $*\" >> '{l}'; if [ \"$1 $2\" = 'ps -aq' ]; then {ps}; fi; }}\n",
        l = slash(&log),
        ps = if fail { "return 125" } else { "echo c1" }
    );
    std::fs::create_dir_all(base.join("root").join("apps")).unwrap();
    let run_with = |fail: bool| {
        std::fs::write(base.join("fakes.sh"), fakes(fail)).unwrap();
        let env = [("KONAK_ROOT", slash(&base.join("root"))), ("BASH_ENV", slash(&base.join("fakes.sh")))];
        let r = run(&bash, &base, crate::apps::REMOVE_SH, &["jellyfin", "--delete-data"], &env, &[]);
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        (r, calls)
    };
    let ((code, text), calls) = run_with(false);
    let ((fcode, _), fcalls) = run_with(true);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert!(calls.contains("podman ps -aq --filter label=com.docker.compose.project=jellyfin\n") && calls.contains("podman rm -f -t 60 c1\n"), "{calls}");
    assert!(calls.contains("compose -p jellyfin down --remove-orphans --volumes"), "{calls}");
    assert_ne!(fcode, 0, "{fcalls}");
}

/// app-remove.sh with the app's compose file (under KONAK_ROOT) runs `down` there with that file:
/// volumes go only with --delete-data, and nothing is removed by label.
#[test]
fn app_remove_with_a_compose_file_takes_the_app_down_in_its_folder() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("remove-compose");
    let log = base.join("calls.log");
    std::fs::write(
        base.join("fakes.sh"),
        format!("docker-compose() {{ echo \"compose $(basename \"$PWD\") $*\" >> '{l}'; }}\npodman() {{ echo \"podman $*\" >> '{l}'; }}\n", l = slash(&log)),
    )
    .unwrap();
    let app = base.join("root").join("apps").join("jellyfin");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join("compose.yml"), "services: {}\n").unwrap();
    let env = [("KONAK_ROOT", slash(&base.join("root"))), ("BASH_ENV", slash(&base.join("fakes.sh")))];
    let mut results = vec![];
    for args in [&["jellyfin"][..], &["jellyfin", "--delete-data"][..]] {
        let r = run(&bash, &base, crate::apps::REMOVE_SH, args, &env, &[]);
        results.push((r, std::fs::read_to_string(&log).unwrap_or_default()));
        let _ = std::fs::remove_file(&log);
    }
    let _ = std::fs::remove_dir_all(&base);
    let [((keep_code, keep_text), keep), ((del_code, del_text), del)] = [results.remove(0), results.remove(0)];
    assert_eq!((keep_code, del_code), (0, 0), "{keep_text} {del_text}");
    assert_eq!(keep, "compose jellyfin -f compose.yml -p jellyfin down --remove-orphans\n");
    assert_eq!(del, "compose jellyfin -f compose.yml -p jellyfin down --remove-orphans --volumes\n");
}

/// `update::DOWN_SH` (the first step of an update's rewind): with the app folder gone (Konak ended
/// inside storage.sh revert, between its delete and its rename) it still succeeds, removing what
/// carries the project label, so the revert that repairs the folder is reached; with a compose
/// file it runs `down --remove-orphans` there first. A bad id is refused.
#[test]
fn the_rewind_down_script_works_without_the_app_folder() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("rewind-down");
    let log = base.join("calls.log");
    let fakes = base.join("fakes.sh");
    std::fs::write(
        &fakes,
        format!(
            "docker-compose() {{ echo \"compose $(basename \"$PWD\") $*\" >> '{l}'; }}
podman() {{ echo \"podman $*\" >> '{l}'; if [ \"$1 $2\" = 'ps -aq' ]; then echo c1; fi; }}
flock() {{ :; }}
",
            l = slash(&log)
        ),
    )
    .unwrap();
    let apps = base.join("apps");
    std::fs::create_dir_all(&apps).unwrap();
    std::fs::create_dir_all(base.join("run")).unwrap();
    let env = [("KONAK_APPS_DIR", slash(&apps)), ("BASH_ENV", slash(&fakes)), ("KONAK_RUN_DIR", slash(&base.join("run")))];
    let calls = || {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        text.lines().map(str::to_string).collect::<Vec<_>>()
    };
    let (gone_code, gone) = run(&bash, &base, crate::update::DOWN_SH, &["jellyfin"], &env, &[]);
    let gone_calls = calls();
    std::fs::create_dir_all(apps.join("jellyfin")).unwrap();
    std::fs::write(apps.join("jellyfin").join("compose.yml"), "services: {}
").unwrap();
    let (here_code, here) = run(&bash, &base, crate::update::DOWN_SH, &["jellyfin"], &env, &[]);
    let here_calls = calls();
    let (bad_code, _) = run(&bash, &base, crate::update::DOWN_SH, &["../x"], &env, &[]);
    let _ = std::fs::remove_dir_all(&base);
    let sweep = [
        "podman ps -aq --filter label=com.docker.compose.project=jellyfin",
        "podman rm -f -t 60 c1",
        "podman network ls -q --filter label=com.docker.compose.project=jellyfin",
    ];
    assert_eq!(gone_code, 0, "{gone}");
    assert_eq!(gone_calls, sweep, "no compose file: by label only");
    assert_eq!(here_code, 0, "{here}");
    assert_eq!(here_calls[0], "compose jellyfin -f compose.yml -p jellyfin down --remove-orphans -t 60");
    assert_eq!(here_calls[1..], sweep);
    assert_eq!(bad_code, 2);
}

/// A shim folder (put first on PATH) with a `flock` that logs its arguments to `<base>/flock.log`
/// and, with `-n`, says the lock is taken (a leftover step holds it); a wait (`-w`) gets it.
fn busy_flock(base: &Path) -> String {
    let shim = base.join("flock-shim");
    std::fs::create_dir_all(&shim).unwrap();
    std::fs::write(shim.join("flock"), format!("#!/bin/bash\necho \"flock $*\" >> '{}'\n[ \"$1\" != -n ]\n", slash(&base.join("flock.log")))).unwrap();
    format!("{};{}", shim.display(), std::env::var("PATH").unwrap_or_default())
}

/// app-install.sh holds the app's lock (the one a restore's extract and import hold) from before
/// it writes anything until it ends, with its pid beside it: a rewind or a rollback at the next
/// start can then end a render that outlived Konak.
#[test]
fn an_install_holds_the_apps_lock() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    use base64::Engine;
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let base = temp("install-lock");
    let (apps_dir, run_dir) = (base.join("apps"), base.join("run"));
    std::fs::create_dir_all(apps_dir.join("forgejo")).unwrap();
    std::fs::create_dir_all(&run_dir).unwrap();
    let env = [("KONAK_APPS_DIR", slash(&apps_dir)), ("KONAK_RUN_DIR", slash(&run_dir)), ("PATH", busy_flock(&base))];
    let args = ["forgejo", "17101", "/", &b64("services: {}"), &b64("KONAK_HOST=git.local"), "-", "-", "-", "render"];
    let (code, text) = run(&bash, &base, crate::apps::INSTALL_SH, &args, &env, &[]);
    let flock = std::fs::read_to_string(base.join("flock.log")).unwrap_or_default();
    let pid = std::fs::read_to_string(run_dir.join("konak-app-forgejo.pid")).unwrap_or_default();
    let lock = run_dir.join("konak-app-forgejo.lock").is_file();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert_eq!(flock, "flock -w 600 9\n");
    assert!(lock && !pid.trim().is_empty() && pid.trim().chars().all(|c| c.is_ascii_digit()), "{pid:?}");
}

/// The rewind's DOWN_SH ends a step that still holds the app's lock (a render whose wsl.exe was
/// killed with Konak) before it removes the containers, so nothing starts the new revision on the
/// state the revert puts back.
#[test]
fn the_rewind_down_script_ends_a_running_step_first() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("rewind-stop");
    let (apps_dir, run_dir) = (base.join("apps"), base.join("run"));
    std::fs::create_dir_all(&apps_dir).unwrap();
    std::fs::create_dir_all(&run_dir).unwrap();
    let fakes = base.join("fakes.sh");
    std::fs::write(&fakes, "docker-compose() { :; }\npodman() { :; }\n").unwrap();
    // The leftover render: holds the lock file as its fd 9 and wrote its pid, as hold_lock does.
    let lockf = format!("{}/konak-app-jellyfin.lock", slash(&run_dir));
    let holder_sh = base.join("holder.sh");
    std::fs::write(&holder_sh, format!("exec 9>'{lockf}'\necho $$ > '{}/konak-app-jellyfin.pid'\nsleep 60\necho done\n", slash(&run_dir))).unwrap();
    let mut holder = Command::new(&bash).arg(slash(&holder_sh)).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let started = std::time::Instant::now();
    while !run_dir.join("konak-app-jellyfin.pid").is_file() && started.elapsed().as_secs() < 10 {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let env = [("KONAK_APPS_DIR", slash(&apps_dir)), ("KONAK_RUN_DIR", slash(&run_dir)), ("PATH", busy_flock(&base)), ("BASH_ENV", slash(&fakes))];
    let (code, text) = run(&bash, &base, crate::update::DOWN_SH, &["jellyfin"], &env, &[]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let ended = loop {
        if holder.try_wait().unwrap().is_some() {
            break true;
        }
        if std::time::Instant::now() > deadline {
            let _ = holder.kill();
            break false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let flock = std::fs::read_to_string(base.join("flock.log")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, 0, "{text}");
    assert!(ended, "the leftover step still runs");
    assert_eq!(flock, "flock -n 8\nflock -w 120 8\n");
}

/// A read-only store is refused like a missing one (exit 8), with its own marker: nothing is moved,
/// set aside or deleted on it.
#[test]
fn restore_steps_refuse_a_read_only_store() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("restore-ro");
    let mut env = restore_env(&base);
    env.push(("FAKE_RO", "1".into()));
    let apps = base.join("root").join("apps");
    std::fs::create_dir_all(apps.join("forgejo.before-restore")).unwrap();
    let mut answers = vec![];
    for args in [&["commit", "forgejo"][..], &["aside", "forgejo"], &["rollback", "forgejo", "1"]] {
        let (code, text) = run(&bash, &base, RESTORE_SH, args, &env, &[]);
        answers.push((args.join(" "), code, text));
    }
    let kept = apps.join("forgejo.before-restore").is_dir();
    let _ = std::fs::remove_dir_all(&base);
    for (args, code, text) in answers {
        assert_eq!(code, 8, "{args}: {text}");
        assert!(text.contains("storage_read_only"), "{args}: {text}");
    }
    assert!(kept);
    assert_eq!(store_error(true, "exit Some(8): storage_read_only: the state store at /x is read-only"), Some("storage_read_only".into()));
}

/// `apps::PROBE_SH`: as the app's user (chroot --userspec), each content mount takes a folder and two files
/// whose names differ only in case, and is left as it was; one that does not is named, exit 7.
#[test]
fn the_write_probe_runs_as_the_apps_user_in_each_content_mount() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("write-probe");
    let mnt = base.join("mnt");
    let good = mnt.join("nextcloud").join("nc_files");
    std::fs::create_dir_all(&good).unwrap();
    // A Linux mkdir in a drvfs mount with case=dir makes a case-sensitive folder; here NTFS's flag
    // (inherited by the probe's folder) stands in for it.
    crate::paths::set_case_sensitive(&good).unwrap();
    std::fs::write(good.join("photo.jpg"), b"kept").unwrap();
    let log = base.join("chroot.log");
    let fakes = base.join("fakes.sh");
    std::fs::write(&fakes, format!("chroot() {{ echo \"chroot $*\" >> '{}'; shift 3; \"$@\"; }}\n", slash(&log))).unwrap();
    let env = [("KONAK_MNT", slash(&mnt)), ("BASH_ENV", slash(&fakes))];
    let (ok_code, ok_text) = run(&bash, &base, crate::apps::PROBE_SH, &["nextcloud", "33", "33", "nc_files"], &env, &[]);
    let left = names(&good);
    // A mount point with nothing mounted where the app cannot write (here: not even there).
    let (bad_code, bad_text) = run(&bash, &base, crate::apps::PROBE_SH, &["nextcloud", "33", "33", "nc_files", "other"], &env, &[]);
    let (bad_id, _) = run(&bash, &base, crate::apps::PROBE_SH, &["../x", "33", "33", "nc_files"], &env, &[]);
    let (bad_var, _) = run(&bash, &base, crate::apps::PROBE_SH, &["nextcloud", "33", "33", "../etc"], &env, &[]);
    let chroot = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(ok_code, 0, "{ok_text}");
    assert_eq!(left, ["photo.jpg"], "nothing left behind");
    assert_eq!(bad_code, 7, "{bad_text}");
    assert!(bad_text.lines().any(|l| l == "not writable: other"), "{bad_text}");
    assert_eq!((bad_id, bad_var), (2, 2));
    assert!(chroot.lines().next().is_some_and(|l| l.starts_with("chroot --userspec=33:33 --groups=33 / bash -c ")), "{chroot}");
}

/// `apps::PROBE_SH`: a folder that cannot keep two names that differ only in case is named apart
/// (`no case: <var>`), and a probe folder a killed run left behind is removed by the next probe.
#[test]
fn the_write_probe_tells_a_case_blind_folder_apart_and_clears_a_leftover() {
    let Some(bash) = git_bash() else {
        eprintln!("Git for Windows' bash not found: skipped");
        return;
    };
    let base = temp("write-probe-case");
    let mnt = base.join("mnt");
    let sensitive = mnt.join("nextcloud").join("nc_files");
    let blind = mnt.join("nextcloud").join("nc_other");
    std::fs::create_dir_all(&sensitive).unwrap();
    std::fs::create_dir_all(&blind).unwrap();
    crate::paths::set_case_sensitive(&sensitive).unwrap();
    std::fs::create_dir_all(sensitive.join(".konak-write-test-Ab12Cd")).unwrap();
    std::fs::write(sensitive.join(".konak-write-test-Ab12Cd").join("x"), b"").unwrap();
    let fakes = base.join("fakes.sh");
    std::fs::write(&fakes, "chroot() { shift 3; \"$@\"; }
").unwrap();
    let env = [("KONAK_MNT", slash(&mnt)), ("BASH_ENV", slash(&fakes))];
    let (ok_code, ok_text) = run(&bash, &base, crate::apps::PROBE_SH, &["nextcloud", "33", "33", "nc_files"], &env, &[]);
    let left = names(&sensitive);
    let (blind_code, blind_text) = run(&bash, &base, crate::apps::PROBE_SH, &["nextcloud", "33", "33", "nc_files", "nc_other"], &env, &[]);
    let blind_left = names(&blind);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(ok_code, 0, "{ok_text}");
    assert!(left.is_empty(), "the leftover is gone and nothing new is left: {left:?}");
    assert_eq!(blind_code, 7, "{blind_text}");
    assert!(blind_text.lines().any(|l| l == "no case: nc_other"), "{blind_text}");
    assert!(blind_left.is_empty(), "{blind_left:?}");
}
