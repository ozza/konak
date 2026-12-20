//! The one redactor. Everything Konak returns to the UI or to MCP clients (logs, error text) passes
//! through it. It masks the secret values generated for installed apps (read from their `.env`
//! files inside the distro) and anything that looks like `password=...`, `token: ...`,
//! `scheme://user:password@host`, `Authorization: <scheme> <credentials>`, `?key=...`, `?code=...`,
//! `?state=...`, a `Cookie:`/`Set-Cookie:` value, a Nextcloud share link `/s/<token>`, an Immich
//! shared link `/share/<key>`, an Uptime Kuma push URL `/api/push/<token>`, a Mealie recipe share link or a Linkding feed
//! link `/feeds/<key>/...`, an Audiobookshelf share link `/share/<slug>`, RSS feed link `/feed/<slug>` or
//! public session link `/public/session/<id>` or stream link `/hls/<id>/...`.

use crate::catalog::AppDefinition;
use crate::paths::Paths;
use crate::records::{self, Loaded};
use crate::{catalog, shell};
use regex::Regex;
use std::sync::OnceLock;

pub const MASK: &str = "[redacted]";

pub struct Redactor {
    /// Known secret values, longest first so a value that contains another is masked whole.
    secrets: Vec<String>,
}

/// Each pattern captures (1) the text kept before the secret, (2) the secret, and optionally (3) the
/// text kept after it.
fn patterns() -> &'static [Regex; 14] {
    static P: OnceLock<[Regex; 14]> = OnceLock::new();
    P.get_or_init(|| {
        [
            // key=value / key: value / "key": "value", where the key mentions a secret-ish word.
            Regex::new(r#"(?i)(\b[\w.-]*(?:password|passwd|pwd|secret|token|api[_-]?key|access[_-]?key|private[_-]?key)[\w.-]*["']?\s*[:=]\s*["']?)([^\s"'&,;]+)"#).unwrap(),
            // Credentials inside URLs.
            Regex::new(r"(?i)(\b[a-z][a-z0-9+.-]*://[^\s/:@]+:)([^\s/@]+)(@)").unwrap(),
            // HTTP Authorization headers, `Authorization: <scheme> <credentials>`; the scheme stays.
            Regex::new(r#"(?i)(\b(?:proxy-)?authorization["']?\s*[:=]\s*["']?(?:[a-z][\w-]*\s+)?)([^\s"',;]+)"#).unwrap(),
            // A bare `key` query parameter (API keys in URLs).
            Regex::new(r#"(?i)([?&]key=)([^\s&#"']+)"#).unwrap(),
            // Nextcloud public share links, `/s/<token>`.
            Regex::new(r"(/s/)([A-Za-z0-9]{10,})").unwrap(),
            // Uptime Kuma push monitors, `/api/push/<token>`.
            Regex::new(r"(/api/push/)([A-Za-z0-9_-]{8,})").unwrap(),
            // Reset, activation and OAuth codes in query strings (Forgejo `/user/recover_account?code=`).
            Regex::new(r#"(?i)([?&](?:code|state)=)([^\s&#"']+)"#).unwrap(),
            // Mealie recipe share links, `/g/<group>/shared/r/<uuid>` and `/api/recipes/shared/<uuid>`.
            Regex::new(r"(/shared/(?:r/|recipes/)?)([0-9a-fA-F-]{36})").unwrap(),
            // Linkding RSS feed links, `/feeds/<key>/all|unread|shared`; the public `/feeds/shared` has no key.
            Regex::new(r"(/feeds/)([^/\s?#]+)(/(?:all|unread|shared)\b)").unwrap(),
            // Share and feed links at the root of a web path: Immich `/share/<key>`, Audiobookshelf `/share/<slug>`,
            // `/public/share/<slug>` and `/feed/<slug>` (its slug is 10 random characters by default). Anchored to
            // the path's start, so file paths such as `/usr/share/zoneinfo/...` stay readable.
            Regex::new(r#"((?:^|[\s"'=(]|://[^/\s]+)(?:/public)?/(?:share|feed)/)([A-Za-z0-9_-]{8,})"#).unwrap(),
            // Audiobookshelf's log line for a feed request.
            Regex::new(r"(?i)(\brequesting rss feed (?:episode )?)([^\s/]+)").unwrap(),
            // Audiobookshelf playback sessions that need no sign-in, `/public/session/<id>`.
            Regex::new(r"(/public/session/)([0-9a-fA-F-]{36})").unwrap(),
            // Its HLS streams, `/hls/<session id>/...`, also served without sign-in.
            Regex::new(r"(/hls/)([0-9a-fA-F-]{36})").unwrap(),
            // Session cookies: the whole header value.
            Regex::new(r#"(?i)(\b(?:set-)?cookie["']?\s*[:=]\s*["']?)([^\r\n"]+)"#).unwrap(),
        ]
    })
}

/// Secret values from `.env` text, for the given variable names: only those of the shape Konak
/// generates (`openssl rand -hex 32` in app-install.sh, 64 lower-case hex). A restored backup keeps
/// its `.env` values, and a planted one such as `failed` would otherwise be masked everywhere.
pub fn env_values(env: &str, keys: &[&str]) -> Vec<String> {
    let generated = |v: &str| v.len() == 64 && v.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    env.lines()
        .filter_map(|l| l.split_once('='))
        .filter(|(k, v)| keys.contains(&k.trim()) && generated(v.trim()))
        .map(|(_, v)| v.trim().to_string())
        .collect()
}

/// The names of the secret variables: the catalog's (every revision, so an update through an old
/// one stays masked), and those of every install record, so an app the catalog no longer has stays
/// masked.
pub fn secret_names(paths: &Paths) -> Vec<String> {
    let mut names = catalog::secret_names();
    if let Ok(dir) = std::fs::read_dir(paths.records_dir()) {
        for entry in dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            match records::load(paths, id) {
                Ok(Loaded::Known(r)) => names.extend_from_slice(r.definition.secrets()),
                Ok(Loaded::Newer { serve, .. }) => names.extend(serve.secrets),
                Ok(Loaded::Legacy { secrets, .. }) => names.extend(secrets),
                _ => {}
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

impl Redactor {
    pub fn new(mut secrets: Vec<String>) -> Self {
        // Very short values would mask ordinary words; generated secrets are 64 hex characters.
        secrets.retain(|s| s.len() >= 6);
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        secrets.dedup();
        Redactor { secrets }
    }

    /// Loads the secret values of every app installed in the distro (one wsl call). When the distro
    /// cannot be read, only the generic patterns apply.
    pub fn load(paths: &Paths) -> Self {
        Self::load_with(paths, &[])
    }

    /// Like `load`, with more secret names: those of a definition that is not on disk yet (a
    /// restore's, before its record is written).
    pub fn load_with(paths: &Paths, extra: &[String]) -> Self {
        Self::read(paths, extra, &|script| shell::distro_script(&paths.distro, script, &[])).unwrap_or_else(|_| Redactor::new(vec![]))
    }

    /// `load` for the read paths (diagnose, the MCP read tools, the log preview): the values are
    /// read within `limit`. When the distro does not answer in time, or the read fails, this is an
    /// error (`distro_not_responding`), never a redactor without the values: the caller then
    /// returns nothing the distro said.
    pub fn load_within(paths: &Paths, limit: std::time::Duration) -> Result<Self, String> {
        Self::read(paths, &[], &|script| shell::distro_script_within(&paths.distro, script, &[], limit)).map_err(|_| "distro_not_responding".to_string())
    }

    /// The redactor from the `.env` files `run` reads; an error with wsl's text when the read failed.
    fn read(paths: &Paths, extra: &[String], run: &dyn Fn(&str) -> shell::Out) -> Result<Self, String> {
        let mut names = secret_names(paths);
        names.extend(extra.iter().cloned());
        names.sort();
        names.dedup();
        let keys: Vec<&str> = names.iter().map(String::as_str).collect();
        if keys.is_empty() {
            return Ok(Redactor::new(vec![]));
        }
        let out = run("cat /var/lib/konak/apps/*/.env 2>/dev/null || true\n");
        if !out.ok {
            return Err(out.text);
        }
        Ok(Redactor::new(env_values(&out.text, &keys)))
    }

    pub fn apply(&self, text: &str) -> String {
        let mut s = text.to_string();
        for secret in &self.secrets {
            s = s.replace(secret.as_str(), MASK);
        }
        for p in patterns() {
            s = p.replace_all(&s, |c: &regex::Captures| format!("{}{MASK}{}", &c[1], c.get(3).map_or("", |m| m.as_str()))).into_owned();
        }
        s
    }
}

/// An error as the panel shows it: a locale code (`errors.<code>`), and the technical text apart
/// (redacted), for details on demand. An error that starts with a code (`backup_damaged`,
/// `backup_damaged: the folder is missing`, `busy (...)`) keeps it, with the rest as the detail;
/// any other text becomes `fallback` with the whole text as the detail.
pub fn code_and_detail(error: &str, fallback: &'static str) -> (String, Option<String>) {
    let token: String = error.chars().take_while(|c| c.is_ascii_lowercase() || *c == '_').collect();
    let rest = &error[token.len()..];
    let is_code = (token.contains('_') || token == "busy") && !token.starts_with('_') && (rest.is_empty() || [": ", " (", "; "].iter().any(|p| rest.starts_with(p)));
    let detail = |d: &str| Some(d).filter(|d| !d.is_empty()).map(|d| Redactor::new(vec![]).apply(d));
    if is_code {
        (token, detail(rest.strip_prefix(": ").unwrap_or(rest).trim()))
    } else {
        (fallback.to_string(), detail(error.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_split_into_a_code_and_a_detail() {
        let f = |e: &str| code_and_detail(e, "restore_app_failed");
        assert_eq!(f("restore_app_exists"), ("restore_app_exists".into(), None));
        assert_eq!(f("busy"), ("busy".into(), None));
        assert_eq!(f("backup_damaged: volume db is missing"), ("backup_damaged".into(), Some("volume db is missing".into())));
        assert_eq!(f("restore_app_unhealthy: immich did not answer; rolling back failed: x"), ("restore_app_unhealthy".into(), Some("immich did not answer; rolling back failed: x".into())));
        assert_eq!(f("backup_damaged (tar: bad header)"), ("backup_damaged".into(), Some("(tar: bad header)".into())));
        assert_eq!(f("cannot write the backup file: password=hunter22"), ("restore_app_failed".into(), Some("cannot write the backup file: password=[redacted]".into())));
        assert_eq!(f("stop of nextcloud failed"), ("restore_app_failed".into(), Some("stop of nextcloud failed".into())));
        assert_eq!(f("immich_server exited"), ("restore_app_failed".into(), Some("immich_server exited".into())));
    }

    /// The read paths (diagnose, the MCP read tools, the log preview) load the secret values within
    /// a limit; a distro that does not answer, or a read that fails, is an error, never a redactor
    /// that knows no secret value.
    #[test]
    fn a_hung_distro_gives_no_redactor() {
        let paths = crate::settings::tests::temp_paths("redact-hung");
        let hang = shell::fake::hanging_wsl("redact");
        let started = std::time::Instant::now();
        let p = paths.clone();
        let out = std::thread::spawn(move || {
            let _wsl = shell::fake::wsl_program(&hang);
            Redactor::load_within(&p, std::time::Duration::from_secs(2)).map(|_| ())
        });
        while !out.is_finished() && started.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(out.is_finished(), "the load still runs after {:?}", started.elapsed());
        assert_eq!(out.join().unwrap().unwrap_err(), "distro_not_responding");
        // wsl.exe cannot be run: no redactor either.
        assert!(Redactor::load_within(&paths, std::time::Duration::from_secs(2)).is_err());
        // An answer masks the values it holds.
        let _fake = shell::fake::distro(|_, _| shell::Out { ok: true, code: Some(0), text: format!("DB_PASSWORD={}\n", "0123456789abcdef".repeat(4)) });
        let r = Redactor::load_within(&paths, std::time::Duration::from_secs(2)).unwrap();
        assert_eq!(r.apply(&format!("pw {}", "0123456789abcdef".repeat(4))), "pw [redacted]");
    }

    #[test]
    fn redactor_knows_record_secrets() {
        let paths = crate::settings::tests::temp_paths("redact-record");
        let mut rec = crate::records::from_catalog(catalog::get("jellyfin").unwrap());
        rec.definition.definition_mut().secrets.push("ONLY_IN_RECORD".into());
        crate::records::save(&paths, &rec).unwrap();
        let names = secret_names(&paths);
        assert!(names.iter().any(|n| n == "ONLY_IN_RECORD"));
        let keys: Vec<&str> = names.iter().map(String::as_str).collect();
        let v = "abcdef1234567890".repeat(4);
        let r = Redactor::new(env_values(&format!("ONLY_IN_RECORD={v}\n"), &keys));
        assert_eq!(r.apply(&format!("value {v}")), "value [redacted]");
    }

    /// Only values of the shape Konak generates (`openssl rand -hex 32`) are taken from `.env`: a
    /// backup can carry any value, and one like `failed` or a container name would otherwise be
    /// masked in every log and error from then on.
    #[test]
    fn only_generated_values_are_taken_from_env_files() {
        let (a, b) = ("0123456789abcdef".repeat(4), "feedfacecafebeef".repeat(4));
        let env = format!("DB_PASSWORD={a}\nADMIN_TOKEN={b}\nPLANTED=failed\nLONG=nextcloud-db-1-container\nUPPER={}\nHEXWORD=deadbeef\n", a.to_uppercase());
        // `HEXWORD`: lower-case hex but not 64 long, so a planted `cafe` cannot mask every "cafe" in a reply.
        let values = env_values(&env, &["DB_PASSWORD", "ADMIN_TOKEN", "PLANTED", "LONG", "UPPER", "HEXWORD"]);
        assert_eq!(values, [a.clone(), b.clone()]);
        let r = Redactor::new(values);
        assert_eq!(r.apply(&format!("install failed: nextcloud-db-1-container exited ({a})")), "install failed: nextcloud-db-1-container exited ([redacted])");
    }

    /// The redactor takes its names from the whole catalog (old revisions included, 12-04-update F8),
    /// not only from the current definitions.
    #[test]
    fn the_redactor_knows_every_catalog_secret_name() {
        let paths = crate::settings::tests::temp_paths("redact-names");
        let names = secret_names(&paths);
        let missing: Vec<_> = catalog::secret_names().into_iter().filter(|n| !names.contains(n)).collect();
        assert!(missing.is_empty(), "{missing:?}");
    }

    #[test]
    fn masks_known_values_and_patterns() {
        let (a, b) = ("0123456789abcdef".repeat(4), "feedfacecafebeef".repeat(4));
        let env = format!("KONAK_HOST=x.local\nDB_PASSWORD={a}\nADMIN_TOKEN={b}\nSHORT=abc\n");
        let r = Redactor::new(env_values(&env, &["DB_PASSWORD", "ADMIN_TOKEN", "SHORT"]));
        let out = r.apply(&format!("connecting with {a}; header {b}; abc stays"));
        assert_eq!(out, "connecting with [redacted]; header [redacted]; abc stays");

        let cases = [
            ("password=hunter22 next", "password=[redacted] next"),
            ("DB_PASSWORD: s3cr3t", "DB_PASSWORD: [redacted]"),
            (r#"{"admin_token": "abc123", "user": "bob"}"#, r#"{"admin_token": "[redacted]", "user": "bob"}"#),
            ("?api_key=XYZ&x=1", "?api_key=[redacted]&x=1"),
            ("postgres://immich:pw123@db:5432/immich", "postgres://immich:[redacted]@db:5432/immich"),
            ("Secret = value", "Secret = [redacted]"),
            ("nothing to see here", "nothing to see here"),
            // Authorization headers keep the scheme, lose the credentials.
            ("Authorization: Bearer eyJhbGciOi.abc-def_1", "Authorization: Bearer [redacted]"),
            ("authorization: Basic dXNlcjpwYXNz==", "authorization: Basic [redacted]"),
            (r#"{"Authorization": "token abc123"}"#, r#"{"Authorization": "token [redacted]"}"#),
            ("Proxy-Authorization: Negotiate YIIG", "Proxy-Authorization: Negotiate [redacted]"),
            ("Authorization: opaque123", "Authorization: [redacted]"),
            // A bare key query parameter, not other parameters that end in "key".
            ("GET /api?key=AIzaSyA1b2&format=json", "GET /api?key=[redacted]&format=json"),
            ("/x?a=1&key=abc#frag", "/x?a=1&key=[redacted]#frag"),
            ("?monkey=banana", "?monkey=banana"),
            // Nextcloud share links; short paths stay.
            ("GET /s/Ab3dE6fG9hJ2kLm HTTP/1.1", "GET /s/[redacted] HTTP/1.1"),
            ("https://cloud.local/index.php/s/qwertyuiopASDFG/download", "https://cloud.local/index.php/s/[redacted]/download"),
            ("/s/short", "/s/short"),
            // Immich shared links; short paths stay.
            ("GET /share/AbCdEf0123456789_-xyz HTTP/1.1", "GET /share/[redacted] HTTP/1.1"),
            ("/share/albums", "/share/albums"),
            // Uptime Kuma push URLs; short paths stay.
            ("GET /api/push/Xk3vQ9pL2mZ8?status=up&msg=OK HTTP/1.1", "GET /api/push/[redacted]?status=up&msg=OK HTTP/1.1"),
            ("/api/push/abc", "/api/push/abc"),
            // Reset, activation and OAuth codes.
            ("GET /user/recover_account?code=9f8e7d6c5b4a HTTP/1.1", "GET /user/recover_account?code=[redacted] HTTP/1.1"),
            ("/user/activate?code=abc123&lang=en", "/user/activate?code=[redacted]&lang=en"),
            ("/login/oauth/callback?state=xyz&code=q1w2e3", "/login/oauth/callback?state=[redacted]&code=[redacted]"),
            ("?zipcode=12345", "?zipcode=12345"),
            // Mealie recipe share links; a short or other path stays.
            ("GET /g/home/shared/r/3f2b8c1e-9a4d-4e6f-8b7a-1c2d3e4f5a6b HTTP/1.1", "GET /g/home/shared/r/[redacted] HTTP/1.1"),
            ("/api/recipes/shared/3f2b8c1e-9a4d-4e6f-8b7a-1c2d3e4f5a6b", "/api/recipes/shared/[redacted]"),
            ("/g/home/shared/r", "/g/home/shared/r"),
            // Linkding feed links; the public shared feed has no key and stays.
            ("GET /feeds/3f9a1c0d7b2e4a58c6d1e9f0a7b3c2d4e5f60718/unread HTTP/1.1", "GET /feeds/[redacted]/unread HTTP/1.1"),
            ("/feeds/3f9a1c0d7b2e4a58/all?limit=10", "/feeds/[redacted]/all?limit=10"),
            ("/feeds/shared", "/feeds/shared"),
            // Audiobookshelf share, feed and public session links; short paths stay. A token in a stream URL
            // is masked by the generic key rule.
            ("GET /share/k3Jx9Qa7Zp/track/0 HTTP/1.1", "GET /share/[redacted]/track/0 HTTP/1.1"),
            ("/feed/Ab12Cd34Ef56", "/feed/[redacted]"),
            ("/share/albums", "/share/albums"),
            ("https://audiobooks.local/public/share/k3Jx9Qa7Zp/cover", "https://audiobooks.local/public/share/[redacted]/cover"),
            ("url=/feed/Ab12Cd34Ef56/item/1", "url=/feed/[redacted]/item/1"),
            // File paths that contain share or feed stay readable.
            ("Error opening data file /usr/share/tesseract-ocr/5/tessdata/tur.traineddata", "Error opening data file /usr/share/tesseract-ocr/5/tessdata/tur.traineddata"),
            ("/usr/share/zoneinfo/Europe/Istanbul", "/usr/share/zoneinfo/Europe/Istanbul"),
            ("cp /usr/local/share/ca-certificates/konak.crt", "cp /usr/local/share/ca-certificates/konak.crt"),
            ("Failed to update RSS feed settings", "Failed to update RSS feed settings"),
            ("[Server] Requesting rss feed my-books", "[Server] Requesting rss feed [redacted]"),
            ("Requesting rss feed episode my-books/ep1/file.mp3", "Requesting rss feed episode [redacted]/ep1/file.mp3"),
            ("GET /public/session/3f2b8c1e-9a4d-4e6f-8b7a-1c2d3e4f5a6b/track/1 HTTP/1.1", "GET /public/session/[redacted]/track/1 HTTP/1.1"),
            ("GET /hls/3f2b8c1e-9a4d-4e6f-8b7a-1c2d3e4f5a6b/output.m3u8 HTTP/1.1", "GET /hls/[redacted]/output.m3u8 HTTP/1.1"),
            ("GET /api/items/x/file/12?token=eyJhbGciOi.abc HTTP/1.1", "GET /api/items/x/file/12?token=[redacted] HTTP/1.1"),
            // Session cookies.
            ("Cookie: i_like_gitea=0a1b2c3d; lang=en-US", "Cookie: [redacted]"),
            ("set-cookie: oc_sessionPassphrase=Zx9; path=/; HttpOnly", "set-cookie: [redacted]"),
            (r#"{"Cookie": "immich_access_token=abc"}"#, r#"{"Cookie": "[redacted]"}"#),
        ];
        for (input, want) in cases {
            assert_eq!(Redactor::new(vec![]).apply(input), want, "{input}");
        }
    }
}
