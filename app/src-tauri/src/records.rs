//! One frozen install record per installed app: the definition it was installed from, so later
//! catalog changes never silently change a running app. A record file is never overwritten by a
//! Konak that does not understand its format, and never replaced when it cannot be read.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::catalog::Manifest;
use crate::paths::Paths;
use crate::settings::write_atomic;

/// The record format this build writes and understands.
pub const FORMAT: u32 = 1;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InstallRecord {
    pub format: u32,
    /// The catalog revision the definition was taken from; `None` for records made without one.
    pub revision: Option<u32>,
    pub definition: Manifest,
}

/// The part of a definition that routing and health checks need; read leniently so a newer
/// format's record still lets the app start, stop and be routed.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Serve {
    pub port: u16,
    #[serde(default)]
    pub https: bool,
    pub health_path: String,
    #[serde(default)]
    pub secrets: Vec<String>,
}

impl From<&Manifest> for Serve {
    fn from(m: &Manifest) -> Self {
        Serve { port: m.port, https: m.https, health_path: m.health_path.clone(), secrets: m.secrets.clone() }
    }
}

#[derive(Debug, PartialEq)]
pub enum Loaded {
    Known(InstallRecord),
    Newer { format: u32, serve: Serve },
    Missing,
}

fn file(paths: &Paths, id: &str) -> Result<PathBuf, String> {
    if !crate::catalog::valid_label(id) {
        return Err("record_unreadable".into());
    }
    Ok(paths.records_dir().join(format!("{id}.json")))
}

fn prev_file(path: &std::path::Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".prev");
    PathBuf::from(s)
}

pub fn from_catalog(m: &Manifest) -> InstallRecord {
    InstallRecord { format: FORMAT, revision: Some(m.revision), definition: m.clone() }
}

pub fn load(paths: &Paths, id: &str) -> Result<Loaded, String> {
    let path = file(paths, id)?;
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Loaded::Missing),
        Err(e) => return Err(unreadable(paths, id, &e.to_string())),
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| unreadable(paths, id, &e.to_string()))?;
    let format = value.get("format").and_then(|f| f.as_u64()).ok_or_else(|| unreadable(paths, id, "no format"))?;
    if format > u64::from(FORMAT) {
        let serve = value
            .get("definition")
            .cloned()
            .and_then(|d| serde_json::from_value::<Serve>(d).ok())
            .ok_or_else(|| unreadable(paths, id, "newer record without a readable definition"))?;
        return Ok(Loaded::Newer { format: format as u32, serve });
    }
    let rec = serde_json::from_value::<InstallRecord>(value).map_err(|e| unreadable(paths, id, &e.to_string()))?;
    Ok(Loaded::Known(rec))
}

/// Logs why a record is unreadable once per process and record; the supervisor tick, the app list
/// and the redactor load records again and again, and the log has no rotation.
fn unreadable(paths: &Paths, id: &str, why: &str) -> String {
    static LOGGED: std::sync::Mutex<Vec<(PathBuf, String)>> = std::sync::Mutex::new(Vec::new());
    let key = (paths.home.clone(), id.to_string());
    let first = {
        let mut seen = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
        let first = !seen.contains(&key);
        if first {
            seen.push(key);
        }
        first
    };
    if first {
        crate::log(paths, &format!("record {id}: unreadable: {why}"));
    }
    "record_unreadable".into()
}

fn encode(rec: &InstallRecord) -> Result<Vec<u8>, String> {
    serde_json::to_vec_pretty(rec).map_err(|e| e.to_string())
}

pub fn save(paths: &Paths, rec: &InstallRecord) -> Result<(), String> {
    let path = file(paths, &rec.definition.id)?;
    match load(paths, &rec.definition.id)? {
        Loaded::Newer { .. } => return Err("record_newer".into()),
        Loaded::Known(_) => {
            std::fs::copy(&path, prev_file(&path)).map_err(|e| e.to_string())?;
        }
        Loaded::Missing => {}
    }
    write_atomic(&path, &encode(rec)?).map_err(|e| e.to_string())
}

