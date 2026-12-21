//! The app catalog, embedded in the binary: `catalog/<id>/app.json` (the manifest) and
//! `catalog/<id>/compose.yml` (the upstream compose file, images pinned by digest) make an app's
//! definition. Beside them, outside the definition and its hash: `meta.json` (category, tile colour,
//! panel order) and `locales/en.json`, `locales/tr.json` (display texts, what the panel reads as
//! `apps.<id>.*`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// Every definition under `catalog/` as an `Entry`, written by `build.rs`. Adding an app: create
/// `catalog/<id>/` with its `meta.json` and `locales/`. Changing one: move its files to
/// `catalog/<id>/old/<rev>/` first.
const ENTRIES: &[Entry] = include!(concat!(env!("OUT_DIR"), "/catalog_entries.rs"));

/// One app's folder-level files, written by build.rs (ids sorted by name).
pub struct AppFiles<'a> {
    pub id: &'a str,
    pub meta: &'a str,
    pub en: &'a str,
    pub tr: &'a str,
}

const APPS: &[AppFiles] = include!(concat!(env!("OUT_DIR"), "/catalog_apps.rs"));

/// An app's `meta.json`: how the panel presents it. Not part of the definition or its hash.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Meta {
    /// The key under `panel.category` in the central locale files.
    pub category: String,
    /// Tile colour behind the app's initial, `#rrggbb`; white text on it passes 4.5:1.
    pub color: String,
    /// Panel order, ascending; ties by id.
    pub order: u32,
}

/// The `meta.json` of an app; `None` for an id without a catalog folder.
pub fn meta(id: &str) -> Option<&'static Meta> {
    static METAS: OnceLock<Vec<(&str, Meta)>> = OnceLock::new();
    // Embedded files are validated by the unit tests, so a failure here is a build mistake.
    let metas = METAS.get_or_init(|| APPS.iter().map(|a| (a.id, serde_json::from_str(a.meta).expect("invalid meta.json"))).collect());
    metas.iter().find(|(i, _)| *i == id).map(|(_, m)| m)
}

/// An app's display text from its locale files. `key` is the part after `apps.<id>.`, e.g. `name`;
/// Turkish first when asked, then English. `None` for an unknown app or key.
pub fn text(id: &str, turkish: bool, key: &str) -> Option<String> {
    APPS.iter().find(|a| a.id == id).and_then(|a| text_of(a, turkish, key))
}

fn text_of(app: &AppFiles, turkish: bool, key: &str) -> Option<String> {
    let lookup = |file: &str| {
        let v: serde_json::Value = serde_json::from_str(file).unwrap_or_default();
        key.split('.').try_fold(&v, |v, part| v.get(part)).and_then(|v| v.as_str()).map(String::from)
    };
    turkish.then(|| lookup(app.tr)).flatten().or_else(|| lookup(app.en))
}

/// The shell hooks of a definition, the contents of `hooks/<name>.sh` beside its `app.json`
/// (`None`: no such file). They fill the `Definition` fields of the same name.
#[derive(Clone, Copy, Default)]
pub struct Hooks<'a> {
    pub after_state_rewind: Option<&'a str>,
    pub post_rename: Option<&'a str>,
    pub migration_probe: Option<&'a str>,
}

/// The file names allowed in a definition's `hooks/` folder.
pub const HOOK_FILES: [&str; 3] = ["after_state_rewind.sh", "post_rename.sh", "migration_probe.sh"];

/// One embedded definition: app id, `None` for the current one or `Some(rev)` for `old/<rev>/`,
/// the contents of app.json and compose.yml, and its hook files.
#[derive(Clone, Copy)]
pub struct Entry<'a> {
    pub id: &'a str,
    pub rev: Option<u32>,
    pub app: &'a str,
    pub compose: &'a str,
    pub hooks: Hooks<'a>,
}

/// Host ports for apps come from this block, chosen like the fallback web ports
/// (`WebPorts::FALLBACKS`): below 32768, where Linux's default ephemeral range starts, so outside it
/// in NAT mode and outside the 44620-48715 range mirrored WSL reserves on Windows (the old 47100-47199
/// block lay inside it); below the Windows dynamic range (49152+); outside the dev PC's
/// `excludedportrange` entries (5357, 13508, blocks from 50000 up); away from the fallback web ports
/// and from ports other software commonly holds (3000, 8080, 8096, ...).
pub const PORT_RANGE: std::ops::RangeInclusive<u16> = 17100..=17199;
/// The app port block before 2026-11-27. Records made then hold one of its ports, and keep it: only a
/// port Konak assigns comes from `PORT_RANGE`. konak-boot.sh's stale-forward pattern names both blocks
/// (test `boot_prunes_stale_forwards_of_both_port_blocks_only`).
pub const OLD_PORT_RANGE: std::ops::RangeInclusive<u16> = 47100..=47199;
/// An app served by the LAN IP (`lan_access`) is served there on its app port plus this, so
/// `PORT_RANGE` maps to 17200-17299 (`lan_port`). Not on the app port itself: in mirrored WSL mode a
/// distro listener on 127.0.0.1 (the app's own publish) holds its port on the Windows LAN IP too.
pub const LAN_PORT_OFFSET: u16 = 100;

/// The port an app is served on by the LAN IP: its app port plus `LAN_PORT_OFFSET`.
pub const fn lan_port(app_port: u16) -> u16 {
    app_port.saturating_add(LAN_PORT_OFFSET)
}

/// Collections the user owns and several apps may use: what a `library` storage entry names.
pub const LIBRARIES: [&str; 2] = ["media", "photos"];

/// What an app keeps at one declared path.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq)]
#[serde(tag = "role", rename_all = "snake_case", deny_unknown_fields)]
pub enum Storage {
    /// Settings and databases the app cannot rebuild; `path` is relative to the app's state store.
    State { path: String },
    /// What the app rebuilds (thumbnails, transcodes, models); `path` is relative to its cache dir.
    /// `seed`: empty files Konak makes in that folder when missing, before the app starts
    /// (marker files an app checks for at start, which an emptied cache would lack).
    Cache {
        path: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        seed: Vec<String>,
    },
    /// Files the user puts into this one app: a Windows folder, mounted with this owner and mode; nothing in it can run (`noexec`, `nosuid`, `nodev`).
    Content { owner: u32, mode: String },
    /// A collection the user owns (one of `LIBRARIES`), mounted with this owner and mode; nothing in it can run (`noexec`, `nosuid`, `nodev`).
    Library { library: String, access: Access, owner: u32, mode: String },
}

/// The first account of an app that has no first-visitor admin page: the app creates it at its first
/// start from env values (the app's `env` passes both to its own variables), and the panel shows the
/// user and the generated password until the app is claimed.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FirstLogin {
    /// The user name, shown as plain text: 1-64 characters of A-Z a-z 0-9 . _ @ + -.
    pub user: String,
    /// The name of the entry of `secrets` that holds the password (Konak generates it at install).
    pub password: String,
}

#[derive(Serialize, Deserialize, JsonSchema, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Ro,
    Rw,
}

mod fields {
    use super::*;

    /// One app's definition: the parsed `app.json` with its compose file and hooks. Its fields are read
    /// only here, in `catalog`; the engine sees a `Manifest`, and reads it through `AppDefinition`.
    /// Reachable outside `catalog` only in tests, which build and edit definitions field by field.
    #[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq)]
    #[serde(deny_unknown_fields)]
    pub struct Definition {
        /// The app's id: a DNS label, also its folder name in the catalog.
        pub id: String,
        /// The definition format this app is written in. Leave it out for the current format (1).
        #[serde(default = "format_1", skip_serializing_if = "is_format_1")]
        pub format: u32,
        /// The name the app announces on the LAN until the user renames it: a DNS label other than `konak`.
        pub default_name: String,
        /// Bumped whenever this definition changes in a way an installed app must be able to tell;
        /// starts at 1.
        #[schemars(range(min = 1))]
        pub revision: u32,
        /// The host port on 127.0.0.1. 0 (left out of the JSON) in a published definition: Konak assigns it
        /// at install (`apps::port_for`) and the install record keeps it.
        #[serde(default, skip_serializing_if = "is_unassigned")]
        pub port: u16,
        /// Whether the app must be served over HTTPS (Konak's local certificate authority).
        #[serde(default)]
        pub https: bool,
        /// Whether the app can also be served by the PC's LAN IP (`http://<LAN IP>:<port>`), for devices
        /// that cannot resolve `.local` names, once claimed and only over HTTP. An app that pins its
        /// allowed hosts or origins adds `${KONAK_LAN_URL}` to them in `env` or `claimed_env`.
        #[serde(default, skip_serializing_if = "is_false")]
        #[schemars(extend("default" = false))]
        pub lan_access: bool,
        /// Claimed right after the install, skipping the setup on this PC (`http://localhost:<port>`):
        /// for apps whose first visitor gets no special rights and whose web app works only over HTTPS
        /// (for example, one that refuses to create an account over plain http, even on localhost).
        #[serde(default)]
        pub claim_at_install: bool,
        /// The web path Konak polls to know the app is healthy: absolute, of A-Z a-z 0-9 / . _ - only.
        pub health_path: String,
        /// The env variable names Konak generates random secrets for.
        #[serde(default)]
        pub secrets: Vec<String>,
        /// For an app whose first account comes from env values (no first-visitor admin page): its user,
        /// and the entry of `secrets` that holds its password. The panel shows both until the app is
        /// claimed, so the app needs `claim_at_install` false. Leave it out otherwise.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub first_login: Option<FirstLogin>,
        /// Env var name -> what the app keeps at that path. The compose file may bind only these.
        #[serde(default)]
        pub storage: BTreeMap<String, Storage>,
        /// The uid/gid the app's processes run as; required with content or a writable library.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub runs_as: Option<(u32, u32)>,
        /// Bash run in the app directory (like `post_rename`) after its state went back in time while
        /// its content did not (rollback, Undo, restore of state only); required with content or a
        /// writable library.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub after_state_rewind: Option<String>,
        /// How long the after-rewind script (`hooks/after_state_rewind.sh`) may run, in seconds (1-86400):
        /// a rescan of a large content folder can take a long time. Leave it out for the default (1800).
        #[serde(default = "default_rewind_timeout_s", skip_serializing_if = "is_default_rewind_timeout_s")]
        pub after_state_rewind_timeout_s: u32,
        /// The memory the app needs, in MB: a PC with less memory than this cannot install it.
        pub min_ram_mb: u32,
        /// Env var name -> value; `${KONAK_HOST}` (`name.local`), `${KONAK_HOSTPORT}` (with the web port
        /// when it is not the default), `${KONAK_URL}`, `${KONAK_LAN_URL}` (`http://<LAN IP>:<port>`, empty
        /// without a LAN IP; read only here and in `claimed_env`) and `${KONAK_PROXY_NET}` are filled in at
        /// install time.
        #[serde(default)]
        pub env: BTreeMap<String, String>,
        /// Like `env`, but written only once the app is claimed (its admin account exists), e.g. to
        /// close open registration. Compose files read these with a `${NAME:-default}` fallback.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        pub claimed_env: BTreeMap<String, String>,
        /// Bash run in the app directory (with `.env` loaded) after a rename has recreated the containers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub post_rename: Option<String>,
        /// Comes from `compose.yml`, never from `app.json`; serialized so an install record can keep it.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        pub compose: String,
        /// The lowest revision this one can be updated from directly. Leave it out for revision 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub from: Option<u32>,
        /// Whether updating to this revision changes the app in a way the user must confirm.
        #[serde(default)]
        pub breaking: bool,
        /// Whether this revision is a security fix, shown as such in the update notice.
        #[serde(default)]
        pub security: bool,
        /// Image reference without digest -> authored version (`docker.io/library/postgres` -> `16.4`);
        /// required for revision > 1.
        #[serde(default)]
        pub images: BTreeMap<String, String>,
        /// Bash run in the app directory with `.env` exported; exit 0 means the data migration is done.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub migration_probe: Option<String>,
        /// How long, in seconds, the app may take to become healthy (1-86400).
        #[serde(default = "default_health_timeout_s")]
        pub health_timeout_s: u32,
    }
}

#[cfg(not(test))]
use fields::Definition;
#[cfg(test)]
pub use fields::Definition;

/// An app as the engine sees it: a `Definition` read through `AppDefinition`, written only through the
/// named methods below. Serialized as the definition itself, so its JSON (records, backups, update
/// copies, `definition_hash`) is the definition's.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(transparent)]
pub struct Manifest(Definition);

/// A point in an app's life where Konak runs the app's own script, if it ships one. Closed: a new
/// moment is added with the first app that needs it. The default for every moment is nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moment {
    AfterRewind,
    AfterRename,
    MigrationCheck,
}

impl Moment {
    /// Every moment, in the order of `HOOK_FILES`.
    pub const ALL: [Moment; 3] = [Moment::AfterRewind, Moment::AfterRename, Moment::MigrationCheck];

    /// The file in the app's `hooks/` folder that fills this moment; fixed, because the definition's hash covers it.
    pub fn file_name(self) -> &'static str {
        match self {
            Moment::AfterRewind => "after_state_rewind.sh",
            Moment::AfterRename => "post_rename.sh",
            Moment::MigrationCheck => "migration_probe.sh",
        }
    }
}

/// Everything an app can tell Konak. The engine reads an app only through this trait; the one
/// implementation is the parsed definition folder (`Manifest`), so an app stays data.
pub trait AppDefinition {
    /// The app's id: a DNS label, also its folder name in the catalog.
    fn id(&self) -> &str;
    /// The name the app announces on the LAN until the user renames it.
    fn default_name(&self) -> &str;
    /// A number the app raises whenever an installed copy must be able to tell this definition changed.
    fn revision(&self) -> u32;
    /// The definition format the app is written in; a newer one than Konak knows means "update Konak first".
    fn format(&self) -> u32;
    /// The app's host port on 127.0.0.1: 0 in a published definition, assigned by Konak at install.
    fn port(&self) -> u16;
    /// Whether the app must be served over HTTPS (Konak's local certificate authority).
    fn https(&self) -> bool;
    /// Whether the app can also be served by the PC's LAN IP once claimed (HTTP apps only).
    fn lan_access(&self) -> bool;
    /// Whether Konak claims the app right after install, because its web app only works over HTTPS.
    fn claim_at_install(&self) -> bool;
    /// The web path Konak polls to know the app is healthy.
    fn health_path(&self) -> &str;
    /// How long, in seconds, the app may take to become healthy.
    fn health_timeout_s(&self) -> u32;
    /// The env variable names Konak generates random secrets for.
    fn secrets(&self) -> &[String];
    /// The app's first account, when it comes from env values rather than a first-visitor admin page:
    /// its user, and the entry of `secrets` holding its generated password. While the app is not
    /// claimed, the panel shows the user and, on request, the password (read from the app's `.env` in
    /// the distro, never kept on Windows, never sent to MCP); after the claim the app owns it.
    fn first_login(&self) -> Option<&FirstLogin>;
    /// Env variable name to what the app keeps at that path (state, cache, content or a library).
    fn storage(&self) -> &BTreeMap<String, Storage>;
    /// The uid and gid the app's processes run as, when it keeps content or writes a library.
    fn runs_as(&self) -> Option<(u32, u32)>;
    /// The memory the app needs, in MB: a PC with less memory than this cannot install it; a smaller WSL share only gets a warning.
    fn min_ram_mb(&self) -> u32;
    /// Env variables written to the app's `.env` at install, with Konak's placeholders filled in.
    fn env(&self) -> &BTreeMap<String, String>;
    /// Env variables written only once the app is claimed (its admin account exists).
    fn claimed_env(&self) -> &BTreeMap<String, String>;
    /// The compose file text that runs the app.
    fn compose(&self) -> &str;
    /// The lowest revision this one can be updated from directly; `None` at revision 1.
    fn from(&self) -> Option<u32>;
    /// Whether updating to this revision changes the app in a way the user must confirm.
    fn breaking(&self) -> bool;
    /// Whether this revision is a security fix, shown as such in the update notice.
    fn security(&self) -> bool;
    /// Image reference without digest to its authored version, so Konak can show what an update changes.
    fn images(&self) -> &BTreeMap<String, String>;
    /// How long, in seconds, the app's `AfterRewind` script may run (default 1800, 30 min).
    fn after_state_rewind_timeout_s(&self) -> u32;
    /// The app's bash script for a moment, or `None` when it ships none (then Konak does nothing). Each runs
    /// as root in the app's directory with its `.env` exported:
    /// - `AfterRewind` (`after_state_rewind.sh`): when the app's state went back in time but its files did
    ///   not (Undo, a failed update, a restore); only for an app with content or a writable library, and only
    ///   while the app is up (a stopped app runs it at its next start); limited by
    ///   `after_state_rewind_timeout_s`; a failure in an Undo, update or restore is shown as a note, at a start
    ///   it is only logged and the script runs again at the next start, so it must be safe to run again.
    /// - `AfterRename` (`post_rename.sh`): after the containers were recreated by a rename, a re-render after
    ///   a claim, a postponed re-render, a restore, or an update's rewind (even with the name unchanged); gets
    ///   the `.env` with the current name; no time limit of its own; a failure fails that operation (a rename
    ///   is rendered back to the old name); it must be safe to run again.
    /// - `MigrationCheck` (`migration_probe.sh`): on every render that starts the app (install, rename, claim,
    ///   restore, update), after the health check and before `AfterRename`, to tell a data migration is done;
    ///   retried every 5 s until it exits 0, sharing one deadline of `health_timeout_s` with the health wait;
    ///   if it never passes, the render fails (an update is rolled back).
    fn hook(&self, moment: Moment) -> Option<&str>;
}

impl AppDefinition for Manifest {
    fn id(&self) -> &str {
        &self.0.id
    }
    fn default_name(&self) -> &str {
        &self.0.default_name
    }
    fn revision(&self) -> u32 {
        self.0.revision
    }
    fn format(&self) -> u32 {
        self.0.format
    }
    fn port(&self) -> u16 {
        self.0.port
    }
    fn https(&self) -> bool {
        self.0.https
    }
    fn lan_access(&self) -> bool {
        self.0.lan_access
    }
    fn claim_at_install(&self) -> bool {
        self.0.claim_at_install
    }
    fn health_path(&self) -> &str {
        &self.0.health_path
    }
    fn health_timeout_s(&self) -> u32 {
        self.0.health_timeout_s
    }
    fn secrets(&self) -> &[String] {
        &self.0.secrets
    }
    fn first_login(&self) -> Option<&FirstLogin> {
        self.0.first_login.as_ref()
    }
    fn storage(&self) -> &BTreeMap<String, Storage> {
        &self.0.storage
    }
    fn runs_as(&self) -> Option<(u32, u32)> {
        self.0.runs_as
    }
    fn min_ram_mb(&self) -> u32 {
        self.0.min_ram_mb
    }
    fn env(&self) -> &BTreeMap<String, String> {
        &self.0.env
    }
    fn claimed_env(&self) -> &BTreeMap<String, String> {
        &self.0.claimed_env
    }
    fn compose(&self) -> &str {
        &self.0.compose
    }
    fn from(&self) -> Option<u32> {
        self.0.from
    }
    fn breaking(&self) -> bool {
        self.0.breaking
    }
    fn security(&self) -> bool {
        self.0.security
    }
    fn images(&self) -> &BTreeMap<String, String> {
        &self.0.images
    }
    fn after_state_rewind_timeout_s(&self) -> u32 {
        self.0.after_state_rewind_timeout_s
    }
    fn hook(&self, moment: Moment) -> Option<&str> {
        match moment {
            Moment::AfterRewind => self.0.after_state_rewind.as_deref(),
            Moment::AfterRename => self.0.post_rename.as_deref(),
            Moment::MigrationCheck => self.0.migration_probe.as_deref(),
        }
    }
}

/// The definition format this Konak understands. Raised when a definition may carry something an
/// older Konak would misread or could not judge (a new field, storage role, library or compose key).
/// Format 1 stays open until the first release is tagged: no older Konak exists before that, so fields
/// added until then stay in format 1.
pub const FORMAT: u32 = 1;

fn format_1() -> u32 {
    1
}

fn is_format_1(format: &u32) -> bool {
    *format == 1
}

/// The JSON Schema of an `app.json`, for editors and authors: derived from `Definition` and `Storage`
/// (the descriptions are their doc comments), without the keys `parse_entry` refuses in an `app.json`
/// (`port` is assigned at install, `compose` comes from `compose.yml`, hooks from `hooks/<name>.sh`).
/// `catalog/app.schema.json` is this, pretty-printed (`print_app_schema` regenerates it).
pub fn app_json_schema() -> serde_json::Value {
    let mut schema = serde_json::to_value(schemars::schema_for!(Definition)).expect("a schema is JSON");
    let root = schema.as_object_mut().expect("a schema is an object");
    let properties = root.get_mut("properties").and_then(|p| p.as_object_mut()).expect("a definition has properties");
    for key in ["port", "compose"].into_iter().chain(HOOK_FILES.iter().map(|f| f.trim_end_matches(".sh"))) {
        properties.remove(key);
    }
    root.insert("title".into(), "Konak app.json".into());
    root.insert("description".into(), "One app's definition: the `app.json` in `catalog/<id>/`.".into());
    schema
}

