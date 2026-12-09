use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn main() {
    tauri_build::build();
    catalog_entries();
    catalog_apps();
}

/// Writes `$OUT_DIR/catalog_entries.rs`: every `catalog/<id>/` (the current definition, `None`) and
/// every `catalog/<id>/old/<rev>/` (`Some(rev)`), each as `(id, rev, app.json, compose.yml)` embedded
/// with `include_str!`. `catalog::ENTRIES` includes it.
fn catalog_entries() {
    println!("cargo:rerun-if-changed=catalog");
    let root = Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("catalog");
    let mut ids: Vec<String> = dirs(&root).into_iter().map(|(name, _)| name).collect();
    ids.sort();

    let mut out = String::from("&[\n");
    let mut entry = |id: &str, rev: Option<u32>, dir: &Path| {
        let file = |name: &str| {
            let p = dir.join(name);
            assert!(p.is_file(), "catalog: {} is missing", p.display());
            format!("{:?}", p.to_str().expect("catalog paths are UTF-8"))
        };
        writeln!(out, "    ({id:?}, {rev:?}, include_str!({}), include_str!({})),", file("app.json"), file("compose.yml")).unwrap();
    };
    for id in &ids {
        let dir = root.join(id);
        entry(id, None, &dir);
        let mut old: Vec<(u32, PathBuf)> = dirs(&dir.join("old"))
            .into_iter()
            .map(|(name, path)| (name.parse().unwrap_or_else(|_| panic!("catalog: {} is not a revision", path.display())), path))
            .collect();
        old.sort();
        for (rev, path) in old {
            entry(id, Some(rev), &path);
        }
    }
    out.push_str("]\n");
    let dest = Path::new(&std::env::var("OUT_DIR").unwrap()).join("catalog_entries.rs");
    std::fs::write(dest, out).unwrap();
}

/// Writes `$OUT_DIR/catalog_apps.rs`: every `catalog/<id>/`'s folder-level files (`meta.json`,
/// `locales/en.json`, `locales/tr.json`) as a `catalog::AppFiles`, ids sorted, embedded with
/// `include_str!`. `catalog::APPS` includes it.
fn catalog_apps() {
    let root = Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("catalog");
    let mut apps = dirs(&root);
    apps.sort();
    let mut out = String::from("&[\n");
    for (id, dir) in apps {
        let file = |name: &str| {
            let p = dir.join(name);
            assert!(p.is_file(), "catalog: {} is missing", p.display());
            format!("{:?}", p.to_str().expect("catalog paths are UTF-8"))
        };
        let (meta, en, tr) = (file("meta.json"), file("locales/en.json"), file("locales/tr.json"));
        writeln!(out, "    AppFiles {{ id: {id:?}, meta: include_str!({meta}), en: include_str!({en}), tr: include_str!({tr}) }},").unwrap();
    }
    out.push_str("]\n");
    std::fs::write(Path::new(&std::env::var("OUT_DIR").unwrap()).join("catalog_apps.rs"), out).unwrap();
}

/// The subdirectories of `dir` (none when it does not exist), as (name, path).
fn dirs(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(read) = std::fs::read_dir(dir) else { return vec![] };
    read.map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .map(|p| (p.file_name().unwrap().to_str().expect("catalog names are UTF-8").to_string(), p))
        .collect()
}