/// Writes only when no file exists. The content goes to a temp file first, then a hard link
/// creates the target, which fails when the target exists, so a concurrent writer is never replaced.
pub fn save_new(paths: &Paths, rec: &InstallRecord) -> Result<bool, String> {
    let path = file(paths, &rec.definition.id)?;
    if path.exists() {
        return Ok(false);
    }
    let tmp = path.with_extension(format!("new{}", std::process::id()));
    write_atomic(&tmp, &encode(rec)?).map_err(|e| e.to_string())?;
    let linked = std::fs::hard_link(&tmp, &path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

pub fn remove(paths: &Paths, id: &str) -> Result<(), String> {
    let path = file(paths, id)?;
    for p in [path.clone(), prev_file(&path)] {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::tests::temp_paths;

    fn rec(revision: u32) -> InstallRecord {
        let mut r = from_catalog(&crate::catalog::all()[0]);
        r.revision = Some(revision);
        r
    }

    fn id() -> String {
        crate::catalog::all()[0].id.clone()
    }

    fn path(paths: &Paths) -> PathBuf {
        paths.records_dir().join(format!("{}.json", id()))
    }

    #[test]
    fn missing_record_loads_as_missing() {
        let paths = temp_paths("rec-missing");
        assert_eq!(load(&paths, &id()), Ok(Loaded::Missing));
    }

    #[test]
    fn saved_record_loads_back_equal() {
        let paths = temp_paths("rec-roundtrip");
        let r = rec(3);
        save(&paths, &r).unwrap();
        assert_eq!(load(&paths, &id()), Ok(Loaded::Known(r)));
    }

    #[test]
    fn newer_format_loads_serve_only() {
        let paths = temp_paths("rec-newer");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        let json = r#"{"format":2,"revision":7,"definition":{"port":17105,"https":true,"health_path":"/x","secrets":["A"],"future":1},"other":true}"#;
        std::fs::write(path(&paths), json).unwrap();
        match load(&paths, &id()).unwrap() {
            Loaded::Newer { format, serve } => {
                assert_eq!(format, 2);
                assert_eq!(serve.port, 17105);
                assert!(serve.https);
                assert_eq!(serve.health_path, "/x");
                assert_eq!(serve.secrets, vec!["A".to_string()]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn unreadable_record_is_an_error_and_left_alone() {
        let paths = temp_paths("rec-bad");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(path(&paths), "{oops").unwrap();
        assert_eq!(load(&paths, &id()), Err("record_unreadable".to_string()));
        assert_eq!(save(&paths, &rec(1)), Err("record_unreadable".to_string()));
        assert_eq!(std::fs::read(path(&paths)).unwrap(), b"{oops");
    }

    #[test]
    fn an_unreadable_record_is_logged_once_per_process() {
        let paths = temp_paths("rec-log-once");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(path(&paths), "{oops").unwrap();
        for _ in 0..5 {
            assert_eq!(load(&paths, &id()), Err("record_unreadable".to_string()));
        }
        let log = std::fs::read_to_string(paths.install_log()).unwrap();
        assert_eq!(log.matches("unreadable").count(), 1, "{log}");
    }

    #[test]
    fn save_keeps_the_previous_file() {
        let paths = temp_paths("rec-prev");
        save(&paths, &rec(1)).unwrap();
        save(&paths, &rec(2)).unwrap();
        let prev: InstallRecord = serde_json::from_slice(&std::fs::read(prev_file(&path(&paths))).unwrap()).unwrap();
        assert_eq!(prev.revision, Some(1));
        assert_eq!(load(&paths, &id()), Ok(Loaded::Known(rec(2))));
    }

    #[test]
    fn save_refuses_over_a_newer_format() {
        let paths = temp_paths("rec-refuse");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        let json = r#"{"format":2,"definition":{"port":1,"health_path":"/"}}"#;
        std::fs::write(path(&paths), json).unwrap();
        assert_eq!(save(&paths, &rec(1)), Err("record_newer".to_string()));
        assert_eq!(std::fs::read_to_string(path(&paths)).unwrap(), json);
    }

    #[test]
    fn save_new_does_not_replace() {
        let paths = temp_paths("rec-new");
        assert_eq!(save_new(&paths, &rec(1)), Ok(true));
        assert_eq!(save_new(&paths, &rec(2)), Ok(false));
        assert_eq!(load(&paths, &id()), Ok(Loaded::Known(rec(1))));
        let leftovers = std::fs::read_dir(paths.records_dir()).unwrap().count();
        assert_eq!(leftovers, 1, "temp file removed");
    }

    #[test]
    fn remove_deletes_both_files() {
        let paths = temp_paths("rec-remove");
        save(&paths, &rec(1)).unwrap();
        save(&paths, &rec(2)).unwrap();
        remove(&paths, &id()).unwrap();
        assert!(!path(&paths).exists() && !prev_file(&path(&paths)).exists());
        remove(&paths, &id()).unwrap();
    }
}