/// `definition.format` of a raw definition value; 1 when absent. A non-numeric or negative value is
/// also read as 1; the typed parse then refuses it.
pub fn definition_format(definition: &serde_json::Value) -> u64 {
    definition.get("format").and_then(|f| f.as_u64()).unwrap_or(1)
}

fn default_health_timeout_s() -> u32 {
    300
}

/// The hook time limit of a definition that names none.
pub(crate) const DEFAULT_REWIND_TIMEOUT_S: u32 = 1800;

fn default_rewind_timeout_s() -> u32 {
    DEFAULT_REWIND_TIMEOUT_S
}

fn is_default_rewind_timeout_s(t: &u32) -> bool {
    *t == DEFAULT_REWIND_TIMEOUT_S
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A published definition's port: none yet.
fn is_unassigned(port: &u16) -> bool {
    *port == 0
}

/// Images whose data an update may have to migrate: a definition above revision 1 that runs one
/// needs a `migration_probe`. The last part of the repository, exactly: the official names and the
/// common ones that spell the name out or name a variant (`bitnami/postgresql`, `mongodb/mongodb-community-server`).
const DB_IMAGES: [&str; 9] = ["postgres", "postgresql", "mariadb", "mariadb-galera", "mysql", "mongo", "mongodb", "mongodb-community-server", "mongodb-enterprise-server"];

/// `.local` name rule, also used for app ids: a DNS label in lower case.
pub fn valid_label(s: &str) -> bool {
    let b = s.as_bytes();
    let edge = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    !b.is_empty() && b.len() <= 63 && edge(b[0]) && edge(b[b.len() - 1]) && b.iter().all(|&c| edge(c) || c == b'-')
}

pub(crate) fn valid_env_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b[0].is_ascii_uppercase() && b.iter().all(|&c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
}

/// Names special to bash, glibc and the dynamic linker, temp files, the docker and podman CLIs or
/// docker-compose. `.env` is exported
/// into the root shells that run an app's hooks (after `DOCKER_HOST` is set), and docker-compose
/// reads `COMPOSE_*` from it: a storage variable named `PATH` would make every hook command run
/// from a folder the app's container writes.
fn reserved_env_name(s: &str) -> bool {
    const NAMES: [&str; 13] = ["PATH", "HOME", "IFS", "ENV", "SHELLOPTS", "BASHOPTS", "PS4", "CDPATH", "TMPDIR", "GCONV_PATH", "GLIBC_TUNABLES", "LOCPATH", "NLSPATH"];
    const PREFIXES: [&str; 7] = ["LD_", "BASH_", "DOCKER_", "COMPOSE_", "MALLOC_", "PODMAN_", "CONTAINERS_"];
    NAMES.contains(&s) || PREFIXES.iter().any(|p| s.starts_with(p))
}

/// A definition without hook files: `parse_entry` of just app.json and compose.yml.
pub fn parse(id: &str, json: &str, compose: &str) -> Result<Manifest, String> {
    parse_entry(&Entry { id, rev: None, app: json, compose, hooks: Hooks::default() })
}

/// Parses and validates one definition; its hooks come from the files in `e.hooks`, never from
/// app.json.
pub fn parse_entry(e: &Entry) -> Result<Manifest, String> {
    let (id, json) = (e.id, e.app);
    let err = |msg: &str| Err(format!("{id}: {msg}"));
    let raw: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("{id}: {e}"))?;
    // Before the fields are read: a newer format may carry fields this Konak does not know.
    let format = definition_format(&raw);
    if format > u64::from(FORMAT) {
        return err(&format!("this definition needs a newer Konak (format {format})"));
    }
    if format == 0 {
        return err("format 0 is not a definition format");
    }
    let mut m: Manifest = serde_json::from_str(json).map_err(|e| format!("{id}: {e}"))?;
    if HOOK_FILES.iter().any(|f| raw.get(f.trim_end_matches(".sh")).is_some()) {
        return err("hooks come from hooks/<name>.sh, not app.json");
    }
    for (name, text) in [("after_state_rewind", e.hooks.after_state_rewind), ("post_rename", e.hooks.post_rename), ("migration_probe", e.hooks.migration_probe)] {
        if text == Some("") {
            return err(&format!("hooks/{name}.sh is empty"));
        }
        // Fed to bash byte for byte: a CR would end each command with it, a BOM would start the script.
        if text.is_some_and(|t| t.contains('\r')) {
            return err(&format!("hooks/{name}.sh has a CR (Windows line ends); save it with LF only"));
        }
        if text.is_some_and(|t| t.starts_with('\u{feff}')) {
            return err(&format!("hooks/{name}.sh starts with a BOM; save it as UTF-8 without one"));
        }
    }
    m.0.after_state_rewind = e.hooks.after_state_rewind.map(String::from);
    m.0.post_rename = e.hooks.post_rename.map(String::from);
    m.0.migration_probe = e.hooks.migration_probe.map(String::from);
    if !m.0.compose.is_empty() {
        return err("compose comes from compose.yml, not app.json");
    }
    if m.0.port != 0 {
        return err("port is assigned at install, not in app.json");
    }
    m.0.compose = e.compose.to_string();
    if m.0.id != id {
        return err("id must match its folder");
    }
    validate(&m).map_err(|e| format!("{id}: {e}"))?;
    Ok(m)
}

/// Everything a definition must satisfy, whether it comes from the embedded catalog or from a
/// backup's record: ids and names that are safe in paths and scripts, ports, env names, storage
/// (`validate_storage`, `check_contract`), images pinned by digest, the app port on 127.0.0.1.
pub fn validate(m: &Manifest) -> Result<(), String> {
    let err = |msg: &str| Err(msg.to_string());
    if m.0.format == 0 {
        return err("format 0 is not a definition format");
    }
    if !valid_label(&m.0.id) {
        return err("id must be a DNS label");
    }
    if !valid_label(&m.0.default_name) || m.0.default_name == "konak" {
        return err("default_name must be a DNS label other than konak");
    }
    // 0: a published definition, whose port is assigned at install. A record made before 2026-11-27
    // holds a port of the old block (`OLD_PORT_RANGE`), which the app keeps.
    if m.0.port != 0 && !PORT_RANGE.contains(&m.0.port) && !OLD_PORT_RANGE.contains(&m.0.port) {
        return Err(format!("port must be inside {}-{} (or {}-{}, before 2026-11-27)", PORT_RANGE.start(), PORT_RANGE.end(), OLD_PORT_RANGE.start(), OLD_PORT_RANGE.end()));
    }
    // It ends up in a curl URL inside the distro: no query strings, quotes or shell characters.
    let path_char = |c: char| c.is_ascii_alphanumeric() || "/._-".contains(c);
    if !m.0.health_path.starts_with('/') || !m.0.health_path.chars().all(path_char) {
        return err("health_path must be an absolute path of A-Z a-z 0-9 / . _ -");
    }
    // app-install.sh's deadline for the health check and the migration probe.
    if !(1..=86400).contains(&m.0.health_timeout_s) {
        return err("health_timeout_s must be 1-86400");
    }
    // HOOK_SH (apps.rs) takes at most six digits.
    if !(1..=86400).contains(&m.0.after_state_rewind_timeout_s) {
        return err("after_state_rewind_timeout_s must be 1-86400");
    }
    // KONAK_* names are set by Konak itself; reserved ones would change the shells and tools.
    let mut names: Vec<&String> = m.0.secrets.iter().chain(m.0.storage.keys()).chain(m.0.env.keys()).chain(m.0.claimed_env.keys()).collect();
    if let Some(bad) = names.iter().find(|n| !valid_env_name(n) || n.starts_with("KONAK_") || reserved_env_name(n)) {
        return err(&format!("bad env var name {bad}"));
    }
    let total = names.len();
    names.sort();
    names.dedup();
    if names.len() != total {
        // Duplicates across secrets/storage/env/claimed_env would silently override each other in .env.
        return err("an env var name is used twice");
    }
    validate_storage(m)?;
    if m.0.env.values().chain(m.0.claimed_env.values()).any(|v| v.contains('\n') || v.contains('\r')) {
        return err("env values must be single-line");
    }
    // docker-compose resolves a `.env` line's `$NAME` against the lines above it only, and Konak
    // writes `env` and `claimed_env` right after its placeholders (`apps::ENV_PLACEHOLDERS`), before
    // `KONAK_TZ`, the secrets and storage: any other name would reach the app as "".
    for (key, vars) in [("env", &m.0.env), ("claimed_env", &m.0.claimed_env)] {
        if let Some(name) = vars.iter().find(|(_, v)| names_an_unwritten_variable(v)).map(|(n, _)| n) {
            let names = crate::apps::ENV_PLACEHOLDERS.join(", ");
            return err(&format!("{key} {name}: env values may name only the variables Konak writes before them ({names}); reference other variables (such as a secret or KONAK_TZ) in compose.yml"));
        }
    }
    match (m.0.revision, m.0.from) {
        (0, _) => return err("revision must be 1 or above"),
        (1, Some(_)) => return err("from must be empty for revision 1"),
        (r, Some(f)) if f == 0 || f >= r => return err("from must be a revision below this one"),
        _ => {}
    }
    if m.0.revision > 1 && m.0.images.is_empty() {
        return err("images must list the image versions above revision 1");
    }
    // Every image's version is authored above revision 1, so the breaking-diff floor sees a major
    // bump of any of them (a database image's too, not only the app's).
    if m.0.revision > 1 {
        if let Some(repo) = compose_images(&m.0.compose).iter().map(|i| image_repository(i)).find(|r| !m.0.images.contains_key(*r)) {
            return err(&format!("images must list the version of {repo} above revision 1"));
        }
    }
    for line in m.0.compose.lines().map(str::trim) {
        if let Some(image) = line.strip_prefix("image:") {
            if m.0.revision > 1 && m.0.migration_probe.is_none() && is_db_image(image_repository(image.trim().trim_matches(|c| c == '"' || c == '\''))) {
                return err(&format!("a database image above revision 1 needs a migration_probe: {}", image.trim()));
            }
        }
        if line.contains("${KONAK_PORT}") && !line.contains("127.0.0.1:${KONAK_PORT}") {
            return err("the app port must bind 127.0.0.1");
        }
    }
    if m.0.env.values().chain(m.0.claimed_env.values()).any(|v| v.contains("KONAK_LAN_URL")) && !m.0.lan_access {
        return err("env uses ${KONAK_LAN_URL} but lan_access is not true");
    }
    // Konak's certificates cover `.local` names only: an HTTPS app has no address by IP.
    if m.0.lan_access && m.0.https {
        return err("lan_access is for HTTP apps only (https is true)");
    }
    // A LAN IP change re-renders only the apps whose env uses it (`apps::uses_lan_url`).
    if m.0.compose.contains("KONAK_LAN_URL") || Moment::ALL.iter().any(|&h| m.hook(h).is_some_and(|t| t.contains("KONAK_LAN_URL"))) {
        return err("KONAK_LAN_URL is read only in env and claimed_env, not in compose.yml or a hook");
    }
    if let Some(f) = &m.0.first_login {
        if !m.0.secrets.contains(&f.password) {
            return err(&format!("first_login.password {:?} must name an entry of secrets", f.password));
        }
        // The password is shown until the claim: the app must not be on the LAN before it is changed.
        if m.0.claim_at_install {
            return err("first_login needs claim_at_install false (the app stays on this PC until its password is changed)");
        }
        if !valid_first_login_user(&f.user) {
            return err("first_login.user must be 1-64 characters of A-Z a-z 0-9 . _ @ + - (it is shown as plain text)");
        }
    }
    check_images_and_ports(&m.0.compose)?;
    check_contract(m)
}

/// Whether an env value holds a `$NAME` or `${NAME...}` whose NAME is not one of
/// `apps::ENV_PLACEHOLDERS` (`$$` is a literal `$`).
fn names_an_unwritten_variable(value: &str) -> bool {
    let b = value.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' {
            let start = match b.get(i + 1) {
                Some(b'$') => {
                    i += 2;
                    continue;
                }
                Some(b'{') => i + 2,
                Some(c) if c.is_ascii_alphabetic() || *c == b'_' => i + 1,
                _ => {
                    i += 1;
                    continue;
                }
            };
            let len = b[start..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count();
            if !crate::apps::ENV_PLACEHOLDERS.contains(&&value[start..start + len]) {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// A `first_login` user the panel can show as it is: no space, markup, placeholder or control character.
fn valid_first_login_user(user: &str) -> bool {
    (1..=64).contains(&user.len()) && user.bytes().all(|b| b.is_ascii_alphanumeric() || b"._@+-".contains(&b))
}

/// The shape of each storage entry: relative paths without `.`/`..` steps, a known library, a mode
/// of 0700-0777; at least one state entry (an app without one would have nothing to snapshot); no
/// state or cache path inside another of the same role; cache seeds that are plain file names.
fn validate_storage(m: &Manifest) -> Result<(), String> {
    let mode_ok = |mode: &str| mode.len() == 4 && mode.starts_with("07") && mode.bytes().skip(2).all(|b| (b'0'..=b'7').contains(&b));
    let path_ok = |p: &str| !p.is_empty() && p.split('/').all(|c| !c.is_empty() && c != "." && c != ".." && c.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)));
    for (var, s) in &m.0.storage {
        match s {
            Storage::State { path } | Storage::Cache { path, .. } if !path_ok(path) => {
                return Err(format!("storage {var}: path must be relative, of A-Z a-z 0-9 . _ - and /, without . or .. steps"));
            }
            // One folder at the top of the app folder: a restore checks only the top of what it
            // extracts, and a backup may hold a link below the top (entry-rule.sh), so a nested
            // state path `a/b` could arrive as a link `a/b -> ..` and bind the whole app folder,
            // with its .env and compose.yml, into a container.
            Storage::State { path } if path.contains('/') => return Err(format!("storage {var}: a state path is one folder name, without /")),
            Storage::Library { library, .. } if !LIBRARIES.contains(&library.as_str()) => return Err(format!("storage {var}: unknown library {library}")),
            Storage::Content { mode, .. } | Storage::Library { mode, .. } if !mode_ok(mode) => {
                return Err(format!("storage {var}: mode {mode} must be octal 0700-0777"));
            }
            // Plain file names: app-install.sh makes them inside the cache folder, nowhere else.
            Storage::Cache { seed, .. } if seed.iter().enumerate().any(|(i, f)| !path_ok(f) || f.contains('/') || seed[..i].contains(f)) => {
                return Err(format!("storage {var}: seed names must be distinct file names of A-Z a-z 0-9 . _ - (not . or ..)"));
            }
            _ => {}
        }
    }
    if !m.0.storage.values().any(|s| matches!(s, Storage::State { .. })) {
        return Err("storage needs at least one state entry".into());
    }
    // A path inside another of the same role would be bound twice and belong to two variables.
    let places: Vec<(&str, &str, &str)> = m
        .0.storage
        .iter()
        .filter_map(|(var, s)| match s {
            Storage::State { path } => Some((var.as_str(), "state", path.as_str())),
            Storage::Cache { path, .. } => Some((var.as_str(), "cache", path.as_str())),
            _ => None,
        })
        .collect();
    let within = |x: &str, y: &str| x == y || y.strip_prefix(x).is_some_and(|r| r.starts_with('/'));
    for (i, (a, role_a, pa)) in places.iter().enumerate() {
        for (b, role_b, pb) in &places[i + 1..] {
            if role_a == role_b && (within(pa, pb) || within(pb, pa)) {
                return Err(format!("storage {a} and {b}: {role_a} paths {pa} and {pb} nest"));
            }
        }
    }
    Ok(())
}

/// The declared storage variables, sorted.
pub fn storage_vars(m: &Manifest) -> Vec<&str> {
    m.0.storage.keys().map(String::as_str).collect()
}

/// The largest compose file Konak reads; today's are a few KiB.
const COMPOSE_MAX_BYTES: usize = 256 * 1024;

/// A compose file as one YAML document, read the way compose reads it. Refused before loading: a
/// file over `COMPOSE_MAX_BYTES`, and any anchor or alias (an alias expands without bound when the
/// document is loaded). Then a parse error, more than one document, a document that is not a
/// mapping and a merge key (`<<`, which this parser does not merge) are errors. A leading byte
/// order mark is skipped.
fn parse_compose(compose: &str) -> Result<yaml_rust2::yaml::Hash, String> {
    use yaml_rust2::parser::{Event, EventReceiver, Parser};
    use yaml_rust2::{Yaml, YamlLoader};
    struct Anchors(bool);
    impl EventReceiver for Anchors {
        fn on_event(&mut self, ev: Event) {
            if let Event::Alias(_) | Event::Scalar(_, _, 1.., _) | Event::SequenceStart(1.., _) | Event::MappingStart(1.., _) = ev {
                self.0 = true;
            }
        }
    }
    if compose.len() > COMPOSE_MAX_BYTES {
        return Err(format!("compose is too large (over {} KiB)", COMPOSE_MAX_BYTES / 1024));
    }
    let text = compose.strip_prefix('\u{feff}').unwrap_or(compose);
    let parse_error = |e: yaml_rust2::ScanError| format!("compose does not parse: {e}");
    let mut anchors = Anchors(false);
    Parser::new_from_str(text).load(&mut anchors, true).map_err(parse_error)?;
    if anchors.0 {
        return Err("compose anchors and aliases (& and *) are not allowed".into());
    }
    let docs = YamlLoader::load_from_str(text).map_err(parse_error)?;
    let [doc] = docs.as_slice() else { return Err("compose must be one YAML document".into()) };
    reject_merge_keys(doc)?;
    match doc {
        Yaml::Hash(top) => Ok(top.clone()),
        _ => Err("compose must be a mapping".into()),
    }
}

/// A mapping key as text; a key that is not a string is an error.
fn yaml_key(k: &yaml_rust2::Yaml) -> Result<&str, String> {
    k.as_str().ok_or_else(|| format!("compose key {k:?} is not a string"))
}

/// The services of a parsed compose file, each a mapping, as (name, service).
fn compose_services(top: &yaml_rust2::yaml::Hash) -> Result<Vec<(&str, &yaml_rust2::yaml::Hash)>, String> {
    use yaml_rust2::Yaml;
    let Some(Yaml::Hash(services)) = top.get(&Yaml::String("services".into())) else { return Err("compose services must be a mapping".into()) };
    services
        .iter()
        .map(|(name, service)| {
            let name = yaml_key(name)?;
            match service {
                Yaml::Hash(s) => Ok((name, s)),
                _ => Err(format!("service {name} must be a mapping")),
            }
        })
        .collect()
}

/// Every service runs an image pinned by digest (`<repo>[:tag]@sha256:<64 hex>`, no `$`, space or
/// `#`) and publishes ports on 127.0.0.1 only (the LAN reaches apps through Caddy); read from the
/// parsed compose file.
fn check_images_and_ports(compose: &str) -> Result<(), String> {
    use yaml_rust2::Yaml;
    static PINNED: OnceLock<regex::Regex> = OnceLock::new();
    let pinned = PINNED.get_or_init(|| regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._/:-]*@sha256:[0-9a-f]{64}$").expect("a valid pattern"));
    let top = parse_compose(compose)?;
    for (name, service) in compose_services(&top)? {
        match service.get(&Yaml::String("image".into())) {
            Some(Yaml::String(image)) if pinned.is_match(image) => {}
            Some(Yaml::String(image)) => return Err(format!("image not pinned by digest: {image}")),
            _ => return Err(format!("service {name} needs an image pinned by digest")),
        }
        match service.get(&Yaml::String("ports".into())) {
            None => {}
            Some(Yaml::Array(ports)) => {
                for port in ports {
                    if !loopback_port(port) {
                        return Err(format!("service {name}: port {port:?} must bind 127.0.0.1"));
                    }
                }
            }
            Some(_) => return Err(format!("service {name}: ports must be a list")),
        }
    }
    Ok(())
}

/// Whether a `ports` entry publishes on 127.0.0.1 only: `127.0.0.1:host:container[/proto]`, or a
/// long-syntax mapping with `host_ip: 127.0.0.1` and only the keys compose defines for it.
fn loopback_port(port: &yaml_rust2::Yaml) -> bool {
    use yaml_rust2::Yaml;
    match port {
        Yaml::String(p) => p.strip_prefix("127.0.0.1:").is_some_and(|rest| rest.contains(':')),
        Yaml::Hash(h) => {
            h.get(&Yaml::String("host_ip".into())).and_then(Yaml::as_str) == Some("127.0.0.1")
                && h.keys().all(|k| matches!(k.as_str(), Some("target" | "published" | "host_ip" | "protocol" | "mode" | "name" | "app_protocol")))
        }
        _ => false,
    }
}

/// The service keys a catalog compose file may use (and any `x-*`); everything else is refused,
/// so nothing reaches the host except through a declared bind (no build context, label file,
/// device, host namespace or extra privilege).
const SERVICE_KEYS: [&str; 28] = [
    "image",
    "container_name",
    "hostname",
    "command",
    "entrypoint",
    "environment",
    "env_file",
    "ports",
    "depends_on",
    "restart",
    "healthcheck",
    "volumes",
    "tmpfs",
    "shm_size",
    "stop_signal",
    "stop_grace_period",
    "user",
    "working_dir",
    "networks",
    "labels",
    "ulimits",
    "mem_limit",
    "cpus",
    "init",
    "read_only",
    "sysctls",
    "extra_hosts",
    "expose",
];

/// Label key prefixes a catalog compose file may not set: compose's own (konak-boot, the install's
/// `probe_target` and the removal scripts find an app's containers by `com.docker.compose.project`,
/// which a spoofed label would point at another app) and Konak's namespace.
const RESERVED_LABELS: [&str; 3] = ["com.docker.compose.", "konak.", "io.konak."];

/// The bind sources of a compose file, read the way compose reads it (`parse_compose`): the source
/// of every service `volumes` entry, short (`src:dst[:mode]`) or long (`type: bind`, `source:`).
/// Fails closed: a top-level key other than `services`, `networks`, `name`, `version` and `x-*`; a
/// network other than a plain bridge (`driver: bridge`, `external: false`; no `name`, which could
/// join another app's network); a `sysctls` key outside `net.*`; a label in `RESERVED_LABELS` or with `$`; a service key
/// outside `SERVICE_KEYS`; the `host` network; an `env_file` other than `.env`; a named, anonymous
/// or image volume; and any item or key the walk does not know are errors.
pub fn compose_bind_sources(compose: &str) -> Result<Vec<String>, String> {
    use yaml_rust2::Yaml;
    let top = parse_compose(compose)?;
    for (k, v) in &top {
        match yaml_key(k)? {
            "services" | "name" | "version" => {}
            "networks" => check_networks(v)?,
            "volumes" => return Err("no top-level volumes: key (named volumes are not allowed)".into()),
            k if k.starts_with("x-") => {}
            k => return Err(format!("top-level key {k} is not allowed")),
        }
    }
    let mut out = vec![];
    for (name, service) in compose_services(&top)? {
        for (k, v) in service {
            match yaml_key(k)? {
                "volumes" => {
                    let Yaml::Array(items) = v else { return Err(format!("service {name}: volumes must be a list")) };
                    for item in items {
                        if let Some(source) = volume_source(item).map_err(|e| format!("service {name}: {e}"))? {
                            out.push(source);
                        }
                    }
                }
                "env_file" => {
                    let ok = match v {
                        Yaml::String(f) => f == ".env",
                        Yaml::Array(files) => files.iter().all(|f| f.as_str() == Some(".env")),
                        _ => false,
                    };
                    if !ok {
                        return Err(format!("service {name}: env_file may only be .env (others are not allowed)"));
                    }
                }
                "sysctls" => {
                    let names: Vec<Option<&str>> = match v {
                        Yaml::Hash(h) => h.keys().map(Yaml::as_str).collect(),
                        Yaml::Array(a) => a.iter().map(|e| e.as_str().map(|e| e.split('=').next().unwrap_or_default())).collect(),
                        _ => vec![None],
                    };
                    if let Some(bad) = names.iter().find(|n| !n.is_some_and(|n| n.starts_with("net."))) {
                        return Err(format!("service {name}: sysctl {bad:?} is not allowed (net.* only)"));
                    }
                }
                "labels" => {
                    let keys: Vec<Option<&str>> = match v {
                        Yaml::Hash(h) => h.keys().map(Yaml::as_str).collect(),
                        Yaml::Array(a) => a.iter().map(|e| e.as_str().map(|e| e.split('=').next().unwrap_or_default())).collect(),
                        _ => vec![None],
                    };
                    // No `$` either: compose fills `${VAR}` in before podman sees the key.
                    if let Some(bad) = keys.iter().find(|k| !k.is_some_and(|k| !k.contains('$') && !RESERVED_LABELS.iter().any(|r| k.starts_with(r)))) {
                        return Err(format!("service {name}: label {bad:?} is not allowed (compose's and Konak's own labels are reserved)"));
                    }
                }
                "networks" => {
                    let host = match v {
                        Yaml::Array(names) => names.iter().any(|n| n.as_str() == Some("host")),
                        Yaml::Hash(names) => names.keys().any(|n| n.as_str() == Some("host")),
                        _ => return Err(format!("service {name}: networks must be a list or a mapping")),
                    };
                    if host {
                        return Err(format!("service {name}: the host network is not allowed"));
                    }
                }
                k if k.starts_with("x-") || SERVICE_KEYS.contains(&k) => {}
                k => return Err(format!("service {name}: {k} is not allowed")),
            }
        }
    }
    Ok(out)
}

/// Top-level networks: plain bridges only (`driver: bridge`, `external: false`). No `name`:
/// compose derives it from the project, and a chosen one could join another app's network.
fn check_networks(v: &yaml_rust2::Yaml) -> Result<(), String> {
    use yaml_rust2::Yaml;
    let Yaml::Hash(networks) = v else { return Err("compose networks must be a mapping".into()) };
    for (name, net) in networks {
        let name = yaml_key(name)?;
        let Yaml::Hash(net) = net else {
            if net.is_null() {
                continue;
            }
            return Err(format!("network {name} must be a mapping"));
        };
        for (k, v) in net {
            let ok = match yaml_key(k)? {
                "driver" => v.as_str() == Some("bridge"),
                "external" => v.as_bool() == Some(false),
                _ => false,
            };
            if !ok {
                return Err(format!("network {name}: {} {v:?} is not allowed (a plain bridge only)", yaml_key(k)?));
            }
        }
    }
    Ok(())
}

/// Any `<<` key anywhere: compose merges it, this parser does not, so what it merges is unseen.
fn reject_merge_keys(y: &yaml_rust2::Yaml) -> Result<(), String> {
    use yaml_rust2::Yaml;
    match y {
        Yaml::Hash(h) => h.iter().try_for_each(|(k, v)| if k.as_str() == Some("<<") { Err("compose merge keys (<<) are not allowed".to_string()) } else { reject_merge_keys(v) }),
        Yaml::Array(a) => a.iter().try_for_each(reject_merge_keys),
        _ => Ok(()),
    }
}

/// The source of one service `volumes` entry; `None` for a tmpfs. A named or image volume, an
/// anonymous one (no source), a key the walk does not know and an item that is neither a string
/// nor a mapping are errors.
fn volume_source(item: &yaml_rust2::Yaml) -> Result<Option<String>, String> {
    use yaml_rust2::Yaml;
    match item {
        Yaml::String(entry) => {
            let source = short_source(entry);
            if source.len() == entry.len() {
                return Err(format!("volume {entry}: anonymous volumes are not allowed"));
            }
            Ok(Some(source))
        }
        Yaml::Hash(h) => {
            let field = |k: &str| h.get(&Yaml::String(k.into()));
            for k in h.keys() {
                if !matches!(k.as_str(), Some("type" | "source" | "target" | "read_only" | "consistency" | "bind" | "tmpfs")) {
                    return Err(format!("volume key {k:?} is not allowed"));
                }
            }
            match field("type").and_then(Yaml::as_str) {
                Some("bind") => match field("source") {
                    Some(Yaml::String(s)) => Ok(Some(s.clone())),
                    _ => Err("a bind volume needs a string source".into()),
                },
                Some("tmpfs") if field("source").is_none() => Ok(None),
                Some("tmpfs") => Err("a tmpfs volume takes no source".into()),
                Some("volume") => Err("named volumes are not allowed".into()),
                Some(t) => Err(format!("volume type {t} is not allowed")),
                None => Err("a long-syntax volume needs a type".into()),
            }
        }
        other => Err(format!("volume entry {other:?} is not a string or a mapping")),
    }
}

/// The source of a short-syntax volume (`src:dst[:mode]`): up to the first `:` outside `${...}`,
/// a Windows drive letter (`C:\x`) kept whole. An entry without `:` (an anonymous volume) is all source.
fn short_source(entry: &str) -> String {
    let b = entry.as_bytes();
    let start = if b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') { 2 } else { 0 };
    let mut depth = 0;
    for (i, c) in entry.char_indices().skip(start) {
        match c {
            '{' if i > 0 && b[i - 1] == b'$' => depth += 1,
            '}' if depth > 0 => depth -= 1,
            ':' if depth == 0 => return entry[..i].to_string(),
            _ => {}
        }
    }
    entry.to_string()
}

/// The container path of one service `volumes` entry: the part after the source in the short syntax
/// (`src:dst[:mode]`), `target` in the long one; `None` for a tmpfs or an entry the walk cannot place.
#[cfg(test)]
fn volume_target(item: &yaml_rust2::Yaml) -> Option<String> {
    use yaml_rust2::Yaml;
    match item {
        Yaml::String(entry) => {
            let rest = entry.get(short_source(entry).len() + 1..)?;
            Some(rest.split(':').next().unwrap_or_default().to_string())
        }
        Yaml::Hash(h) => match h.get(&Yaml::String("type".into())).and_then(Yaml::as_str) {
            Some("bind") => h.get(&Yaml::String("target".into())).and_then(Yaml::as_str).map(String::from),
            _ => None,
        },
        _ => None,
    }
}

/// Per service of a definition: (service, image reference with digest, container paths of the binds of
/// its declared storage variables), read from the parsed compose file. What the release check compares
/// an image's `VOLUME` paths against.
#[cfg(test)]
pub(crate) fn service_storage_targets(m: &Manifest) -> Result<Vec<(String, String, Vec<String>)>, String> {
    use yaml_rust2::Yaml;
    let top = parse_compose(&m.0.compose)?;
    let mut out = vec![];
    for (name, service) in compose_services(&top)? {
        let image = service.get(&Yaml::String("image".into())).and_then(Yaml::as_str).ok_or_else(|| format!("service {name} has no image"))?;
        let mut targets = vec![];
        if let Some(Yaml::Array(items)) = service.get(&Yaml::String("volumes".into())) {
            for item in items {
                let Some(source) = volume_source(item)? else { continue };
                let declared = source.strip_prefix("${").and_then(|r| r.split_once('}')).is_some_and(|(var, _)| m.0.storage.contains_key(var));
                if let (true, Some(target)) = (declared, volume_target(item)) {
                    targets.push(target);
                }
            }
        }
        out.push((name.to_string(), image.to_string(), targets));
    }
    Ok(out)
}

/// The storage contract a definition's compose file must meet: it binds only exactly `${VAR}` of a
/// declared storage variable (no named volume, no `./` folder, no host path, nothing
/// `compose_bind_sources` refuses), and content or a writable library comes with `runs_as` and
/// `after_state_rewind`. Part of `validate`. A sub-folder (`${VAR}/sub`) is refused: a container
/// that writes `${VAR}` could swap `sub` for a symlink, which the host resolves at the next start
/// and so binds any distro path; an entry that needs a sub-folder declares it as its own variable.
pub fn check_contract(m: &Manifest) -> Result<(), String> {
    for source in compose_bind_sources(&m.0.compose)? {
        let s = source.as_str();
        if s.starts_with("./") || s.starts_with("../") || s == "." || s == ".." {
            return Err(format!("bind source {s}: ./ paths are not allowed"));
        }
        let b = s.as_bytes();
        if s.starts_with('/') || s.starts_with('~') || s.contains('\\') || (b.len() > 1 && b[0].is_ascii_alphabetic() && b[1] == b':') {
            return Err(format!("bind source {s}: host paths are not allowed"));
        }
        let form = || format!("bind source {s} must be exactly ${{VAR}} of a declared storage variable");
        let var = s.strip_prefix("${").and_then(|r| r.strip_suffix('}')).ok_or_else(form)?;
        if !valid_env_name(var) {
            return Err(form());
        }
        if !m.0.storage.contains_key(var) {
            return Err(format!("bind source {s}: {var} is not a declared storage variable"));
        }
    }
    let user_files = m.0.storage.values().any(|s| matches!(s, Storage::Content { .. } | Storage::Library { access: Access::Rw, .. }));
    if user_files && m.0.runs_as.is_none() {
        return Err("content or a writable library needs runs_as".into());
    }
    if user_files && m.0.after_state_rewind.is_none() {
        return Err("content or a writable library needs after_state_rewind".into());
    }
    Ok(())
}

/// Every definition of every app: the current ones (in panel order in the embedded catalog, `all`),
/// and the older ones kept so an installed app can be told which revision it runs and how to get
/// from there to the newest.
#[derive(Debug)]
pub struct Catalog {
    current: Vec<Manifest>,
    old: Vec<Manifest>,
}

impl Catalog {
    pub fn all(&self) -> &[Manifest] {
        &self.current
    }

    pub fn get(&self, id: &str) -> Option<&Manifest> {
        self.current.iter().find(|m| m.0.id == id)
    }

    /// Ascending revision; the last is the newest (`get`). Empty for an unknown app.
    pub fn definitions(&self, id: &str) -> Vec<&Manifest> {
        let mut out: Vec<&Manifest> = self.old.iter().filter(|m| m.0.id == id).collect();
        out.sort_by_key(|m| m.0.revision);
        out.extend(self.get(id));
        out
    }

    pub fn definition(&self, id: &str, revision: u32) -> Option<&Manifest> {
        self.definitions(id).into_iter().find(|m| m.0.revision == revision)
    }

    /// The secret variable names of every definition, old revisions included.
    pub fn secret_names(&self) -> Vec<String> {
        self.current.iter().chain(&self.old).flat_map(|m| m.secrets().iter().cloned()).collect()
    }
}

/// `Catalog::secret_names` of the embedded catalog.
pub fn secret_names() -> Vec<String> {
    embedded().secret_names()
}

/// Parses every definition (`parse`), and checks that each `old/<rev>/` holds that revision, below
/// its app's current one, and only once.
pub fn parse_entries(entries: &[Entry]) -> Result<Catalog, String> {
    let mut cat = Catalog { current: vec![], old: vec![] };
    for e in entries {
        let (id, rev) = (e.id, &e.rev);
        let m = parse_entry(e)?;
        match rev {
            None => cat.current.push(m),
            Some(r) if *r != m.0.revision => return Err(format!("{id}: old/{r} holds revision {}", m.0.revision)),
            Some(_) => cat.old.push(m),
        }
    }
    for m in &cat.old {
        let current = cat.get(&m.0.id).ok_or_else(|| format!("{}: old definitions but no current definition", m.0.id))?;
        if m.0.revision >= current.0.revision {
            return Err(format!("{}: old/{} must be below the current revision {}", m.0.id, m.0.revision, current.0.revision));
        }
        if cat.old.iter().filter(|o| o.0.id == m.0.id && o.0.revision == m.0.revision).count() > 1 {
            return Err(format!("{}: revision {} defined twice", m.0.id, m.0.revision));
        }
    }
    Ok(cat)
}

/// Reads a catalog directory laid out like `catalog/` and parses it with `parse_entries`, the
/// function the embedded catalog goes through; for tests over catalogs other than the embedded one.
#[cfg(test)]
pub fn parse_dir(root: &std::path::Path) -> Result<Catalog, String> {
    let read = |p: std::path::PathBuf| std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()));
    let subdirs = |p: std::path::PathBuf| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(p).map(|r| r.map(|e| e.unwrap().path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
    };
    // A hook file: `None` when absent; a file in `hooks/` with any other name is an error.
    let hooks = |dir: std::path::PathBuf| -> Result<[Option<String>; 3], String> {
        let folder = dir.join("hooks");
        if let Ok(read_dir) = std::fs::read_dir(&folder) {
            for f in read_dir.map(|e| e.unwrap().file_name().to_string_lossy().to_string()) {
                if !HOOK_FILES.contains(&f.as_str()) {
                    return Err(format!("{}: {f} is not a hook file", folder.display()));
                }
            }
        }
        let one = |name: &str| std::fs::read_to_string(folder.join(name)).ok();
        Ok([one(HOOK_FILES[0]), one(HOOK_FILES[1]), one(HOOK_FILES[2])])
    };
    type Owned = (String, Option<u32>, String, String, [Option<String>; 3]);
    let mut owned: Vec<Owned> = vec![];
    for dir in subdirs(root.to_path_buf()) {
        let id = dir.file_name().unwrap().to_string_lossy().to_string();
        owned.push((id.clone(), None, read(dir.join("app.json"))?, read(dir.join("compose.yml"))?, hooks(dir.clone())?));
        for old in subdirs(dir.join("old")) {
            let rev = old.file_name().unwrap().to_string_lossy().parse().map_err(|_| format!("{}: not a revision", old.display()))?;
            owned.push((id.clone(), Some(rev), read(old.join("app.json"))?, read(old.join("compose.yml"))?, hooks(old)?));
        }
    }
    let entries: Vec<Entry> = owned
        .iter()
        .map(|(id, rev, app, compose, h)| Entry {
            id,
            rev: *rev,
            app,
            compose,
            hooks: Hooks { after_state_rewind: h[0].as_deref(), post_rename: h[1].as_deref(), migration_probe: h[2].as_deref() },
        })
        .collect();
    parse_entries(&entries)
}

fn embedded() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    // Embedded files are validated by the unit tests, so a failure here is a build mistake.
    CATALOG.get_or_init(|| {
        let mut cat = parse_entries(ENTRIES).expect("invalid catalog entry");
        cat.current.sort_by(|a, b| {
            let order = |m: &Manifest| meta(&m.0.id).map(|x| x.order);
            order(a).cmp(&order(b)).then_with(|| a.0.id.cmp(&b.0.id))
        });
        cat
    })
}

/// The newest definition of every app, in panel order: (`meta.json`'s `order`, id).
pub fn all() -> &'static [Manifest] {
    embedded().all()
}

/// What the panel's catalog list shows of an app (`list_catalog`).
#[derive(Serialize, Debug, PartialEq)]
pub struct PanelApp {
    pub id: String,
    pub default_name: String,
    pub https: bool,
    pub min_ram_mb: u32,
    /// The install makes the app reachable on the LAN at once (`Manifest::claim_at_install`).
    pub claim_at_install: bool,
    /// The app's content and library entries: the Windows folders it uses.
    pub storage: Vec<PanelStorage>,
}

/// A content or library entry of an app, for the panel.
#[derive(Serialize, Debug, PartialEq)]
pub struct PanelStorage {
    pub var: String,
    /// `content` or `library`.
    pub role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<Access>,
}

impl From<&Manifest> for PanelApp {
    fn from(m: &Manifest) -> Self {
        let storage = m
            .0.storage
            .iter()
            .filter_map(|(var, s)| match s {
                Storage::Content { .. } => Some(PanelStorage { var: var.clone(), role: "content", library: None, access: None }),
                Storage::Library { library, access, .. } => Some(PanelStorage { var: var.clone(), role: "library", library: Some(library.clone()), access: Some(*access) }),
                Storage::State { .. } | Storage::Cache { .. } => None,
            })
            .collect();
        PanelApp { id: m.0.id.clone(), default_name: m.0.default_name.clone(), https: m.0.https, min_ram_mb: m.0.min_ram_mb, claim_at_install: m.0.claim_at_install, storage }
    }
}

/// The newest definition of an app.
pub fn get(id: &str) -> Option<&'static Manifest> {
    embedded().get(id)
}

/// Every definition of an app, ascending revision; the last is `get`'s.
pub fn definitions(id: &str) -> Vec<&'static Manifest> {
    embedded().definitions(id)
}

/// Apps that left the catalog. Their frozen fixtures and pins stay, and the tests that compare them with a
/// catalog definition skip them. Add the id here when an app's folder is removed (see `app/README.md`).
#[cfg(test)]
pub(crate) const DEPARTED: &[&str] = &["forgejo"];

/// For the fixture and pin tests: whether `id` left the catalog on purpose. False for an app that is in
/// the catalog; panics for an id that is neither, so a folder deleted or renamed by mistake is caught.
#[cfg(test)]
pub(crate) fn departed(id: &str) -> bool {
    if !definitions(id).is_empty() {
        return false;
    }
    assert!(DEPARTED.contains(&id), "{id} is not in the catalog and not in catalog::DEPARTED: was its folder deleted or renamed by mistake? (an app that left on purpose is added to DEPARTED)");
    true
}

pub fn definition(id: &str, revision: u32) -> Option<&'static Manifest> {
    embedded().definition(id, revision)
}

impl Manifest {
    /// This definition with host port `port`: what an install record keeps of a published one.
    pub fn with_port(&self, port: u16) -> Manifest {
        Manifest(Definition { port, ..self.0.clone() })
    }

    /// This definition running `compose` instead of its own: the record of an app installed before
    /// records existed keeps the compose file it runs.
    pub fn with_compose(&self, compose: &str) -> Manifest {
        Manifest(Definition { compose: compose.to_string(), ..self.0.clone() })
    }

    /// Whether a storage entry mounts the `library` folder.
    pub fn uses_library(&self, library: &str) -> bool {
        self.0.storage.values().any(|s| matches!(s, Storage::Library { library: l, .. } if l == library))
    }

    /// The named volumes compose.yml declares at its top level (`volumes:` / `  db:`).
    pub fn named_volumes(&self) -> Vec<String> {
        let mut out = vec![];
        let mut inside = false;
        for line in self.0.compose.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            if !line.starts_with(' ') {
                inside = line.trim_end() == "volumes:";
            } else if inside && line.starts_with("  ") && !line.starts_with("   ") {
                if let Some((name, _)) = t.split_once(':') {
                    out.push(name.trim().to_string());
                }
            }
        }
        out
    }

    /// The folders at the top of the app's state folder (its subvolume) that its storage uses: the
    /// first path segment of every `state` entry. With `.env` and `compose.yml` they are all a
    /// backup of the app's state holds at the top, so they are what a restore's extract accepts.
    pub fn state_dirs(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .0.storage
            .values()
            .filter_map(|s| match s {
                Storage::State { path } => path.split('/').next().filter(|p| !p.is_empty()).map(String::from),
                _ => None,
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// Tests build a definition field by field, and edit one in place.
#[cfg(test)]
impl Manifest {
    pub fn from_definition(definition: Definition) -> Self {
        Manifest(definition)
    }

    pub fn definition_mut(&mut self) -> &mut Definition {
        &mut self.0
    }
}

/// Whether two definitions are the same apart from `images` and `port`: records of format 1 carry no
/// images, and revision-1 definitions authored them later, so a record installed from a definition is
/// still that definition. The images themselves are pinned in the compose, which is compared. The
/// port is the one Konak assigned at install, which a published definition does not have.
pub fn same_definition(a: &Manifest, b: &Manifest) -> bool {
    let bare = |m: &Manifest| Definition { images: BTreeMap::new(), port: 0, ..m.0.clone() };
    bare(a) == bare(b)
}

/// The sha256 (hex) of a definition's canonical JSON, compose included. The JSON is deterministic:
/// fields come in struct order and the maps are sorted. `catalog/revisions.lock` freezes it per
/// published definition.
pub fn definition_hash(m: &Manifest) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(serde_json::to_vec(m).expect("a manifest serializes")))
}

/// Full image references of a compose file, digest included (`image: "x/y:1@sha256:..." # note` ->
/// `x/y:1@sha256:...`): quotes and trailing comments stripped.
pub(crate) fn compose_image_refs(compose: &str) -> Vec<String> {
    compose
        .lines()
        .filter_map(|l| l.trim().strip_prefix("image:"))
        .map(|i| i.split(" #").next().unwrap_or_default().trim().trim_matches(|c| c == '"' || c == '\'').to_string())
        .collect()
}

/// Image references of a compose file without their digest, e.g. `docker.io/library/postgres:16.4`.
fn compose_images(compose: &str) -> Vec<String> {
    compose_image_refs(compose).into_iter().map(|i| i.split('@').next().unwrap_or_default().to_string()).collect()
}

/// An image reference without tag and digest: `ghcr.io/x/postgres:14-v0` -> `ghcr.io/x/postgres`.
fn image_repository(image: &str) -> &str {
    let image = image.split('@').next().unwrap_or_default();
    match image.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => repo,
        _ => image,
    }
}

/// Whether image repository `repo` is a database's: its last part is one of `DB_IMAGES` exactly
/// (`ghcr.io/x/postgres` is, `x/postgres-exporter` is not).
pub(crate) fn is_db_image(repo: &str) -> bool {
    let name = repo.rsplit('/').next().unwrap_or(repo);
    DB_IMAGES.contains(&name)
}

/// The entries of every `ports:` list in a compose file (`- 127.0.0.1:${KONAK_PORT}:80`, quotes
/// stripped). A line-based reading, like `Manifest::named_volumes`: it understands block lists and
/// one-line `[a, b]` lists, not anchors, merges or long-form port mappings.
fn published_ports(compose: &str) -> Vec<String> {
    let clean = |s: &str| s.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
    let mut out = vec![];
    let mut block_indent: Option<usize> = None;
    for line in compose.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if let Some(parent) = block_indent {
            if indent >= parent && t.starts_with("- ") {
                out.push(clean(t[2..].split(" #").next().unwrap_or_default()));
                continue;
            }
            block_indent = None;
        }
        if let Some(rest) = t.strip_prefix("ports:") {
            let rest = rest.trim();
            if rest.is_empty() {
                block_indent = Some(indent);
            } else if let Some(list) = rest.strip_prefix('[').and_then(|r| r.split(']').next()) {
                out.extend(list.split(',').map(clean).filter(|p| !p.is_empty()));
            }
        }
    }
    out
}

/// Reasons an update from `from` to `to` must be declared `breaking`; empty means none found. A
/// floor, not a guarantee: it sees an image's authored major version changing, a database image
/// added, removed or switched to another repository, a new named volume, a new or changed published
/// port and a new secret. Compose is read line by line (see `published_ports`, `named_volumes`).
pub fn diff_requires_breaking(from: &Manifest, to: &Manifest) -> Vec<String> {
    let mut reasons = vec![];
    let major = |v: &str| v.split('.').next().unwrap_or(v).to_string();
    // Only repositories both definitions author a version for: with no version on the `from` side
    // (revision 1 authors none) the major cannot be compared, so nothing is claimed.
    for (repo, new) in &to.0.images {
        if let Some(old) = from.0.images.get(repo) {
            if major(old) != major(new) {
                reasons.push(format!("image {repo} moves from major version {old} to {new}"));
            }
        }
    }
    let db_repos = |m: &Manifest| -> Vec<String> {
        let mut r: Vec<String> = compose_images(&m.0.compose).iter().map(|i| image_repository(i).to_string()).filter(|r| is_db_image(r)).collect();
        r.sort();
        r.dedup();
        r
    };
    let (old_db, new_db) = (db_repos(from), db_repos(to));
    let added: Vec<&String> = new_db.iter().filter(|r| !old_db.contains(r)).collect();
    let removed: Vec<&String> = old_db.iter().filter(|r| !new_db.contains(r)).collect();
    // A repository switched for another is one change, told once.
    for (old, new) in removed.iter().zip(&added) {
        reasons.push(format!("database image {old} is replaced by {new}"));
    }
    for repo in added.iter().skip(removed.len()) {
        reasons.push(format!("database image {repo} is added"));
    }
    for repo in removed.iter().skip(added.len()) {
        reasons.push(format!("database image {repo} is removed"));
    }
    let old_vols = from.named_volumes();
    for v in to.named_volumes().iter().filter(|v| !old_vols.contains(v)) {
        reasons.push(format!("new named volume {v}"));
    }
    let old_ports = published_ports(&from.0.compose);
    for p in published_ports(&to.0.compose).iter().filter(|p| !old_ports.contains(p)) {
        reasons.push(format!("new or changed published port {p}"));
    }
    for s in to.0.secrets.iter().filter(|s| !from.0.secrets.contains(s)) {
        reasons.push(format!("new secret {s}"));
    }
    reasons
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"{"id":"demo","default_name":"demo","revision":1,"health_path":"/","min_ram_mb":256,
        "secrets":["DB_PASSWORD"],"storage":{"DATA":{"role":"state","path":"data"},"MEDIA_DIR":{"role":"library","library":"media","access":"ro","owner":0,"mode":"0755"}},"env":{"URL":"${KONAK_URL}"}}"#;
    const COMPOSE: &str = "services:\n  a:\n    image: x/y@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n    ports:\n      - 127.0.0.1:${KONAK_PORT}:80\n";

    #[test]
    fn the_trait_returns_every_field_of_a_definition() {
        // A definition that sets every field to a value of its own, so no method is checked only
        // against an empty value.
        let mut m = get("nextcloud").expect("nextcloud is in the catalog").clone();
        m.0.id = "demo".into();
        m.0.default_name = "demo-name".into();
        m.0.revision = 7;
        m.0.format = 2;
        m.0.port = 17123;
        m.0.https = true;
        m.0.lan_access = true;
        m.0.claim_at_install = true;
        m.0.health_path = "/up".into();
        m.0.health_timeout_s = 123;
        m.0.secrets = vec!["S1".into(), "S2".into()];
        m.0.first_login = Some(FirstLogin { user: "admin".into(), password: "S2".into() });
        m.0.storage = BTreeMap::from([("DATA".to_string(), Storage::State { path: "d".into() })]);
        m.0.runs_as = Some((33, 44));
        m.0.min_ram_mb = 777;
        m.0.env = BTreeMap::from([("E".to_string(), "e".to_string())]);
        m.0.claimed_env = BTreeMap::from([("C".to_string(), "c".to_string())]);
        m.0.compose = "services: {}".into();
        m.0.from = Some(5);
        m.0.breaking = true;
        m.0.security = true;
        m.0.images = BTreeMap::from([("x/y".to_string(), "1.2".to_string())]);
        m.0.after_state_rewind_timeout_s = 99;
        let d: &dyn AppDefinition = &m;
        assert_eq!(d.id(), "demo");
        assert_eq!(d.default_name(), "demo-name");
        assert_eq!(d.revision(), 7);
        assert_eq!(d.format(), 2);
        assert_eq!(d.port(), 17123);
        assert!(d.https());
        assert!(d.lan_access());
        assert!(d.claim_at_install());
        assert_eq!(d.health_path(), "/up");
        assert_eq!(d.health_timeout_s(), 123);
        assert_eq!(d.secrets(), ["S1".to_string(), "S2".to_string()]);
        assert_eq!(d.first_login(), Some(&FirstLogin { user: "admin".into(), password: "S2".into() }));
        assert_eq!(d.storage().get("DATA"), Some(&Storage::State { path: "d".into() }));
        assert_eq!(d.runs_as(), Some((33, 44)));
        assert_eq!(d.min_ram_mb(), 777);
        assert_eq!(d.env().get("E").map(String::as_str), Some("e"));
        assert_eq!(d.claimed_env().get("C").map(String::as_str), Some("c"));
        assert_eq!(d.compose(), "services: {}");
        assert_eq!(AppDefinition::from(d), Some(5));
        assert!(d.breaking());
        assert!(d.security());
        assert_eq!(d.images().get("x/y").map(String::as_str), Some("1.2"));
        assert_eq!(d.after_state_rewind_timeout_s(), 99);
    }

    #[test]
    fn a_hook_is_read_through_its_moment() {
        let with = get("nextcloud").unwrap();
        let rename = AppDefinition::hook(with, Moment::AfterRename).expect("nextcloud has post_rename.sh");
        assert_eq!(Some(rename), with.0.post_rename.as_deref());
        assert!(rename.len() > 10, "the hook is the file's text");
        assert_eq!(AppDefinition::hook(with, Moment::AfterRewind), with.0.after_state_rewind.as_deref());
        assert_eq!(AppDefinition::hook(with, Moment::MigrationCheck), with.0.migration_probe.as_deref());
        let without = get("vaultwarden").unwrap();
        assert!(without.0.post_rename.is_none());
        assert_eq!(AppDefinition::hook(without, Moment::AfterRename), None);
    }

    #[test]
    fn the_moments_name_exactly_the_hook_files_the_build_allows() {
        let names: Vec<&str> = Moment::ALL.iter().map(|m| m.file_name()).collect();
        assert_eq!(names, HOOK_FILES);
    }

    /// Item 45.20: build.rs keeps its own copy of the hook file list (`HOOKS`, the files a `hooks/`
    /// folder may hold) and embeds each by name (`hook("<name>")`), and the tests name the hooks in
    /// `HOOK_NAMES`: all three are `HOOK_FILES`. A name only build.rs knows would be allowed and
    /// then never embedded.
    #[test]
    fn build_rs_and_the_tests_list_the_same_hook_files() {
        let build = include_str!("../build.rs");
        let line = build.lines().find(|l| l.starts_with("const HOOKS:")).expect("build.rs has HOOKS");
        let listed: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
        assert_eq!(listed, HOOK_FILES, "{line}");
        let names: Vec<&str> = HOOK_FILES.iter().map(|f| f.trim_end_matches(".sh")).collect();
        assert_eq!(names, HOOK_NAMES);
        for name in names {
            assert!(build.contains(&format!("hook(\"{name}\")")), "build.rs embeds {name}");
        }
    }

    #[test]
    fn only_apps_without_a_first_visitor_admin_skip_the_local_setup() {
        let skipping: Vec<&str> = all().iter().filter(|m| m.0.claim_at_install).map(|m| m.0.id.as_str()).collect();
        // Nextcloud, Jellyfin and Immich give the first visitor the admin account.
        assert_eq!(skipping, ["vaultwarden"]);
    }

    /// The panel gets the content and library entries only, as a list, and what the install wizard
    /// needs besides (the RAM it asks for, whether the install claims the app).
    #[test]
    fn the_panel_sees_content_and_library_entries() {
        let mut m = get("nextcloud").unwrap().clone();
        m.0.storage.insert("MEDIA_DIR".into(), Storage::Library { library: "media".into(), access: Access::Ro, owner: 1000, mode: "0750".into() });
        let json = serde_json::to_value(PanelApp::from(&m)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"id": "nextcloud", "default_name": "nextcloud", "https": false, "min_ram_mb": m.0.min_ram_mb, "claim_at_install": false, "storage": [
                {"var": "MEDIA_DIR", "role": "library", "library": "media", "access": "ro"},
                {"var": "NC_FILES", "role": "content"},
            ]})
        );
        // An app claimed at install is on the LAN at once; the wizard says so.
        let vault = serde_json::to_value(PanelApp::from(get("vaultwarden").unwrap())).unwrap();
        assert_eq!(vault["claim_at_install"], true);
        // The panel never sees a port: an installed app's port is in its record (`AppInfo.port`).
        assert!(serde_json::to_value(PanelApp::from(&m.with_port(17123))).unwrap().get("port").is_none());
    }

    /// A definition without `format` is format 1 and serialises without it (its hash stays).
    #[test]
    fn a_definition_without_format_is_format_1_and_stays_out_of_the_json() {
        let m = parse("demo", GOOD, COMPOSE).unwrap();
        assert_eq!(m.0.format, 1);
        assert!(serde_json::to_value(&m).unwrap().get("format").is_none());
        assert_eq!(definition_format(&serde_json::to_value(&m).unwrap()), 1);
        assert_eq!(definition_format(&serde_json::json!({"format": 2})), 2);
    }

    /// A format above this Konak's (with a field it does not know) and format 0 are refused by the
    /// format check, not by the unknown field.
    #[test]
    fn parse_refuses_a_format_it_does_not_know() {
        let two = GOOD.replace(r#""revision""#, r#""format":2,"future":1,"revision""#);
        assert_eq!(parse("demo", &two, COMPOSE).unwrap_err(), "demo: this definition needs a newer Konak (format 2)");
        let zero = GOOD.replace(r#""revision""#, r#""format":0,"revision""#);
        assert!(parse("demo", &zero, COMPOSE).unwrap_err().contains("format 0"));
        let entry = Entry { id: "demo", rev: None, app: &two, compose: COMPOSE, hooks: Hooks::default() };
        assert!(parse_entry(&entry).unwrap_err().contains("newer Konak (format 2)"));
    }

    /// `lan_access` is optional: left out it is false and stays out of the JSON (no published hash
    /// moves); set, it is read back and serialised.
    #[test]
    fn lan_access_defaults_to_false_and_stays_out_of_the_json() {
        let m = parse("demo", GOOD, COMPOSE).unwrap();
        assert!(!m.lan_access());
        assert!(serde_json::to_value(&m).unwrap().get("lan_access").is_none());
        let on = parse("demo", &GOOD.replace(r#""revision""#, r#""lan_access":true,"revision""#), COMPOSE).unwrap();
        assert!(on.lan_access());
        assert_eq!(serde_json::to_value(&on).unwrap()["lan_access"], true);
        for m in all() {
            // Only an app that opts in carries the key, so no other definition's hash moved.
            assert_eq!(serde_json::to_value(m).unwrap().get("lan_access").is_some(), m.lan_access(), "{}", m.id());
        }
    }

    /// `${KONAK_LAN_URL}` is filled in only in `env` and `claimed_env`: a LAN IP change re-renders
    /// only the apps whose env uses it, so a compose file or hook that reads it would go stale.
    #[test]
    fn the_lan_url_is_read_only_from_env() {
        let in_env = GOOD.replace(r#""URL":"${KONAK_URL}""#, r#""URL":"${KONAK_URL}","ALLOWED":"${KONAK_LAN_URL}""#).replace(r#""revision""#, r#""lan_access":true,"revision""#);
        assert!(parse("demo", &in_env, COMPOSE).is_ok());
        let compose = format!("{COMPOSE}    environment:\n      ALLOWED: ${{KONAK_LAN_URL}}\n");
        let e = parse("demo", GOOD, &compose).unwrap_err();
        assert!(e.contains("KONAK_LAN_URL"), "{e}");
        let entry = Entry { id: "demo", rev: None, app: GOOD, compose: COMPOSE, hooks: Hooks { post_rename: Some("echo \"$KONAK_LAN_URL\"\n"), ..Hooks::default() } };
        let e = parse_entry(&entry).unwrap_err();
        assert!(e.contains("KONAK_LAN_URL"), "{e}");
    }

    /// `${KONAK_LAN_URL}` is for an app served by its LAN IP (`lan_access`), and that is plain HTTP
    /// only: Konak's certificates cover `.local` names, so an HTTPS app has no IP address.
    #[test]
    fn the_lan_url_needs_lan_access_and_lan_access_needs_http() {
        let without = GOOD.replace(r#""URL":"${KONAK_URL}""#, r#""URL":"${KONAK_LAN_URL}""#);
        let e = parse("demo", &without, COMPOSE).unwrap_err();
        assert_eq!(e, "demo: env uses ${KONAK_LAN_URL} but lan_access is not true");
        let claimed = GOOD.replace(r#""revision""#, r#""claimed_env":{"HOSTS":"${KONAK_LAN_URL}"},"revision""#);
        assert_eq!(parse("demo", &claimed, COMPOSE).unwrap_err(), e);
        let https = GOOD.replace(r#""revision""#, r#""lan_access":true,"https":true,"revision""#);
        assert_eq!(parse("demo", &https, COMPOSE).unwrap_err(), "demo: lan_access is for HTTP apps only (https is true)");
        assert!(parse("demo", &GOOD.replace(r#""revision""#, r#""lan_access":true,"revision""#), COMPOSE).is_ok());
    }

    /// `first_login` shows a generated password in the panel: it must name one of the app's
    /// `secrets`, the app must stay on this PC until claimed, and the user is shown as plain text.
    #[test]
    fn first_login_names_a_secret_of_an_app_claimed_later() {
        let with = |first_login: &str, extra: &str| GOOD.replace(r#""revision""#, &format!(r#""first_login":{first_login},{extra}"revision""#));
        let ok = parse("demo", &with(r#"{"user":"admin","password":"DB_PASSWORD"}"#, ""), COMPOSE).unwrap();
        let f = ok.first_login().expect("first_login is read");
        assert_eq!((f.user.as_str(), f.password.as_str()), ("admin", "DB_PASSWORD"));
        assert!(parse("demo", &with(r#"{"user":"me@home.lan","password":"DB_PASSWORD"}"#, ""), COMPOSE).is_ok());
        assert_eq!(
            parse("demo", &with(r#"{"user":"admin","password":"ADMIN_PASSWORD"}"#, ""), COMPOSE).unwrap_err(),
            "demo: first_login.password \"ADMIN_PASSWORD\" must name an entry of secrets"
        );
        assert_eq!(
            parse("demo", &with(r#"{"user":"admin","password":"DB_PASSWORD"}"#, r#""claim_at_install":true,"#), COMPOSE).unwrap_err(),
            "demo: first_login needs claim_at_install false (the app stays on this PC until its password is changed)"
        );
        let user_err = "demo: first_login.user must be 1-64 characters of A-Z a-z 0-9 . _ @ + - (it is shown as plain text)";
        for user in ["", "ad min", "<b>admin</b>", "admin\\n", "${KONAK_HOST}", "ädmin", &"a".repeat(65)] {
            let json = with(&format!(r#"{{"user":{},"password":"DB_PASSWORD"}}"#, serde_json::Value::from(user)), "");
            assert_eq!(parse("demo", &json, COMPOSE).unwrap_err(), user_err, "{user:?}");
        }
        assert!(parse("demo", &with(r#"{"user":"admin","password":"DB_PASSWORD","extra":1}"#, ""), COMPOSE).is_err(), "unknown keys are refused");
        // Absent by default, and then not serialized: the hashes in revisions.lock and the pins stay.
        let plain = parse("demo", GOOD, COMPOSE).unwrap();
        assert!(plain.first_login().is_none());
        assert!(!serde_json::to_string(&plain).unwrap().contains("first_login"));
    }

    /// `.env` resolves a `${NAME}` only against the lines above it, and Konak writes `env` (and
    /// `claimed_env`) after its own placeholder lines and before everything else (`KONAK_TZ`, secrets,
    /// storage): any other name, a misspelt `KONAK_` one included, would reach the app as "".
    #[test]
    fn env_values_use_only_konaks_placeholders() {
        let with = |key: &str, value: &str| GOOD.replace(r#""env":{"URL":"${KONAK_URL}"}"#, &format!(r#""{key}":{{"URL":"${{KONAK_URL}}","ADMIN":{}}}"#, serde_json::Value::from(value)));
        let names = crate::apps::ENV_PLACEHOLDERS.join(", ");
        for (key, value) in [("env", "${DB_PASSWORD}"), ("env", "pre-$DB_PASSWORD"), ("env", "${KONAK_URL}/${HOME_DIR:-x}"), ("claimed_env", "${DB_PASSWORD}"), ("env", "${KONAK_TZZ}"), ("env", "${KONAK_TZ}"), ("env", "$KONAK_URLL/x"), ("env", "${KONAK_URL:-${KONAK_X}}")] {
            let e = parse("demo", &with(key, value), COMPOSE).unwrap_err();
            assert_eq!(e, format!("demo: {key} ADMIN: env values may name only the variables Konak writes before them ({names}); reference other variables (such as a secret or KONAK_TZ) in compose.yml"), "{value}");
        }
        for value in ["${KONAK_URL}/admin", "$KONAK_HOST", "${KONAK_PORT}", "${KONAK_HOSTPORT}:${KONAK_PROXY_NET}", "price $$5", "100$", "a $ b"] {
            assert!(parse("demo", &with("env", value), COMPOSE).is_ok(), "{value}");
        }
    }

    /// A record's definition with format 0 (local or from a backup) fails `validate`.
    #[test]
    fn validate_refuses_format_0() {
        let mut m = parse("demo", GOOD, COMPOSE).unwrap();
        m.0.format = 0;
        assert_eq!(validate(&m).unwrap_err(), "format 0 is not a definition format");
    }

    /// The port is Konak's to assign at install: an `app.json` that names one is refused.
    #[test]
    fn app_json_may_not_carry_a_port() {
        let json = GOOD.replace(r#""revision""#, r#""port":17150,"revision""#);
        let e = parse("demo", &json, COMPOSE).unwrap_err();
        assert!(e.contains("port is assigned at install, not in app.json"), "{e}");
    }

    /// A published definition has port 0 and serialises without one, so its hash never depends on
    /// a port; a definition with a port (an install record's) carries it.
    #[test]
    fn a_published_definition_serialises_without_a_port() {
        for m in all() {
            assert_eq!(m.0.port, 0, "{}", m.0.id);
            assert!(serde_json::to_value(m).unwrap().get("port").is_none(), "{}", m.0.id);
            let installed = serde_json::to_value(m.with_port(17123)).unwrap();
            assert_eq!(installed["port"], 17123, "{}", m.0.id);
        }
    }

    /// `validate` takes a published definition (port 0) and an installed one: a port of the block, or
    /// of the old 47100-47199 block that records made before 2026-11-27 hold.
    #[test]
    fn validate_accepts_no_port_and_an_installed_apps_port() {
        let m = parse("demo", GOOD, COMPOSE).unwrap();
        assert_eq!(m.0.port, 0);
        assert_eq!(validate(&m), Ok(()));
        for port in [*PORT_RANGE.start(), 17150, *PORT_RANGE.end(), *OLD_PORT_RANGE.start(), 47150, *OLD_PORT_RANGE.end()] {
            assert_eq!(validate(&m.with_port(port)), Ok(()), "{port}");
        }
        // Item 45.21: the message names the blocks as the constants hold them.
        let blocks = format!("{}-{} (or {}-{}, ", PORT_RANGE.start(), PORT_RANGE.end(), OLD_PORT_RANGE.start(), OLD_PORT_RANGE.end());
        for port in [80, 8096, PORT_RANGE.start() - 1, PORT_RANGE.end() + 1, OLD_PORT_RANGE.start() - 1, OLD_PORT_RANGE.end() + 1] {
            assert!(validate(&m.with_port(port)).unwrap_err().contains(&blocks), "{port}");
        }
    }

    /// A record is the same definition as the catalog's whatever port it was given.
    #[test]
    fn the_port_is_not_part_of_the_definition() {
        for m in all() {
            let installed = m.with_port(17123);
            assert_ne!(&installed, m);
            assert!(same_definition(m, &installed), "{}", m.0.id);
            assert!(same_definition(&installed, &m.with_port(17124)), "{}", m.0.id);
        }
    }

    #[test]
    fn every_app_has_a_revision() {
        for m in all() {
            assert!(m.0.revision >= 1, "{}", m.0.id);
        }
    }

    #[test]
    fn app_json_may_not_carry_compose() {
        let json = GOOD.replace(r#""min_ram_mb""#, r#""compose":"services: {}","min_ram_mb""#);
        let e = parse("demo", &json, COMPOSE).unwrap_err();
        assert!(e.contains("compose comes from compose.yml"), "{e}");
    }

    #[test]
    fn validate_is_what_parse_checks_after_reading() {
        let ok = parse("demo", GOOD, COMPOSE).unwrap();
        assert_eq!(validate(&ok), Ok(()));
        let bad = |f: &dyn Fn(&mut Manifest)| {
            let mut m = ok.clone();
            f(&mut m);
            validate(&m).unwrap_err()
        };
        assert!(bad(&|m| m.0.id = "../x".into()).contains("DNS label"));
        assert!(bad(&|m| m.0.default_name = "a/b".into()).contains("default_name"));
        assert!(bad(&|m| m.0.port = 80).contains(&format!("{}-{}", PORT_RANGE.start(), PORT_RANGE.end())));
        assert!(bad(&|m| m.0.compose = m.0.compose.replace("@sha256:", "@x:")).contains("not pinned"));
        assert!(bad(&|m| m.0.env.insert("A".into(), "x
y".into()).map(|_| ()).unwrap_or(())).contains("single-line"));
        assert!(bad(&|m| m.0.compose.push_str("    ports: [\"${KONAK_PORT}:80\"]
")).contains("127.0.0.1"));
    }

    #[test]
    fn manifest_round_trips_with_compose() {
        for m in all() {
            let back: Manifest = serde_json::from_str(&serde_json::to_string(m).unwrap()).unwrap();
            assert_eq!(&back, m);
            assert_eq!(back.0.compose, get(&m.0.id).unwrap().0.compose);
            assert!(!back.0.compose.is_empty());
        }
    }

    #[test]
    fn parses_a_valid_manifest() {
        let m = parse("demo", GOOD, COMPOSE).unwrap();
        assert_eq!(m.0.port, 0);
        assert!(!m.0.https);
        assert_eq!(m.0.storage["MEDIA_DIR"], Storage::Library { library: "media".into(), access: Access::Ro, owner: 0, mode: "0755".into() });
        assert!(m.0.claimed_env.is_empty());
        let closed = parse("demo", &GOOD.replace(r#""min_ram_mb""#, r#""claimed_env":{"CLOSED":"true"},"min_ram_mb""#), COMPOSE).unwrap();
        assert_eq!(closed.0.claimed_env["CLOSED"], "true");
    }

    #[test]
    fn the_app_port_block_avoids_reserved_and_taken_ranges() {
        let (lo, hi) = (*PORT_RANGE.start(), *PORT_RANGE.end());
        assert!(hi < 32768, "below Linux's default ephemeral range (NAT mode)");
        assert!(hi < 44620 || lo > 48715, "outside the range mirrored WSL reserves on Windows");
        for ports in crate::services::WebPorts::FALLBACKS {
            assert!(!PORT_RANGE.contains(&ports.http) && !PORT_RANGE.contains(&ports.https), "{ports:?}");
        }
        // The IP ports (`lan_port`): the same rules, and apart from the app ports.
        let (lan_lo, lan_hi) = (lan_port(lo), lan_port(hi));
        assert_eq!((lan_lo, lan_hi), (17200, 17299));
        assert!(lan_hi < 32768, "IP ports below Linux's default ephemeral range (NAT mode)");
        assert!(lan_hi < 49152, "IP ports below the Windows dynamic range");
        assert!(lan_hi < 44620 || lan_lo > 48715, "IP ports outside the range mirrored WSL reserves on Windows");
        assert!(lan_lo > hi, "IP ports apart from the app ports");
        for ports in crate::services::WebPorts::FALLBACKS {
            assert!(!(lan_lo..=lan_hi).contains(&ports.http) && !(lan_lo..=lan_hi).contains(&ports.https), "{ports:?}");
        }
    }

    #[test]
    fn rejects_bad_manifests() {
        let bad = |from: &str, to: &str| parse("demo", &GOOD.replace(from, to), COMPOSE).is_err();
        assert!(parse("other", GOOD, COMPOSE).is_err(), "id must match folder");
        assert!(bad(r#""default_name":"demo""#, r#""default_name":"konak""#));
        assert!(bad(r#""health_path":"/""#, r#""health_path":"health""#));
        assert!(bad(r#""revision":1"#, r#""revision":0"#), "revision 0 (`from` and the lock start at 1)");
        for path in ["/a b", "/x?y=1", "/x&y", "/$(id)", "/a;b", "/a'b", "/a\\\"b", "/ü"] {
            assert!(bad(r#""health_path":"/""#, &format!(r#""health_path":"{path}""#)), "{path}");
        }
        assert!(!bad(r#""health_path":"/""#, r#""health_path":"/api/v1.0/health_check-x""#));
        assert!(bad("\"media\"", "\"desktop\""), "unknown library");
        assert!(bad("DB_PASSWORD", "KONAK_HOST"), "reserved env name");
        assert!(bad("DB_PASSWORD", "MEDIA_DIR"), "duplicate env name");
        assert!(bad("\"min_ram_mb\"", "\"typo\":1,\"min_ram_mb\""), "unknown field");
        let claimed = |entry: &str| bad(r#""min_ram_mb""#, &format!(r#""claimed_env":{{{entry}}},"min_ram_mb""#));
        assert!(claimed(r#""URL":"x""#), "claimed_env name already in env");
        assert!(claimed(r#""lower_case":"x""#), "claimed_env name not upper case");
        assert!(claimed(r#""KONAK_X":"x""#), "claimed_env name reserved");
        assert!(claimed(r#""CLOSED":"a\nb""#), "claimed_env value multi-line");
        assert!(parse("demo", GOOD, "image: x/y:latest\n").is_err(), "unpinned image");
        assert!(parse("demo", GOOD, "image: x@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nports:\n  - ${KONAK_PORT}:80\n").is_err(), "port on all interfaces");
    }

    #[test]
    fn catalog_is_valid() {
        let all = all();
        assert!(!all.is_empty());
        for m in all {
            assert!(m.0.compose.contains("@sha256:"), "{} has no pinned image", m.0.id);
        }
    }

    fn testdata_catalog() -> Catalog {
        parse_dir(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/catalog")).unwrap()
    }

    const HOOK_NAMES: [&str; 3] = ["after_state_rewind", "post_rename", "migration_probe"];

    fn manifest_dir() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    #[test]
    fn an_app_json_with_a_hook_key_is_refused() {
        for key in HOOK_NAMES {
            let json = GOOD.replacen('{', &format!(r#"{{"{key}":"true","#), 1);
            let e = parse("demo", &json, COMPOSE).unwrap_err();
            assert!(e.contains("hooks come from hooks/<name>.sh, not app.json"), "{key}: {e}");
        }
    }

    #[test]
    fn a_hook_file_lands_in_its_field_byte_for_byte() {
        let hooks = Hooks { after_state_rewind: Some("first

  second"), post_rename: Some("true
"), migration_probe: Some("x") };
        let m = parse_entry(&Entry { id: "demo", rev: None, app: GOOD, compose: COMPOSE, hooks }).unwrap();
        assert_eq!(m.0.after_state_rewind.as_deref(), Some("first

  second"));
        assert_eq!(m.0.post_rename.as_deref(), Some("true
"));
        assert_eq!(m.0.migration_probe.as_deref(), Some("x"));
        let none = parse("demo", GOOD, COMPOSE).unwrap();
        assert_eq!((none.0.after_state_rewind, none.0.post_rename, none.0.migration_probe), (None, None, None));
    }

    #[test]
    fn an_empty_hook_file_is_refused() {
        for i in 0..3 {
            let mut hooks = Hooks::default();
            *[&mut hooks.after_state_rewind, &mut hooks.post_rename, &mut hooks.migration_probe][i] = Some("");
            let e = parse_entry(&Entry { id: "demo", rev: None, app: GOOD, compose: COMPOSE, hooks }).unwrap_err();
            assert!(e.contains(HOOK_NAMES[i]) && e.contains("empty"), "{e}");
        }
    }

    /// A hook is fed to bash byte for byte: a CR (a file saved with Windows line ends) would end each
    /// command with it ("command not found" at run time, `bash -n` passes), and a UTF-8 BOM would be
    /// the first bytes of the script. Both are refused when the catalog is read.
    #[test]
    fn a_hook_file_with_cr_or_a_bom_is_refused() {
        for (bad, what) in [("echo a\r\necho b\r\n", "CR"), ("\u{feff}echo a\n", "BOM")] {
            for i in 0..3 {
                let mut hooks = Hooks::default();
                *[&mut hooks.after_state_rewind, &mut hooks.post_rename, &mut hooks.migration_probe][i] = Some(bad);
                let e = parse_entry(&Entry { id: "demo", rev: None, app: GOOD, compose: COMPOSE, hooks }).unwrap_err();
                assert!(e.contains(HOOK_NAMES[i]) && e.contains(what), "{e}");
            }
        }
    }

    #[test]
    fn the_embedded_hooks_are_the_files_next_to_app_json() {
        for m in all() {
            for (name, got) in [("after_state_rewind", &m.0.after_state_rewind), ("post_rename", &m.0.post_rename), ("migration_probe", &m.0.migration_probe)] {
                let file = manifest_dir().join("catalog").join(&m.0.id).join("hooks").join(format!("{name}.sh"));
                assert_eq!(got.clone(), std::fs::read_to_string(&file).ok(), "{} {name}", m.0.id);
            }
        }
        assert!(get("nextcloud").unwrap().0.post_rename.is_some() && get("nextcloud").unwrap().0.after_state_rewind.is_some());
        assert_eq!(testdata_catalog().get("demo").unwrap().0.migration_probe.as_deref(), Some("test -f ./migrated"));
    }

    #[test]
    fn parse_dir_refuses_a_file_in_hooks_that_is_not_a_hook() {
        use crate::restore::script_tests::temp;
        let base = temp("hookname");
        let copy = |from: &std::path::Path, to: &std::path::Path| {
            std::fs::create_dir_all(to.join("hooks")).unwrap();
            for f in ["app.json", "compose.yml", "hooks/migration_probe.sh"] {
                std::fs::copy(from.join(f), to.join(f)).unwrap();
            }
        };
        copy(&manifest_dir().join("src/testdata/catalog/demo"), &base.join("demo"));
        assert!(parse_dir(&base).is_ok());
        std::fs::create_dir_all(base.join("demo/hooks")).unwrap();
        std::fs::write(base.join("demo/hooks/notes.sh"), "true
").unwrap();
        let e = parse_dir(&base).unwrap_err();
        assert!(e.contains("notes.sh"), "{e}");
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Every `hooks/*.sh` under `catalog/` and the test catalog, old revisions included.
    fn hook_files() -> Vec<std::path::PathBuf> {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().map(|e| e.unwrap().path()) {
                if e.is_dir() {
                    walk(&e, out);
                } else if e.parent().is_some_and(|p| p.ends_with("hooks")) {
                    out.push(e);
                }
            }
        }
        let mut out = vec![];
        walk(&manifest_dir().join("catalog"), &mut out);
        walk(&manifest_dir().join("src/testdata/catalog"), &mut out);
        out
    }

    #[test]
    fn every_hook_file_passes_bash_n() {
        let files = hook_files();
        assert!(files.len() >= 4, "{files:?}");
        let Some(bash) = crate::restore::script_tests::git_bash() else { return };
        for f in files {
            let out = std::process::Command::new(&bash).arg("-n").arg(&f).output().unwrap();
            assert!(out.status.success(), "{}: {}", f.display(), String::from_utf8_lossy(&out.stderr));
        }
    }

    /// A central locale file (`src/locales/<lang>.json`).
    fn locale(lang: &str) -> serde_json::Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../src/locales/{lang}.json"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// An app's own locale file (`catalog/<id>/locales/<lang>.json`); null for an app without a folder.
    fn app_locale(id: &str, lang: &str) -> serde_json::Value {
        APPS.iter()
            .find(|a| a.id == id)
            .map(|a| serde_json::from_str(if lang == "tr" { a.tr } else { a.en }).unwrap())
            .unwrap_or_default()
    }

    /// The release notes keys (`apps.<id>.notes.<rev>`) an app's locale file lacks for definitions
    /// above revision 1. `validate` cannot read the locale files, so the tests enforce these keys.
    fn missing_notes_keys(defs: &[&Manifest], locale: &dyn Fn(&str) -> serde_json::Value) -> Vec<String> {
        defs.iter()
            .filter(|m| m.0.revision > 1)
            .filter(|m| !locale(&m.0.id)["notes"][m.0.revision.to_string()].as_str().is_some_and(|s| !s.trim().is_empty()))
            .map(|m| format!("apps.{}.notes.{}", m.0.id, m.0.revision))
            .collect()
    }

    /// White text's contrast ratio on `#rrggbb` (WCAG relative luminance).
    fn white_contrast(color: &str) -> f64 {
        let channel = |i: usize| {
            let c = u8::from_str_radix(&color[i..i + 2], 16).unwrap() as f64 / 255.0;
            if c <= 0.03928 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        };
        let l = 0.2126 * channel(1) + 0.7152 * channel(3) + 0.0722 * channel(5);
        1.05 / (l + 0.05)
    }

    /// Every app folder has a meta.json that parses, with a colour white text reads on and a category
    /// the central locale files name; the folders are exactly the catalog's apps.
    #[test]
    fn every_app_has_its_meta() {
        let mut folders: Vec<&str> = APPS.iter().map(|a| a.id).collect();
        let mut ids: Vec<&str> = all().iter().map(|m| m.0.id.as_str()).collect();
        folders.sort();
        ids.sort();
        assert_eq!(folders, ids);
        let color = regex::Regex::new("^#[0-9a-f]{6}$").unwrap();
        let central = [locale("en"), locale("tr")];
        for m in all() {
            let meta = meta(&m.0.id).unwrap_or_else(|| panic!("{}: no meta", m.0.id));
            assert!(color.is_match(&meta.color), "{}: {}", m.0.id, meta.color);
            assert!(white_contrast(&meta.color) >= 4.5, "{}: {} is too light for white text", m.0.id, meta.color);
            for l in &central {
                assert!(l["panel"]["category"][&meta.category].is_string(), "{}: no panel.category.{}", m.0.id, meta.category);
            }
        }
        assert_eq!(meta("nope"), None);
        assert!(white_contrast("#ffffff") < 1.01 && white_contrast("#000000") > 20.0);
    }

    /// The texts live in the app folders, never in the central locale files.
    #[test]
    fn the_central_locale_files_carry_no_app_texts() {
        for lang in ["en", "tr"] {
            assert!(locale(lang).get("apps").is_none(), "{lang}.json still has apps");
        }
    }

    fn keys(v: &serde_json::Value, prefix: &str) -> Vec<String> {
        match v.as_object() {
            Some(o) => o.iter().flat_map(|(k, v)| keys(v, &format!("{prefix}{k}."))).collect(),
            None => vec![prefix.trim_end_matches('.').to_string()],
        }
    }

    /// The keys of an app's locale file the panel never reads (a typo such as `wizard.folders.X`, or
    /// release notes of a revision the app does not have): `name`, `description`, `setup`,
    /// `wizard.folder.<content entry>`, `wizard.library.<used library>`, `wizard.address` and
    /// `notes.<revision>` are read.
    fn unread_app_keys(m: &Manifest, locale: &serde_json::Value) -> Vec<String> {
        let revisions: Vec<String> = definitions(&m.0.id).iter().map(|d| d.0.revision.to_string()).collect();
        let read = |key: &str| match key.split_once('.') {
            None => ["name", "description", "setup"].contains(&key),
            Some(("wizard", "address")) => true,
            Some(("wizard", rest)) => match rest.split_once('.') {
                Some(("folder", var)) => matches!(m.0.storage.get(var), Some(Storage::Content { .. })),
                Some(("library", library)) => m.uses_library(library),
                _ => false,
            },
            Some(("notes", rev)) => revisions.iter().any(|r| r == rev),
            _ => false,
        };
        keys(locale, "").into_iter().filter(|k| !read(k)).collect()
    }

    /// `setup` (optional): the plain text the app page shows until the claim, never empty.
    fn setup_text_ok(locale: &serde_json::Value) -> bool {
        locale.get("setup").is_none_or(|s| s.as_str().is_some_and(|s| !s.trim().is_empty()))
    }

    #[test]
    fn a_setup_text_is_a_non_empty_text() {
        assert!(setup_text_ok(&serde_json::json!({"name": "N"})));
        assert!(setup_text_ok(&serde_json::json!({"setup": "Sign in with the default account, then change its password."})));
        for bad in [serde_json::json!({"setup": ""}), serde_json::json!({"setup": "  "}), serde_json::json!({"setup": {"a": "b"}})] {
            assert!(!setup_text_ok(&bad), "{bad}");
        }
    }

    #[test]
    fn app_text_keys_the_panel_does_not_read_are_found() {
        let m = get("nextcloud").unwrap();
        let locale = serde_json::json!({
            "name": "N", "description": "D",
            "wizard": {"folder": {"NC_FILES": "x", "NOPE": "x"}, "folders": {"NC_FILES": "x"}, "library": {"photos": "x"}, "address": "x"},
            "notes": {"1": "x", "99": "x"},
            "setup": "x",
            "extra": "x"
        });
        let mut unread = unread_app_keys(m, &locale);
        unread.sort();
        assert_eq!(unread, ["extra", "notes.99", "wizard.folder.NOPE", "wizard.folders.NC_FILES", "wizard.library.photos"]);
    }

    /// An app's two locale files have the same keys, a name and a description, and their wizard texts
    /// name what the current definition has.
    #[test]
    fn every_app_has_matching_texts() {
        for m in all() {
            let (en, tr) = (app_locale(&m.0.id, "en"), app_locale(&m.0.id, "tr"));
            let (mut en_keys, mut tr_keys) = (keys(&en, ""), keys(&tr, ""));
            en_keys.sort();
            tr_keys.sort();
            assert_eq!(en_keys, tr_keys, "{}: en and tr keys differ", m.0.id);
            for l in [&en, &tr] {
                for k in ["name", "description"] {
                    assert!(l[k].as_str().is_some_and(|s| !s.trim().is_empty()), "{}: no {k}", m.0.id);
                }
                assert!(setup_text_ok(l), "{}: setup must be a non-empty text", m.0.id);
                for var in l["wizard"]["folder"].as_object().into_iter().flat_map(|o| o.keys()) {
                    assert!(matches!(m.0.storage.get(var), Some(Storage::Content { .. })), "{}: wizard.folder.{var} is no content entry", m.0.id);
                }
                for library in l["wizard"]["library"].as_object().into_iter().flat_map(|o| o.keys()) {
                    assert!(m.uses_library(library), "{}: wizard.library.{library} is not used", m.0.id);
                }
                assert_eq!(unread_app_keys(m, l), Vec::<String>::new(), "{}: keys the panel never reads", m.0.id);
            }
        }
    }

    /// `text` answers from the app's folder; Turkish falls back to English for a key it lacks.
    #[test]
    fn text_reads_the_app_folder() {
        for m in all() {
            assert_eq!(text(&m.0.id, false, "name"), app_locale(&m.0.id, "en")["name"].as_str().map(String::from));
            assert_eq!(text(&m.0.id, true, "name"), app_locale(&m.0.id, "tr")["name"].as_str().map(String::from));
        }
        assert_eq!(text("nope", false, "name"), None);
        let demo = AppFiles { id: "demo", meta: "{}", en: r#"{"name":"Demo","wizard":{"folder":{"X":"English only"}}}"#, tr: r#"{"name":"Demo TR"}"# };
        assert_eq!(text_of(&demo, true, "name").as_deref(), Some("Demo TR"));
        assert_eq!(text_of(&demo, true, "wizard.folder.X").as_deref(), Some("English only"));
        assert_eq!(text_of(&demo, false, "wizard"), None, "only strings are texts");
        assert_eq!(text_of(&demo, true, "missing"), None);
    }

    #[test]
    fn definitions_are_ascending_and_newest_is_get() {
        let ids: Vec<&str> = all().iter().map(|m| m.0.id.as_str()).collect();
        let mut ordered = ids.clone();
        ordered.sort_by_key(|id| (meta(id).unwrap().order, *id));
        assert_eq!(ids, ordered, "the panel shows the catalog by (order, id)");
        for m in all() {
            let defs = definitions(&m.0.id);
            assert!(defs.windows(2).all(|w| w[0].0.revision < w[1].0.revision), "{}", m.0.id);
            assert_eq!(defs.last().copied(), get(&m.0.id), "{}", m.0.id);
            for d in &defs {
                assert_eq!(definition(&m.0.id, d.0.revision), Some(*d));
            }
        }
        assert!(definitions("nope").is_empty());
        assert_eq!(definition("jellyfin", 999), None);
    }

    #[test]
    fn old_definition_dir_loads() {
        let cat = testdata_catalog();
        let defs = cat.definitions("demo");
        assert_eq!(defs.iter().map(|m| m.0.revision).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(cat.get("demo"), Some(defs[1]));
        assert_eq!(cat.all().iter().filter(|m| m.0.id == "demo").count(), 1, "an old definition is not a separate app");
        let (old, new) = (defs[0], defs[1]);
        assert!(old.0.compose.contains("demo:1.0") && new.0.compose.contains("demo:2.0"));
        assert_eq!((old.0.from, old.0.breaking, old.0.security, old.0.health_timeout_s), (None, false, false, 300));
        assert!(old.0.images.is_empty() && old.0.migration_probe.is_none());
        assert_eq!((new.0.from, new.0.breaking, new.0.security, new.0.health_timeout_s), (Some(1), true, false, 600));
        assert_eq!(new.0.images["docker.io/library/postgres"], "16.4");
        assert_eq!(new.0.migration_probe.as_deref(), Some("test -f ./migrated"));
        assert_eq!(cat.definition("demo", 1), Some(old));
        assert_eq!(cat.definition("demo", 3), None);
    }

    #[test]
    fn old_definitions_must_sit_in_their_revision_dir_below_the_current_one() {
        let cat = testdata_catalog();
        let (old, new) = (cat.definition("demo", 1).unwrap(), cat.get("demo").unwrap());
        let json = |m: &Manifest| {
            let mut v = serde_json::to_value(m).unwrap();
            v.as_object_mut().unwrap().remove("compose");
            for k in HOOK_NAMES {
                v.as_object_mut().unwrap().remove(k);
            }
            v.to_string()
        };
        let (old_json, new_json) = (json(old), json(new));
        fn entry<'a>(rev: Option<u32>, app: &'a str, m: &'a Manifest) -> Entry<'a> {
            Entry { id: "demo", rev, app, compose: &m.0.compose, hooks: Hooks { migration_probe: m.0.migration_probe.as_deref(), ..Hooks::default() } }
        }
        let ok = [entry(None, new_json.as_str(), new), entry(Some(1), old_json.as_str(), old)];
        assert!(parse_entries(&ok).is_ok());
        let e = parse_entries(&[ok[0], entry(Some(3), old_json.as_str(), old)]).unwrap_err();
        assert!(e.contains("revision"), "{e}");
        let e = parse_entries(&[ok[0], ok[1], ok[1]]).unwrap_err();
        assert!(e.contains("twice"), "{e}");
        let e = parse_entries(&[ok[1]]).unwrap_err();
        assert!(e.contains("no current definition"), "{e}");
        let newer_old = new_json.replace("\"revision\":2", "\"revision\":3");
        let e = parse_entries(&[ok[0], entry(Some(3), &newer_old, new)]).unwrap_err();
        assert!(e.contains("below"), "{e}");
    }

    /// A secret only an old revision declares is still a secret: an update through that revision
    /// renders it, and its failure text can hold the value (12-04-update F8).
    #[test]
    fn secret_names_cover_old_revisions() {
        let cat = testdata_catalog();
        let (old, new) = (cat.definition("demo", 1).unwrap(), cat.get("demo").unwrap());
        let json = |m: &Manifest| {
            let mut v = serde_json::to_value(m).unwrap();
            v.as_object_mut().unwrap().remove("compose");
            for k in HOOK_NAMES {
                v.as_object_mut().unwrap().remove(k);
            }
            v
        };
        let mut old_json = json(old);
        old_json["secrets"] = serde_json::json!(["DB_PASSWORD", "OLD_ONLY_SECRET"]);
        let (old_json, new_json) = (old_json.to_string(), json(new).to_string());
        let entry = |rev, app, m: &'static Manifest| Entry { id: "demo", rev, app, compose: &m.0.compose, hooks: Hooks { migration_probe: m.0.migration_probe.as_deref(), ..Hooks::default() } };
        let (old, new): (&'static Manifest, &'static Manifest) = (Box::leak(Box::new(old.clone())), Box::leak(Box::new(new.clone())));
        let cat = parse_entries(&[entry(None, new_json.as_str(), new), entry(Some(1), old_json.as_str(), old)]).unwrap();
        let names = cat.secret_names();
        assert!(names.iter().any(|n| n == "OLD_ONLY_SECRET") && names.iter().any(|n| n == "DB_PASSWORD"), "{names:?}");
    }

    #[test]
    fn validate_rejects_revision_gt1_without_images_or_notes_key() {
        let cat = testdata_catalog();
        let demo = cat.get("demo").unwrap().clone();
        assert_eq!(validate(&demo), Ok(()));
        let mut m = demo.clone();
        m.0.images.clear();
        assert!(validate(&m).unwrap_err().contains("images"));
        // One image without an authored version (the database's) is refused too.
        let mut m = demo.clone();
        m.0.images.remove("docker.io/library/postgres");
        let e = validate(&m).unwrap_err();
        assert!(e.contains("images") && e.contains("docker.io/library/postgres"), "{e}");
        assert_eq!(validate(cat.definition("demo", 1).unwrap()), Ok(()), "revision 1 needs no images");
        let mut m = demo.clone();
        m.0.from = Some(2);
        assert!(validate(&m).unwrap_err().contains("from"));
        let mut m = cat.definition("demo", 1).unwrap().clone();
        m.0.from = Some(1);
        assert!(validate(&m).unwrap_err().contains("from"));

        // Release notes keys live in the locale files, which validate cannot read.
        assert_eq!(missing_notes_keys(&[&demo], &|id| app_locale(id, "en")), ["apps.demo.notes.2"]);
        let with = serde_json::json!({"notes": {"2": "Notes."}});
        assert!(missing_notes_keys(&[&demo], &|_| with.clone()).is_empty());
        let every: Vec<&Manifest> = all().iter().flat_map(|m| definitions(&m.0.id)).collect();
        for lang in ["en", "tr"] {
            assert_eq!(missing_notes_keys(&every, &|id| app_locale(id, lang)), Vec::<String>::new(), "{lang}");
        }
    }

    #[test]
    fn validate_requires_migration_probe_for_db_images_above_revision_1() {
        let cat = testdata_catalog();
        let demo = cat.get("demo").unwrap();
        let mut m = demo.clone();
        m.0.migration_probe = None;
        assert!(validate(&m).unwrap_err().contains("migration_probe"));
        for db in ["postgres", "mariadb", "mysql", "mongo"] {
            let mut m = demo.clone();
            m.0.migration_probe = None;
            m.0.compose = format!("services:\n  db:\n    image: example.test/{db}:1@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n");
            m.0.images = [(format!("example.test/{db}"), "1".to_string())].into();
            assert!(validate(&m).unwrap_err().contains("migration_probe"), "{db}");
        }
        let mut m = demo.clone();
        m.0.migration_probe = None;
        m.0.compose = "services:\n  web:\n    image: example.test/demo:2.0@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n".into();
        assert_eq!(validate(&m), Ok(()), "no database image, no probe needed");
        // A repository whose last part only contains a database's name is not one.
        for other in ["postgres-exporter", "mysqld-backup", "mongo-express", "mariadb/backup-tool"] {
            let mut m = demo.clone();
            m.0.migration_probe = None;
            m.0.compose = format!("services:\n  web:\n    image: example.test/{other}:2.0@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n");
            m.0.images = [(format!("example.test/{other}"), "2.0".to_string())].into();
            assert_eq!(validate(&m), Ok(()), "{other}");
            assert!(!is_db_image(&format!("example.test/{other}")), "{other}");
        }
        assert!(is_db_image("postgres") && is_db_image("ghcr.io/x/postgres") && is_db_image("registry.test:5000/mariadb"));
        // The common repositories that spell the database's name out, or name a database's variant.
        for db in ["bitnami/postgresql", "bitnami/mongodb", "mongodb/mongodb-community-server", "mongodb/mongodb-enterprise-server", "bitnami/mariadb-galera", "bitnami/mysql"] {
            assert!(is_db_image(&format!("docker.io/{db}")), "{db}");
        }
        assert_eq!(validate(cat.definition("demo", 1).unwrap()), Ok(()), "revision 1 needs no probe");
    }

    #[test]
    fn validate_bounds_the_health_timeout() {
        let demo = testdata_catalog().get("demo").unwrap().clone();
        for (t, ok) in [(0, false), (1, true), (86400, true), (86401, false)] {
            let mut m = demo.clone();
            m.0.health_timeout_s = t;
            assert_eq!(validate(&m).is_ok(), ok, "{t}: {:?}", validate(&m));
        }
    }

    #[test]
    fn validate_bounds_the_rewind_hook_timeout() {
        let demo = testdata_catalog().get("demo").unwrap().clone();
        assert_eq!(demo.0.after_state_rewind_timeout_s, DEFAULT_REWIND_TIMEOUT_S);
        for (t, ok) in [(0, false), (1, true), (86400, true), (86401, false)] {
            let mut m = demo.clone();
            m.0.after_state_rewind_timeout_s = t;
            assert_eq!(validate(&m).is_ok(), ok, "{t}: {:?}", validate(&m));
        }
    }

    /// F38: Nextcloud's rescan ran ~300 files a second on the VM; 6 hours cover ~7M files. The
    /// other apps keep the default, and the default stays out of the JSON (their hashes hold).
    #[test]
    fn nextcloud_gets_six_hours_for_its_rescan() {
        assert_eq!(get("nextcloud").unwrap().0.after_state_rewind_timeout_s, 21600);
        for id in ["immich", "jellyfin", "vaultwarden"] {
            assert_eq!(get(id).unwrap().0.after_state_rewind_timeout_s, DEFAULT_REWIND_TIMEOUT_S, "{id}");
        }
        let v = serde_json::to_value(get("immich").unwrap()).unwrap();
        assert!(v.get("after_state_rewind_timeout_s").is_none());
    }

    const LOCK: &str = include_str!("../catalog/revisions.lock");

    /// `(id, revision, hash)` of every lock line; `#` lines and blank lines are comments.
    fn lock_lines() -> Vec<(String, u32, String)> {
        LOCK.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                assert_eq!(f.len(), 3, "bad lock line: {l}");
                (f[0].to_string(), f[1].parse().unwrap(), f[2].to_string())
            })
            .collect()
    }

    fn every_definition() -> Vec<&'static Manifest> {
        all().iter().flat_map(|m| definitions(&m.0.id)).collect()
    }

    /// The JSON of a definition, as records, backups and update copies hold it, is the JSON it had when
    /// its pin was written (`testdata/manifest-json/catalog/<id>-<rev>.json`, never regenerated). The pin of
    /// an app that left the catalog is kept, and only has to be read.
    #[test]
    fn definitions_serialize_as_their_pins() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/manifest-json/catalog");
        let mut pinned = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let file = entry.unwrap().path();
            let stem = file.file_stem().and_then(|s| s.to_str()).unwrap().to_string();
            let (id, rev) = stem.rsplit_once('-').unwrap_or_else(|| panic!("{stem}: not <id>-<rev>"));
            let pin = std::fs::read_to_string(&file).unwrap();
            // An app that left the catalog keeps its pin (never deleted); there is no definition to compare.
            if departed(id) {
                let m: Manifest = serde_json::from_str(&pin).unwrap_or_else(|e| panic!("{stem}: {e}"));
                assert_eq!(m.id(), id, "{stem}");
                validate(&m).unwrap_or_else(|e| panic!("{stem}: {e}"));
                continue;
            }
            let m = definition(id, rev.parse().unwrap()).unwrap_or_else(|| panic!("{stem}: no such definition"));
            assert_eq!(serde_json::to_string(m).unwrap(), pin, "{stem}");
            pinned += 1;
        }
        assert!(pinned > 0);
    }

    #[test]
    fn a_fixture_of_an_app_that_is_neither_in_the_catalog_nor_departed_fails() {
        assert!(!departed("jellyfin"));
        assert!(departed("forgejo"));
        let e = std::panic::catch_unwind(|| departed("renamed-by-mistake")).unwrap_err();
        let msg = e.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(msg.contains("renamed-by-mistake is not in the catalog and not in catalog::DEPARTED"), "{msg}");
    }

    /// `catalog/app.schema.json` is `app_json_schema()`, pretty-printed with a final newline.
    #[test]
    fn app_schema_on_disk_is_the_generated_one() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("catalog/app.schema.json");
        let disk = std::fs::read_to_string(path).unwrap().replace("\r\n", "\n");
        let generated = serde_json::to_string_pretty(&app_json_schema()).unwrap() + "\n";
        assert!(disk == generated, "catalog/app.schema.json is stale (cargo test --lib print_app_schema -- --ignored --nocapture)");
    }

    /// The schema lists every key the catalog's `app.json` files use, at the top level and in `storage`,
    /// and none of the keys `parse_entry` refuses there.
    #[test]
    fn app_schema_matches_the_catalog_and_the_parser() {
        let schema = app_json_schema();
        assert_eq!(schema["additionalProperties"], false);
        let properties = schema["properties"].as_object().unwrap();
        assert_eq!(properties["revision"]["minimum"], 1);
        for removed in ["port", "compose", "after_state_rewind", "post_rename", "migration_probe"] {
            assert!(!properties.contains_key(removed), "{removed}");
        }
        let storage_keys: std::collections::BTreeSet<&str> = schema["$defs"]["Storage"]["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .inspect(|v| assert_eq!(v["additionalProperties"], false))
            .flat_map(|v| v["properties"].as_object().unwrap().keys().map(String::as_str))
            .collect();
        for e in ENTRIES {
            let app: serde_json::Value = serde_json::from_str(e.app).unwrap();
            for key in app.as_object().unwrap().keys() {
                assert!(properties.contains_key(key), "{} {:?}: `{key}` is not in the schema", e.id, e.rev);
            }
            for entry in app.get("storage").and_then(|s| s.as_object()).into_iter().flat_map(|s| s.values()) {
                for key in entry.as_object().unwrap().keys() {
                    assert!(storage_keys.contains(key.as_str()), "{} {:?}: storage key `{key}` is not in the schema", e.id, e.rev);
                }
            }
        }
        // The parser refuses what the schema leaves out.
        let with = |extra: &str| format!(r#"{{"id":"x","default_name":"x","revision":1,"health_path":"/","min_ram_mb":1,{extra}}}"#);
        assert!(parse("x", &with(r#""port":17100"#), "").is_err_and(|e| e.contains("port")));
        assert!(parse("x", &with(r#""post_rename":"true""#), "").is_err());
    }

    /// Prints `catalog/app.schema.json`; the file is the printed JSON (from the first `{` line to the last
    /// `}` line of the output): `cargo test --lib print_app_schema -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn print_app_schema() {
        println!("{}", serde_json::to_string_pretty(&app_json_schema()).unwrap());
    }

    /// Prints the lock lines for the catalog; paste new ones into `catalog/revisions.lock`.
    #[test]
    #[ignore]
    fn print_lock_lines() {
        let mut lines: Vec<String> = every_definition().iter().map(|m| format!("{} {} {}", m.0.id, m.0.revision, definition_hash(m))).collect();
        lines.sort();
        println!("{}", lines.join("\n"));
    }

    /// Prints `KONAK-IMAGE id rev service image@digest version targets` for every service of every
    /// definition; `scripts/release-check.ps1` reads this so the script and the catalog never drift.
    /// `version` is `-` when the definition does not author one for that image; `targets` are the
    /// container paths of the service's declared storage binds, comma-separated, `-` when none. With
    /// `KONAK_TEST_CATALOG` set it prints the test catalog under `src/testdata/catalog` instead.
    #[test]
    #[ignore]
    fn print_catalog_images() {
        let test_cat;
        let definitions_of: Vec<&Manifest> = if std::env::var_os("KONAK_TEST_CATALOG").is_some() {
            test_cat = testdata_catalog();
            test_cat.all().iter().flat_map(|m| test_cat.definitions(&m.0.id)).collect()
        } else {
            every_definition()
        };
        for m in definitions_of {
            for (service, image, targets) in service_storage_targets(m).unwrap() {
                let version = m.0.images.get(image_repository(&image)).map_or("-", String::as_str);
                let targets = if targets.is_empty() { "-".to_string() } else { targets.join(",") };
                println!("KONAK-IMAGE {} {} {} {} {} {}", m.0.id, m.0.revision, service, image, version, targets);
            }
        }
    }

    #[test]
    fn service_storage_targets_read_short_and_long_binds() {
        let compose = "services:
  web:
    image: x/y:1@sha256:1111111111111111111111111111111111111111111111111111111111111111
    volumes:
      - ${STATE_DIR}:/var/lib/db:ro
      - type: bind
        source: ${CACHE_DIR}
        target: /cache
      - type: tmpfs
        target: /run
  worker:
    image: x/z:1@sha256:2222222222222222222222222222222222222222222222222222222222222222
";
        let json = r#"{"id":"demo","default_name":"demo","revision":1,"health_path":"/","min_ram_mb":64,
            "storage":{"STATE_DIR":{"role":"state","path":"state"},"CACHE_DIR":{"role":"cache","path":"cache"}}}"#;
        let m = parse("demo", json, compose).unwrap();
        let got = service_storage_targets(&m).unwrap();
        assert_eq!(got[0].0, "web");
        assert_eq!(got[0].2, vec!["/var/lib/db".to_string(), "/cache".to_string()]);
        assert_eq!(got[1], ("worker".to_string(), got[1].1.clone(), vec![]));
    }

    #[test]
    fn published_definitions_match_the_lock() {
        let lock = lock_lines();
        for m in every_definition() {
            let line = lock.iter().find(|(id, rev, _)| *id == m.0.id && *rev == m.0.revision);
            if let Some((_, _, hash)) = line {
                assert_eq!(*hash, definition_hash(m), "{} revision {} changed after it was published: add a new revision instead", m.0.id, m.0.revision);
            }
        }
        for (id, rev, _) in &lock {
            assert!(definition(id, *rev).is_some(), "lock line for {id} {rev} has no definition: published definitions are never removed");
        }
        let mut sorted = lock.clone();
        sorted.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        assert_eq!(lock, sorted, "lock lines are sorted by id, then revision");
    }

    #[test]
    fn new_definition_needs_a_lock_line() {
        let lock = lock_lines();
        for m in every_definition() {
            assert!(
                lock.iter().any(|(id, rev, _)| *id == m.0.id && *rev == m.0.revision),
                "{} {} has no line in catalog/revisions.lock (cargo test --lib print_lock_lines -- --ignored --nocapture)",
                m.0.id,
                m.0.revision
            );
        }
        let h = definition_hash(all().first().unwrap());
        assert_eq!(h.len(), 64);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
    }

    fn demo_pair() -> (Manifest, Manifest) {
        let cat = testdata_catalog();
        (cat.definition("demo", 1).unwrap().clone(), cat.get("demo").unwrap().clone())
    }

    fn with_images(m: &Manifest, images: &[(&str, &str)]) -> Manifest {
        let mut m = m.clone();
        m.0.images = images.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        m
    }

    #[test]
    fn diff_flags_major_image_bump() {
        let (_, base) = demo_pair();
        let from = with_images(&base, &[("example.test/demo", "2.0"), ("docker.io/library/postgres", "16.4")]);
        let minor = with_images(&base, &[("example.test/demo", "2.1"), ("docker.io/library/postgres", "16.9")]);
        assert!(diff_requires_breaking(&from, &minor).is_empty());
        let major = with_images(&base, &[("example.test/demo", "3.0"), ("docker.io/library/postgres", "16.4")]);
        let r = diff_requires_breaking(&from, &major);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(r[0].contains("example.test/demo") && r[0].contains("2.0") && r[0].contains("3.0"), "{r:?}");
    }

    #[test]
    fn diff_allows_minor_bump() {
        let (_, base) = demo_pair();
        let from = with_images(&base, &[("example.test/demo", "2.0.1")]);
        let to = with_images(&base, &[("example.test/demo", "2.3.0")]);
        assert_eq!(diff_requires_breaking(&from, &to), Vec::<String>::new());
        // Revision 1 has no authored versions: the compose files differ only in the web tag, nothing to flag.
        let (old, new) = demo_pair();
        assert_eq!(diff_requires_breaking(&old, &new), Vec::<String>::new());
    }

    #[test]
    fn diff_flags_db_image_change() {
        let (old, new) = demo_pair();
        let swap = |m: &Manifest, a: &str, b: &str| {
            let mut m = m.clone();
            m.0.compose = m.0.compose.replace(a, b);
            m
        };
        let other_repo = swap(&new, "docker.io/library/postgres:", "ghcr.io/immich-app/postgres:");
        let r = diff_requires_breaking(&old, &other_repo);
        assert_eq!(r.len(), 1, "one reason for a switched repository: {r:?}");
        assert!(r[0].contains("database") && r[0].contains("docker.io/library/postgres") && r[0].contains("ghcr.io/immich-app/postgres"), "{r:?}");
        let removed = swap(&new, "docker.io/library/postgres:", "docker.io/library/nginx:");
        assert_eq!(diff_requires_breaking(&old, &removed).len(), 1);
        let mut added = old.clone();
        added.0.compose.push_str("  cache:\n    image: docker.io/library/mariadb:11@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n");
        let r = diff_requires_breaking(&old, &added);
        assert_eq!(r.len(), 1, "{r:?}");
        // A non-database image changing repository is not knowable and not flagged.
        let web = swap(&new, "example.test/demo:", "example.test/other:");
        assert!(diff_requires_breaking(&old, &web).is_empty());
    }

    #[test]
    fn diff_flags_new_volume_port_secret() {
        let (old, new) = demo_pair();
        let mut vol = new.clone();
        vol.0.compose.push_str("volumes:\n  data:\n");
        let r = diff_requires_breaking(&old, &vol);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(r[0].contains("volume") && r[0].contains("data"), "{r:?}");
        let mut again = vol.clone();
        again.0.revision += 1;
        assert!(diff_requires_breaking(&vol, &again).is_empty(), "an existing volume is not new");

        let mut port = new.clone();
        port.0.compose = port.0.compose.replace("80\n", "8080\n");
        let r = diff_requires_breaking(&old, &port);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(r[0].contains("port"), "{r:?}");
        // The dash may sit at the same indent as its key.
        let mut flat = new.clone();
        flat.0.compose = "services:
  web:
    image: x/y:1@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
    ports:
    - 127.0.0.1:${KONAK_PORT}:80
".into();
        assert_eq!(published_ports(&flat.0.compose), ["127.0.0.1:${KONAK_PORT}:80"]);
        let mut flat2 = flat.clone();
        flat2.0.compose = flat2.0.compose.replace(":80
", ":80
    - 9000:9000
");
        let r = diff_requires_breaking(&flat, &flat2);
        assert_eq!(r.len(), 1, "{r:?}");
        let mut port2 = new.clone();
        port2.0.compose = port2.0.compose.replace("      - 127.0.0.1:${KONAK_PORT}:80\n", "      - 127.0.0.1:${KONAK_PORT}:80\n      - 127.0.0.1:9000:9000\n");
        assert_eq!(diff_requires_breaking(&old, &port2).len(), 1);

        let mut secret = new.clone();
        secret.0.secrets.push("API_KEY".into());
        let r = diff_requires_breaking(&old, &secret);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(r[0].contains("API_KEY"), "{r:?}");
    }

    #[test]
    fn authored_breaking_not_weaker_than_diff() {
        // The test catalog's demo 1 -> 2 changes nothing the floor knows, and is declared breaking anyway.
        let (old, new) = demo_pair();
        assert!(new.0.breaking && diff_requires_breaking(&old, &new).is_empty());
        for m in all() {
            let defs = definitions(&m.0.id);
            for to in defs.iter().filter(|d| d.0.revision > 1) {
                for from in defs.iter().filter(|s| s.0.revision >= to.0.from.unwrap_or(1) && s.0.revision < to.0.revision) {
                    // A repository both sides run needs a version on the `from` side too, or its
                    // major bump would be invisible to the floor.
                    let from_repos: Vec<String> = compose_images(&from.0.compose).iter().map(|i| image_repository(i).to_string()).collect();
                    for repo in to.0.images.keys().filter(|r| from_repos.contains(*r)) {
                        assert!(from.0.images.contains_key(repo), "{} {} authors no version of {repo}, which {} also runs: author one", m.0.id, from.0.revision, to.0.revision);
                    }
                    let reasons = diff_requires_breaking(from, to);
                    assert!(
                        reasons.is_empty() || to.0.breaking,
                        "{} {} -> {} must be breaking: {reasons:?}",
                        m.0.id,
                        from.0.revision,
                        to.0.revision
                    );
                }
            }
        }
    }

    /// A manifest with `storage` (JSON object text) and the given compose, plus extra top-level
    /// fields (`"runs_as":[1,1],` ...), built without `parse` so contract checks see it unvalidated.
    fn with_storage(storage: &str, extra: &str, compose: &str) -> Manifest {
        let json = format!(r#"{{"id":"demo","default_name":"demo","revision":1,"health_path":"/","min_ram_mb":256,{extra}"storage":{storage}}}"#);
        let mut m: Manifest = serde_json::from_str(&json).unwrap();
        m.0.compose = compose.to_string();
        m
    }

    const STATE: &str = r#"{"DATA":{"role":"state","path":"data"}}"#;
    /// The smallest compose `validate` accepts.
    const MIN: &str = "services:
  a:
    image: x@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
";

    fn svc(volumes: &str) -> String {
        format!("services:\n  a:\n    image: x/y@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n    volumes:\n{volumes}")
    }

    #[test]
    fn storage_roles_round_trip() {
        let storage = r#"{"CACHE":{"role":"cache","path":"cache/x"},"DATA":{"role":"state","path":"data"},"FILES":{"role":"content","owner":33,"mode":"0770"},"MEDIA":{"role":"library","library":"media","access":"ro","owner":0,"mode":"0755"}}"#;
        let m = with_storage(storage, "", "");
        assert_eq!(m.0.storage["DATA"], Storage::State { path: "data".into() });
        assert_eq!(m.0.storage["CACHE"], Storage::Cache { path: "cache/x".into(), seed: vec![] });
        assert_eq!(m.0.storage["FILES"], Storage::Content { owner: 33, mode: "0770".into() });
        assert_eq!(m.0.storage["MEDIA"], Storage::Library { library: "media".into(), access: Access::Ro, owner: 0, mode: "0755".into() });
        let back = serde_json::to_value(&m.0.storage).unwrap();
        assert_eq!(back, serde_json::from_str::<serde_json::Value>(storage).unwrap());
        assert_eq!(storage_vars(&m), ["CACHE", "DATA", "FILES", "MEDIA"]);
        assert!(serde_json::from_str::<Storage>(r#"{"role":"state","path":"a","owner":1}"#).is_err(), "unknown field");
        assert!(serde_json::from_str::<Storage>(r#"{"role":"other","path":"a"}"#).is_err(), "unknown role");
    }

    /// Names special to bash, ld.so, docker or compose are refused for every kind of variable.
    #[test]
    fn reserved_env_names_refused() {
        for name in ["PATH", "HOME", "IFS", "ENV", "BASH_ENV", "SHELLOPTS", "BASHOPTS", "PS4", "CDPATH", "LD_PRELOAD", "DOCKER_HOST", "COMPOSE_FILE", "COMPOSE_PROFILES", "TMPDIR", "GCONV_PATH", "GLIBC_TUNABLES", "LOCPATH", "NLSPATH", "MALLOC_ARENA_MAX", "PODMAN_IGNORE_CGROUPSV1_WARNING", "CONTAINERS_CONF"] {
            let storage = format!(r#"{{"{name}":{{"role":"state","path":"data"}}}}"#);
            let json = format!(r#"{{"id":"demo","default_name":"demo","revision":1,"health_path":"/","min_ram_mb":64,"storage":{storage}}}"#);
            let e = parse("demo", &json, MIN).unwrap_err();
            assert!(e.contains(&format!("bad env var name {name}")), "{name}: {e}");
            let json = format!(r#"{{"id":"demo","default_name":"demo","revision":1,"health_path":"/","min_ram_mb":64,"env":{{"{name}":"x"}}}}"#);
            assert!(parse("demo", &json, MIN).unwrap_err().contains("bad env var name"), "{name} in env");
        }
        for ok in ["PATHS", "HOME_DIR", "DATA_PATH", "MY_LD_X", "TMPDIR_X", "APP_TMPDIR"] {
            assert!(!reserved_env_name(ok), "{ok}");
        }
    }

    /// A state path is one folder at the top of the app folder; a cache path may be nested.
    #[test]
    fn state_paths_are_one_folder() {
        let json = |storage: &str| format!(r#"{{"id":"demo","default_name":"demo","revision":1,"health_path":"/","min_ram_mb":64,"storage":{storage}}}"#);
        let nested = parse("demo", &json(r#"{"DATA":{"role":"state","path":"a/b"}}"#), MIN).unwrap_err();
        assert!(nested.contains("a state path is one folder name"), "{nested}");
        assert!(parse("demo", &json(r#"{"DATA":{"role":"state","path":"data"},"THUMBS":{"role":"cache","path":"thumbs/x"}}"#), MIN).is_ok());
        for m in all() {
            for s in m.0.storage.values() {
                if let Storage::State { path } = s {
                    assert!(!path.contains('/'), "{}: {path}", m.0.id);
                }
            }
        }
    }

    /// Only exactly `${VAR}`: a sub-folder of a container-writable folder could be swapped for a
    /// symlink the host follows at the next start.
    #[test]
    fn only_exact_var_binds() {
        let m = with_storage(STATE, "", &svc("      - ${DATA}:/data\n      - \"${DATA}:/y:ro\"\n"));
        assert_eq!(check_contract(&m), Ok(()));
        let m = with_storage(STATE, "", &svc("      - ${DATA}/db:/var/lib/db:rw\n"));
        assert_eq!(compose_bind_sources(&m.0.compose), Ok(vec!["${DATA}/db".to_string()]));
        for sub in ["/db", "/x/y", "/../x", "/a/../x", "/$X", "/${X}", "/a b", "//a", "/./a", "/a:b", "x"] {
            let m = with_storage(STATE, "", &svc(&format!("      - type: bind\n        source: ${{DATA}}{sub}\n        target: /x\n")));
            assert!(check_contract(&m).unwrap_err().contains("must be exactly ${VAR}"), "{sub}");
        }
    }

    #[test]
    fn long_syntax_bind_parsed() {
        let compose = svc("      - type: bind\n        source: ${DATA}/db\n        target: /db\n      - type: bind\n        source: \"${DATA}\" # note\n        target: /x\n        read_only: true\n");
        assert_eq!(compose_bind_sources(&compose), Ok(vec!["${DATA}/db".to_string(), "${DATA}".into()]));
        assert!(check_contract(&with_storage(STATE, "", &compose)).is_err(), "a sub-folder bind");
        let exact = svc("      - type: bind\n        source: \"${DATA}\" # note\n        target: /x\n        read_only: true\n");
        assert_eq!(check_contract(&with_storage(STATE, "", &exact)), Ok(()));
        let inline = "services:\n  a:\n    image: x@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n    volumes: [\"${DATA}:/a\", ./b:/b]\n";
        assert_eq!(compose_bind_sources(inline), Ok(vec!["${DATA}".to_string(), "./b".into()]));
        let tmpfs = svc("      - type: tmpfs\n        target: /tmp\n        tmpfs:\n          size: 1000\n");
        assert_eq!(compose_bind_sources(&tmpfs), Ok(vec![]));
        assert_eq!(check_contract(&with_storage(STATE, "", &tmpfs)), Ok(()));
        let env = format!("{}    env_file:\n      - .env\n", svc("      - ${DATA}:/a\n"));
        assert_eq!(check_contract(&with_storage(STATE, "", &env)), Ok(()), "env_file .env is allowed");
    }

    /// Forms a line reader misses, each hiding a host bind: the YAML parse sees what compose sees,
    /// and anything the walk does not understand is refused.
    #[test]
    fn hidden_host_binds_rejected() {
        let head = "services:\n  a:\n    image: x@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
        let cases = [
            ("comment after volumes:", format!("{head}    volumes: # c\n      - /etc:/x\n")),
            ("tag", format!("{head}    volumes:\n      - !!str /etc:/x\n")),
            ("multi-line flow list", format!("{head}    volumes: [\n      \"${{DATA}}:/a\",\n      /etc:/x\n    ]\n")),
            ("quoted key", format!("{head}    \"volumes\":\n      - /etc:/x\n")),
            ("flow-mapping service", "services:\n  a: {image: x@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa, volumes: [/etc:/x]}\n".to_string()),
            ("flow-mapping long volume", format!("{head}    volumes:\n      - {{type: bind, source: /etc, target: /x}}\n")),
            ("source with a space before the colon", format!("{head}    volumes:\n      - type: bind\n        source : /etc\n        target: /x\n")),
            ("single-quoted key", format!("{head}    volumes:\n      - type: bind\n        'source': /etc\n        target: /x\n")),
            ("services at indent 0 after a document marker", format!("---\n{head}    volumes:\n      - /etc:/x\n")),
        ];
        for (what, compose) in cases {
            let e = check_contract(&with_storage(STATE, "", &compose)).unwrap_err();
            assert!(e.contains("host path"), "{what}: {e}");
        }
    }

    #[test]
    fn what_the_walk_does_not_understand_is_rejected() {
        let head = "services:\n  a:\n    image: x@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
        let cases = [
            ("parse error", format!("{head}    volumes: [\n")),
            ("two documents", format!("{head}---\n{head}")),
            ("merge key", format!("{head}    <<: {{volumes: [/etc:/x]}}\n")),
            ("tmpfs with a null source", format!("{head}    volumes:\n      - type: tmpfs\n        source: ~\n        target: /x\n")),
            ("non-string item", format!("{head}    volumes:\n      - 5\n")),
            ("nested list item", format!("{head}    volumes:\n      - [/etc, /x]\n")),
            ("unknown long key", format!("{head}    volumes:\n      - type: bind\n        source: ${{DATA}}\n        target: /x\n        path: /etc\n")),
            ("long without type", format!("{head}    volumes:\n      - source: ${{DATA}}\n        target: /x\n")),
            ("long named volume", format!("{head}    volumes:\n      - type: volume\n        source: ${{DATA}}\n        target: /x\n")),
            ("long bind without source", format!("{head}    volumes:\n      - type: bind\n        target: /x\n")),
            ("image mount", format!("{head}    volumes:\n      - type: image\n        source: x\n        target: /x\n")),
            ("anonymous volume", format!("{head}    volumes:\n      - /data\n")),
            ("volumes not a list", format!("{head}    volumes: /etc:/x\n")),
            ("top-level secrets", format!("{head}secrets:\n  s:\n    file: /etc/shadow\n")),
            ("top-level configs", format!("{head}configs:\n  c:\n    file: /etc/passwd\n")),
            ("include", format!("include:\n  - /etc/other.yml\n{head}")),
            ("unknown top-level key", format!("{head}models:\n  m: {{}}\n")),
            ("devices", format!("{head}    devices:\n      - /dev/sda:/dev/sda\n")),
            ("volumes_from", format!("{head}    volumes_from:\n      - other\n")),
            ("extends", format!("{head}    extends:\n      file: /etc/x.yml\n      service: b\n")),
            ("env_file elsewhere", format!("{head}    env_file:\n      - /etc/environment\n")),
            ("env_file long form", format!("{head}    env_file:\n      - path: /etc/environment\n")),
            ("services not a mapping", "services: [a]\n".to_string()),
            ("service not a mapping", "services:\n  a: x\n".to_string()),
        ];
        for (what, compose) in cases {
            assert!(check_contract(&with_storage(STATE, "", &compose)).is_err(), "{what}");
        }
        assert!(check_contract(&with_storage(STATE, "", &format!("{head}    env_file: .env\n"))).is_ok(), "env_file as one string");
        assert!(check_contract(&with_storage(STATE, "", &format!("name: x\nnetworks:\n  n: {{}}\nx-note: 1\n{head}"))).is_ok(), "name, networks and x- keys");
        let tmpfs = format!("{head}    volumes:\n      - type: tmpfs\n        source: ~\n        target: /x\n");
        assert!(check_contract(&with_storage(STATE, "", &tmpfs)).unwrap_err().contains("takes no source"));
    }

    /// Service keys are an allowlist: anything that reaches the host other than through a declared
    /// bind (a build context, a label file, host namespaces, privileges) is refused.
    #[test]
    fn service_keys_outside_the_allowlist_are_rejected() {
        let head = "services:\n  a:\n    image: x@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
        let cases = [
            ("build", format!("{head}    build:\n      context: /\n      dockerfile_inline: FROM x\n")),
            ("label_file", format!("{head}    label_file: /etc/shadow\n")),
            ("privileged", format!("{head}    privileged: true\n")),
            ("network_mode host", format!("{head}    network_mode: host\n")),
            ("pid host", format!("{head}    pid: host\n")),
            ("cap_add", format!("{head}    cap_add: [SYS_ADMIN]\n")),
            ("security_opt", format!("{head}    security_opt: [seccomp:unconfined]\n")),
            ("device_cgroup_rules", format!("{head}    device_cgroup_rules: ['a *:* rwm']\n")),
            ("host network in the list", format!("{head}    networks: [host]\n")),
            ("host network in the mapping", format!("{head}    networks:\n      host: {{}}\n")),
            ("network driver_opts", format!("{head}networks:\n  n:\n    driver_opts:\n      com.docker.network.bridge.name: eth0\n")),
            ("external network", format!("{head}networks:\n  n:\n    external: true\n")),
            ("other network driver", format!("{head}networks:\n  n:\n    driver: host\n")),
            ("network name", format!("{head}networks:\n  n:\n    name: other_default\n")),
            ("k8s-file logging", format!("{head}    logging:\n      driver: k8s-file\n      options:\n        path: /etc/x\n")),
            ("kernel sysctl", format!("{head}    sysctls:\n      kernel.core_pattern: \"|/tmp/x\"\n")),
            ("kernel sysctl in a list", format!("{head}    sysctls:\n      - kernel.core_pattern=|/tmp/x\n")),
            // The project label konak-boot, probe_target and the removal scripts filter on.
            ("compose project label", format!("{head}    labels:\n      com.docker.compose.project: nextcloud\n")),
            ("compose label in a list", format!("{head}    labels:\n      - com.docker.compose.service=db\n")),
            ("konak label", format!("{head}    labels:\n      konak.app: x\n")),
            ("io.konak label", format!("{head}    labels:\n      - io.konak.role=x\n")),
            // Compose fills `${VAR}` in before podman sees the key, so it could still name one above.
            ("interpolated label in a list", format!("{head}    labels:\n      - \"${{K}}=nextcloud\"\n")),
            ("interpolated label key", format!("{head}    labels:\n      \"$K\": nextcloud\n")),
            ("labels not a list or mapping", format!("{head}    labels: x\n")),
        ];
        for (what, compose) in cases {
            let e = check_contract(&with_storage(STATE, "", &compose)).unwrap_err();
            assert!(e.contains("not allowed"), "{what}: {e}");
        }
        let fine = format!(
            "networks:\n  n:\n    driver: bridge\n    external: false\n{head}    sysctls:\n      net.core.somaxconn: 1024\n    container_name: a\n    hostname: a\n    networks: [n]\n    restart: always\n    x-note: 1\n    shm_size: 128mb\n    stop_signal: SIGKILL\n    entrypoint: /x.sh\n    labels:\n      org.example.role: web\n"
        );
        assert_eq!(check_contract(&with_storage(STATE, "", &fine)), Ok(()));
    }

    /// Anchors and aliases are refused before loading (an alias bomb expands without bound), and so
    /// is a file over the size cap; a leading byte order mark is not an error.
    #[test]
    fn anchors_aliases_and_oversize_are_rejected() {
        let head = "services:\n  a:\n    image: x@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
        let cases = [
            ("alias", format!("x-v: &v /etc:/x\n{head}    volumes:\n      - *v\n")),
            ("anchor alone", format!("x-v: &v /etc:/x\n{head}")),
            ("anchored list", format!("x-v: &v\n  - a\n{head}")),
            ("anchored mapping", format!("x-v: &v {{a: 1}}\n{head}")),
            ("bomb", format!("x-a: &a [x, x]\nx-b: &b [*a, *a]\nx-c: [*b, *b]\n{head}")),
        ];
        for (what, compose) in cases {
            let e = check_contract(&with_storage(STATE, "", &compose)).unwrap_err();
            assert!(e.contains("anchors"), "{what}: {e}");
            assert!(validate(&with_storage(STATE, "", &compose)).unwrap_err().contains("anchors"), "{what}: validate");
        }
        let big = format!("{head}x-pad: \"{}\"\n", "a".repeat(256 * 1024));
        assert!(check_contract(&with_storage(STATE, "", &big)).unwrap_err().contains("too large"));
        assert!(validate(&with_storage(STATE, "", &big)).unwrap_err().contains("too large"));
        let bom = format!("\u{feff}{head}");
        assert_eq!(check_contract(&with_storage(STATE, "", &bom)), Ok(()));
        assert_eq!(validate(&with_storage(STATE, "", &bom)), Ok(()));
    }

    /// The pinning check reads the parsed compose: an image a line reader misses is still checked.
    #[test]
    fn every_service_image_is_pinned() {
        for (what, compose) in [
            ("flow-mapping service", "services:\n  a: {image: x/y:latest}\n"),
            ("quoted key", "services:\n  a:\n    \"image\": x/y:latest\n"),
            ("digest in a comment", "services:\n  a:\n    image: x/y:latest # @sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n"),
            ("short digest", "services:\n  a:\n    image: x/y:1@sha256:abc\n"),
            ("interpolated repository", "services:\n  a:\n    image: ${IMG}@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n"),
            ("hash in the reference", "services:\n  a:\n    image: \"x#@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n"),
            ("space in the reference", "services:\n  a:\n    image: \"x y@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n"),
        ] {
            assert!(validate(&with_storage(STATE, "", compose)).unwrap_err().contains("not pinned"), "{what}");
        }
        let e = validate(&with_storage(STATE, "", "services:\n  a:\n    build: .\n")).unwrap_err();
        assert!(e.contains("image"), "{e}");
        assert_eq!(validate(&with_storage(STATE, "", "services:\n  a: {image: \"x/y:1@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}\n")), Ok(()));
    }

    /// Published ports bind 127.0.0.1 only: the LAN reaches apps through Caddy.
    #[test]
    fn published_ports_bind_loopback() {
        let head = "services:\n  a:\n    image: x@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
        for (what, ports) in [
            ("all interfaces", "      - 0.0.0.0:22:22\n"),
            ("no host ip", "      - 22:22\n"),
            ("container port only", "      - 22\n"),
            ("number", "      - 8080\n"),
            ("ipv6 any", "      - \"[::]:22:22\"\n"),
            ("long without host_ip", "      - target: 80\n        published: 8080\n"),
            ("long on all interfaces", "      - target: 80\n        published: 8080\n        host_ip: 0.0.0.0\n"),
            ("long with an unknown key", "      - target: 80\n        host_ip: 127.0.0.1\n        x: 1\n"),
        ] {
            let e = validate(&with_storage(STATE, "", &format!("{head}    ports:\n{ports}"))).unwrap_err();
            assert!(e.contains("127.0.0.1"), "{what}: {e}");
        }
        assert!(validate(&with_storage(STATE, "", &format!("{head}    ports: 80\n"))).is_err(), "not a list");
        for ports in ["      - 127.0.0.1:${KONAK_PORT}:80/tcp\n", "      - '127.0.0.1:9000:9000'\n", "      - target: 80\n        published: 8080\n        host_ip: 127.0.0.1\n        protocol: tcp\n"] {
            assert_eq!(validate(&with_storage(STATE, "", &format!("{head}    ports:\n{ports}"))), Ok(()), "{ports}");
        }
    }

    #[test]
    fn named_volume_rejected() {
        let short = with_storage(STATE, "", &svc("      - db:/var/lib/db\n"));
        assert!(check_contract(&short).unwrap_err().contains("${VAR}"), "a named volume is not a ${{VAR}} bind");
        let top = with_storage(STATE, "", &format!("{}volumes:\n  db:\n", svc("      - ${DATA}:/a\n")));
        assert!(check_contract(&top).unwrap_err().contains("top-level volumes"));
    }

    #[test]
    fn dot_path_rejected() {
        for src in ["./data", "../data"] {
            let m = with_storage(STATE, "", &svc(&format!("      - {src}:/data\n")));
            assert!(check_contract(&m).unwrap_err().contains("./ path"), "{src}");
        }
    }

    #[test]
    fn host_path_rejected() {
        for src in ["/srv/data", "~/data", "C:\\data", "/mnt/c/x"] {
            let m = with_storage(STATE, "", &svc(&format!("      - {src}:/data\n")));
            assert!(check_contract(&m).unwrap_err().contains("host path"), "{src}");
        }
        let long = with_storage(STATE, "", &svc("      - type: bind\n        source: /etc\n        target: /x\n"));
        assert!(check_contract(&long).unwrap_err().contains("host path"));
    }

    #[test]
    fn undeclared_var_rejected() {
        let m = with_storage(STATE, "", &svc("      - ${OTHER}:/data\n"));
        let e = check_contract(&m).unwrap_err();
        assert!(e.contains("OTHER") && e.contains("not a declared storage variable"), "{e}");
        let default = with_storage(STATE, "", &svc("      - ${DATA:-./x}:/data\n"));
        assert!(check_contract(&default).is_err(), "a default is not a declared variable");
    }

    #[test]
    fn content_needs_runs_as_and_after_state_rewind() {
        let content = r#"{"DATA":{"role":"state","path":"data"},"FILES":{"role":"content","owner":33,"mode":"0770"}}"#;
        let rw = r#"{"DATA":{"role":"state","path":"data"},"M":{"role":"library","library":"media","access":"rw","owner":0,"mode":"0777"}}"#;
        let ro = r#"{"DATA":{"role":"state","path":"data"},"M":{"role":"library","library":"media","access":"ro","owner":0,"mode":"0755"}}"#;
        let compose = svc("      - ${DATA}:/a\n");
        for storage in [content, rw] {
            assert!(check_contract(&with_storage(storage, "", &compose)).unwrap_err().contains("runs_as"));
            assert!(check_contract(&with_storage(storage, r#""runs_as":[33,33],"#, &compose)).unwrap_err().contains("after_state_rewind"));
            assert!(check_contract(&with_storage(storage, r#""after_state_rewind":"true","#, &compose)).unwrap_err().contains("runs_as"));
            assert_eq!(check_contract(&with_storage(storage, r#""runs_as":[33,33],"after_state_rewind":"true","#, &compose)), Ok(()));
        }
        assert_eq!(check_contract(&with_storage(ro, "", &compose)), Ok(()), "a read-only library needs neither");
        // validate enforces the contract.
        assert!(validate(&with_storage(rw, "", &compose)).unwrap_err().contains("runs_as"));
        assert!(validate(&with_storage(STATE, "", &svc("      - ./data:/a\n"))).unwrap_err().contains("./ path"));
        assert!(validate(&with_storage(STATE, "", &svc("      - /etc/localtime:/etc/localtime:ro\n"))).unwrap_err().contains("host path"));
        assert_eq!(validate(&with_storage(rw, r#""runs_as":[33,33],"after_state_rewind":"true","#, &compose)), Ok(()));
    }

    #[test]
    fn nested_storage_paths_rejected() {
        let two = |role: &str, a: &str, b: &str| format!(r#"{{"DATA":{{"role":"state","path":"data"}},"A":{{"role":"{role}","path":"{a}"}},"B":{{"role":"{role}","path":"{b}"}}}}"#);
        for role in ["state", "cache"] {
            // A nested state path is refused before nesting is looked at (`state_paths_are_one_folder`).
            let nested = |p: &str| role == "state" && p.contains('/');
            for (a, b) in [("x", "x/y"), ("x/y", "x"), ("x", "x"), ("x/y", "x/y/z/w")].into_iter().filter(|(a, b)| !nested(a) && !nested(b)) {
                let e = validate(&with_storage(&two(role, a, b), "", MIN)).unwrap_err();
                assert!(e.contains("nest"), "{role} {a} {b}: {e}");
            }
            for (a, b) in [("x", "xy"), ("x/y", "x/z"), ("xy", "x")].into_iter().filter(|(a, b)| !nested(a) && !nested(b)) {
                assert_eq!(validate(&with_storage(&two(role, a, b), "", MIN)), Ok(()), "{role} {a} {b}");
            }
        }
        // State and cache live in different places: the same path in each does not nest.
        let both = r#"{"DATA":{"role":"state","path":"data"},"C":{"role":"cache","path":"data"}}"#;
        assert_eq!(validate(&with_storage(both, "", MIN)), Ok(()));
        let under_data = r#"{"DATA":{"role":"state","path":"data"},"DB":{"role":"state","path":"data/db"}}"#;
        assert!(validate(&with_storage(under_data, "", MIN)).is_err(), "refused (a nested state path is one folder too few)");
    }

    #[test]
    fn cache_seed_names_are_plain_file_names() {
        let with_seed = |seed: &str| format!(r#"{{"DATA":{{"role":"state","path":"data"}},"T":{{"role":"cache","path":"thumbs","seed":{seed}}}}}"#);
        let m = with_storage(&with_seed(r#"[".immich","a_b-1.txt"]"#), "", MIN);
        assert_eq!(m.0.storage["T"], Storage::Cache { path: "thumbs".into(), seed: vec![".immich".into(), "a_b-1.txt".into()] });
        assert_eq!(validate(&m), Ok(()));
        for bad in [r#"[""]"#, r#"["."]"#, r#"[".."]"#, r#"["a/b"]"#, r#"["/x"]"#, r#"["a b"]"#, r#"["a\\b"]"#, r#"["x","x"]"#] {
            let e = validate(&with_storage(&with_seed(bad), "", MIN)).unwrap_err();
            assert!(e.contains("seed"), "{bad}: {e}");
        }
        // Only a cache entry has seeds, and none is written out when it has none.
        assert!(serde_json::from_str::<Storage>(r#"{"role":"state","path":"a","seed":["x"]}"#).is_err());
        let plain = with_storage(r#"{"DATA":{"role":"state","path":"data"},"C":{"role":"cache","path":"c"}}"#, "", MIN);
        assert_eq!(serde_json::to_value(&plain.0.storage["C"]).unwrap(), serde_json::json!({"role": "cache", "path": "c"}));
    }

    /// Container targets may nest (a cache bound inside a library's mount, as Immich's thumbnails
    /// sit under /data): the sources are separate declared variables.
    #[test]
    fn nested_container_targets_accepted() {
        let storage = r#"{"DATA":{"role":"state","path":"data"},"THUMBS":{"role":"cache","path":"thumbs"},"P":{"role":"library","library":"photos","access":"rw","owner":0,"mode":"0770"}}"#;
        let compose = svc("      - ${P}:/data\n      - ${THUMBS}:/data/thumbs\n      - ${DATA}:/data/profile\n");
        let m = with_storage(storage, r#""runs_as":[0,0],"after_state_rewind":"true","#, &compose);
        assert_eq!(check_contract(&m), Ok(()));
        assert_eq!(validate(&m), Ok(()));
    }

    #[test]
    fn bad_mode_rejected() {
        for (mode, ok) in [("0700", true), ("0777", true), ("0750", true), ("0600", false), ("777", false), ("0778", false), ("01777", false), ("abc", false), ("", false)] {
            let storage = format!(r#"{{"DATA":{{"role":"state","path":"data"}},"F":{{"role":"content","owner":1,"mode":"{mode}"}}}}"#);
            let r = validate(&with_storage(&storage, r#""runs_as":[1,1],"after_state_rewind":"true","#, MIN));
            assert_eq!(r.is_ok(), ok, "{mode}: {r:?}");
            if !ok {
                assert!(r.unwrap_err().contains("mode"), "{mode}");
            }
        }
        let lib = r#"{"DATA":{"role":"state","path":"data"},"M":{"role":"library","library":"media","access":"ro","owner":0,"mode":"0644"}}"#;
        assert!(validate(&with_storage(lib, "", MIN)).unwrap_err().contains("mode"));
        let unknown = r#"{"DATA":{"role":"state","path":"data"},"M":{"role":"library","library":"desktop","access":"ro","owner":0,"mode":"0755"}}"#;
        assert!(validate(&with_storage(unknown, "", MIN)).unwrap_err().contains("library"));
        for path in ["", "/abs", "../x", "a/../b", "a b", "a/./b", "a//b"] {
            let storage = format!(r#"{{"DATA":{{"role":"state","path":"{path}"}}}}"#);
            assert!(validate(&with_storage(&storage, "", MIN)).unwrap_err().contains("path"), "{path:?}");
        }
    }

    #[test]
    fn needs_a_state_entry() {
        let cache_only = r#"{"C":{"role":"cache","path":"c"}}"#;
        assert!(validate(&with_storage(cache_only, "", MIN)).unwrap_err().contains("state"));
        assert!(validate(&with_storage("{}", "", MIN)).unwrap_err().contains("state"));
        assert_eq!(validate(&with_storage(STATE, "", MIN)), Ok(()));
    }

    /// Every catalog definition binds only its declared storage (so no host path such as
    /// /etc/localtime: composes read `${KONAK_TZ}`) and declares who it runs as.
    #[test]
    fn catalog_meets_storage_contract() {
        for m in every_definition() {
            assert_eq!(check_contract(m), Ok(()), "{} {}", m.0.id, m.0.revision);
            assert!(m.0.runs_as.is_some(), "{} declares runs_as", m.0.id);
            assert!(m.named_volumes().is_empty(), "{}", m.0.id);
        }
    }

    #[test]
    fn labels() {
        for ok in ["a", "jellyfin", "my-app2", &"a".repeat(63)] {
            assert!(valid_label(ok), "{ok}");
        }
        for bad in ["", "-a", "a-", "A", "a_b", "a.b", &"a".repeat(64), "ü"] {
            assert!(!valid_label(bad), "{bad}");
        }
    }

    /// The app-id test the scripts make (`[[ "$id" =~ <this> ]]`), copied into every script that takes
    /// an app id.
    const SCRIPT_ID_RE: &str = "^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$";

    /// Item 45.19: every app-id test in the scripts (the files in `scripts/` and the scripts inside
    /// the Rust files) is the same text, and that text accepts exactly what `valid_label` accepts.
    #[test]
    fn every_scripts_app_id_test_is_valid_label() {
        let root = manifest_dir();
        let mut found = 0;
        for dir in ["scripts", "src"] {
            for e in std::fs::read_dir(root.join(dir)).unwrap() {
                let path = e.unwrap().path();
                if !matches!(path.extension().and_then(|x| x.to_str()), Some("sh" | "rs")) || path.ends_with("catalog.rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for (n, line) in text.lines().enumerate() {
                    for (at, _) in line.match_indices("=~ ^[a-z0-9]") {
                        let re = line[at + 3..].split_whitespace().next().unwrap();
                        assert_eq!(re, SCRIPT_ID_RE, "{}:{}", path.display(), n + 1);
                        found += 1;
                    }
                }
            }
        }
        // 5 script files and 8 scripts in the Rust files (2026-12-20).
        assert!(found >= 13, "{found}");
        let Some(bash) = crate::restore::script_tests::git_bash() else {
            eprintln!("Git for Windows' bash not found: the bash half skipped");
            return;
        };
        // No newline in a sample: Windows' command line does not carry one to Git's bash intact.
        let samples = ["a", "jellyfin", "my-app2", "0", &"a".repeat(63), "", "-a", "a-", "A", "a_b", "a.b", "a b", &"a".repeat(64), "ü", "a/b"];
        let script = format!("for id in \"$@\"; do if [[ \"$id\" =~ {SCRIPT_ID_RE} ]]; then echo 1; else echo 0; fi; done");
        let out = std::process::Command::new(bash).env("LC_ALL", "C.UTF-8").arg("-c").arg(&script).arg("bash").args(samples).output().unwrap();
        let got: Vec<bool> = String::from_utf8_lossy(&out.stdout).lines().map(|l| l == "1").collect();
        let want: Vec<bool> = samples.iter().map(|s| valid_label(s)).collect();
        assert_eq!(got, want, "{samples:?}");
    }

    #[test]
    fn default_names_are_unique_and_not_library_names() {
        let mut seen = std::collections::HashSet::new();
        for m in all() {
            assert!(seen.insert(m.0.default_name.as_str()), "{}: default_name {} is used twice", m.0.id, m.0.default_name);
            assert!(!LIBRARIES.contains(&m.0.default_name.as_str()), "{}: default_name {} is a library name", m.0.id, m.0.default_name);
        }
    }

    /// True when `id` appears in `text` as a whole word (not inside a longer word or identifier).
    fn names_word(text: &str, id: &str) -> bool {
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        text.match_indices(id).any(|(i, _)| {
            !text[..i].chars().next_back().is_some_and(word) && !text[i + id.len()..].chars().next().is_some_and(word)
        })
    }

    #[test]
    fn whole_word_match_ignores_ids_inside_other_words() {
        assert!(names_word("e.g. `demo` here", "demo"));
        assert!(names_word("demo", "demo"));
        assert!(!names_word("demonstrate", "demo"));
        assert!(!names_word("a_demo_b and my-demo", "demo"));
    }

    #[test]
    fn generic_sources_name_no_catalog_id() {
        fn non_test(src: &str) -> &str {
            src.split("#[cfg(test)]").next().unwrap()
        }
        let sources = [
            ("mcp.rs", non_test(include_str!("mcp.rs"))),
            ("build.rs", non_test(include_str!("../build.rs"))),
            ("api.ts", include_str!("../../src/lib/panel/api.ts")),
        ];
        for m in all() {
            for (name, text) in sources {
                assert!(!names_word(text, &m.0.id), "{name} names the catalog id {}", m.0.id);
            }
        }
    }
}
