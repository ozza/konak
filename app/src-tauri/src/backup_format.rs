//! The backup file format (`.konakbackup`), shared by the backup engine (writer) and the restore
//! engine (reader).
//!
//! Layout of a file:
//! - the plain-text magic line `KONAK-BACKUP\n` (13 bytes), so Konak can tell its own files without
//!   the password;
//! - an age v1 file (<https://age-encryption.org/v1>) with one scrypt passphrase stanza: the payload
//!   is ChaCha20-Poly1305 in 64 KiB chunks, each authenticated, the last one marked, so any changed
//!   byte or a truncation fails decryption at that point;
//! - inside it, a zstd stream; inside that, a tar stream (ustar/GNU headers) of regular files only,
//!   written in this order (files of some earlier builds have Photos and Media before the apps;
//!   readers take any order between the manifest and the checksums):
//!   - `manifest.json`, always the first entry (`Manifest`);
//!   - `konak/ca/root.crt`, `konak/ca/root.key`, `konak/state.json` (apps, rendered ports),
//!     `konak/settings.json` (never the password);
//!   - `apps/<id>/folder/<NNNNNN>`: consecutive chunks (at most `CHUNK` bytes each) of GNU tar's
//!     output for the app's folder, `tar -C /var/lib/konak/apps -cpf - <id>` (members start with
//!     `<id>/`, numeric owners, xattrs, ACLs); concatenated in order, they are that tar stream;
//!   - `apps/<id>/volumes/<name>/<NNNNNN>`: the same for `podman volume export <podman_name>`;
//!   - `content/<app id>/<VAR>/<relative path>`: the files of an app's content folder (storage
//!     variable `VAR`), one entry each, for the apps whose content was chosen (format 2);
//!   - `<library>/<relative path>` (`photos/...`, `media/...`, one of `catalog::LIBRARIES`): the
//!     chosen libraries' files, one entry each;
//!
//!     user files come after the apps, so an app's database never refers to a file the archive
//!     misses (an app keeps taking uploads while its files are read); a restore puts them in place
//!     before it starts an app that mounts them. An app's cache is never in a file;
//!   - `checksums.json`, always the last entry (`Checksums`): size and SHA-256 of every entry
//!     before it, in archive order (manifest included).
//!
//! The manifest comes first so it can be read without decrypting the whole file, which also means
//! it cannot hold checksums of data written after it; those come last. A reader therefore knows an
//! entry's data matched its checksum only once it reaches `checksums.json` (age has already
//! authenticated every byte by then). A restore must verify the whole file (`verify`) before it
//! changes anything, or stage what it extracts until `Backup::for_each_entry` returns `Ok`.

use age::secrecy::SecretString;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;

pub const MAGIC: &[u8] = b"KONAK-BACKUP\n";
/// The format this build writes and the newest it reads. 2: content entries, and the manifest lists
/// user files as `libraries` and `content` (format 1 had `photos_bytes` and `media_bytes`).
pub const FORMAT: u32 = 2;
/// The first format of backups made with Konak's storage roles. An app in an older file was backed
/// up from the folder layout before them, which this Konak cannot restore (`restore_legacy_app`).
pub const STORAGE_ROLES_FORMAT: u32 = 2;
/// Distro streams are cut into entries of at most this many bytes.
pub const CHUNK: usize = 16 << 20;
/// scrypt work factor for new files, `N = 2^18` (age's reference implementation uses the same).
pub const SCRYPT_LOG_N: u8 = 18;
/// The highest work factor a reader accepts (`N = 2^20`, about 1 GiB of memory), which bounds what
/// a crafted file can cost.
const MAX_LOG_N: u8 = 20;
const MANIFEST: &str = "manifest.json";
const CHECKSUMS: &str = "checksums.json";
const MAX_MANIFEST: u64 = 16 << 20;
const MAX_CHECKSUMS: u64 = 512 << 20;
/// Entries a file may hold. Each one costs a line in the list of what was read before
/// `checksums.json` is reached, so a crafted file of empty entries could otherwise fill the memory;
/// no `checksums.json` under `MAX_CHECKSUMS` can list this many (each entry takes 90 bytes or more).
const MAX_ENTRIES: usize = 10_000_000;
const ZSTD_LEVEL: i32 = 3;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(from = "ManifestFile")]
pub struct Manifest {
    pub format: u32,
    pub konak_version: String,
    /// The Konak install that wrote the file (`backup::install_id`); retention deletes only its own
    /// files. `None` in files of earlier builds.
    #[serde(default)]
    pub install_id: Option<String>,
    /// Proof that this PC's Konak wrote the file: hex HMAC-SHA256 over
    /// `install_id:created_unix:<apps digest>` (the SHA-256 of the ordered app ids and records, so
    /// the proof vouches for exactly the records a restore may run) with the install key that never
    /// leaves the PC (`backup::own_proof`). `None` in files of earlier builds, or when no key was
    /// available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_proof: Option<String>,
    pub created_unix: u64,
    pub apps: Vec<AppManifest>,
    /// The libraries in the file, with their estimated size at the start of the backup.
    #[serde(default)]
    pub libraries: BTreeMap<String, u64>,
    /// The apps whose content folders are in the file, with their estimated size.
    #[serde(default)]
    pub content: BTreeMap<String, u64>,
    /// Which `konak/...` entries the file has (`ca/root.crt`, `ca/root.key`, `state.json`, `settings.json`).
    #[serde(default)]
    pub konak_files: Vec<String>,
}

/// `Manifest` as read: a format-1 file names its Photos and Media folders `photos_bytes` and
/// `media_bytes`, which are those libraries.
#[derive(Deserialize)]
struct ManifestFile {
    format: u32,
    konak_version: String,
    #[serde(default)]
    install_id: Option<String>,
    #[serde(default)]
    own_proof: Option<String>,
    created_unix: u64,
    apps: Vec<AppManifest>,
    #[serde(default)]
    libraries: BTreeMap<String, u64>,
    #[serde(default)]
    content: BTreeMap<String, u64>,
    #[serde(default)]
    konak_files: Vec<String>,
    #[serde(default)]
    photos_bytes: Option<u64>,
    #[serde(default)]
    media_bytes: Option<u64>,
}

impl From<ManifestFile> for Manifest {
    fn from(f: ManifestFile) -> Self {
        let mut libraries = f.libraries;
        for (library, bytes) in [("photos", f.photos_bytes), ("media", f.media_bytes)] {
            if let Some(b) = bytes {
                libraries.entry(library.to_string()).or_insert(b);
            }
        }
        Manifest { format: f.format, konak_version: f.konak_version, install_id: f.install_id, own_proof: f.own_proof, created_unix: f.created_unix, apps: f.apps, libraries, content: f.content, konak_files: f.konak_files }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AppManifest {
    pub id: String,
    pub name: String,
    pub claimed: bool,
    pub stopped: bool,
    /// Estimated size of the app's folder and volumes, measured before it was archived.
    pub size_bytes: u64,
    #[serde(default)]
    pub volumes: Vec<VolumeManifest>,
    /// The image references of the app's definition (its record's compose, else the catalog's) at
    /// backup time (`compose_images`), so a restore can tell
    /// data from newer or much older images. Empty in files made before it was recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    /// The app's frozen install record, as the app was installed. A `Value` so a record of a newer
    /// format never stops this Konak from reading the manifest; a restore decides what it can use.
    /// `None` in files made before records, or when the app's record could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<serde_json::Value>,
    /// Set by `backup::inspect` only, never read from or written to a file: the backup's record has
    /// an older revision than the one installed here.
    #[serde(skip_deserializing, skip_serializing_if = "std::ops::Not::not")]
    pub older_than_installed: bool,
}

/// The `image:` references of a compose file, in order.
pub fn compose_images(compose: &str) -> Vec<String> {
    compose.lines().filter_map(|l| l.trim().strip_prefix("image:")).map(|i| i.trim().to_string()).filter(|i| !i.is_empty()).collect()
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct VolumeManifest {
    /// The compose name (`db`), as in the app's compose.yml; the entry path uses it.
    pub name: String,
    /// The Podman volume name (`nextcloud_db`), for `podman volume import`.
    pub podman_name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Checksums {
    pub entries: Vec<EntrySum>,
    /// Windows-folder files left out (unreadable, or a name that is not valid Unicode), and files
    /// that shrank while they were read (their entry is zero-padded to the size first seen).
    #[serde(default)]
    pub skipped: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct EntrySum {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// What an entry path stands for. Paths that parse to none of these are refused by the reader, so
/// a restore never sees `..`, absolute paths or other surprises.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Entry {
    Manifest,
    AppFolder { app: String, index: u32 },
    AppVolume { app: String, volume: String, index: u32 },
    /// A path under `konak/`, e.g. `ca/root.key`.
    Konak(String),
    /// A file of an app's content folder `var`; `rel` is relative to the folder, `/`-separated.
    Content { app: String, var: String, rel: String },
    /// A file of a library (`catalog::LIBRARIES`); `rel` is relative to its folder, `/`-separated.
    Library { library: String, rel: String },
    Checksums,
}

fn label_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 63 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn volume_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)) && !s.starts_with('.')
}

/// A relative path made of ordinary components only.
fn relative_ok(s: &str) -> bool {
    !s.is_empty() && !s.contains('\\') && !s.contains('\0') && s.split('/').all(|c| !c.is_empty() && c != "." && c != "..") && !s.contains(':')
}

fn index_of(s: &str) -> Option<u32> {
    (s.len() == 6 && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok())?
}

pub fn chunk_name(index: u32) -> String {
    format!("{index:06}")
}

pub fn parse_entry(path: &str) -> Option<Entry> {
    if path == MANIFEST {
        return Some(Entry::Manifest);
    }
    if path == CHECKSUMS {
        return Some(Entry::Checksums);
    }
    let (top, rest) = path.split_once('/')?;
    match top {
        "apps" => {
            let parts: Vec<&str> = rest.split('/').collect();
            match parts[..] {
                [app, "folder", i] if label_ok(app) => Some(Entry::AppFolder { app: app.into(), index: index_of(i)? }),
                [app, "volumes", v, i] if label_ok(app) && volume_ok(v) => Some(Entry::AppVolume { app: app.into(), volume: v.into(), index: index_of(i)? }),
                _ => None,
            }
        }
        "konak" if relative_ok(rest) => Some(Entry::Konak(rest.into())),
        "content" => {
            let mut parts = rest.splitn(3, '/');
            let (app, var, rel) = (parts.next()?, parts.next()?, parts.next()?);
            (label_ok(app) && crate::catalog::valid_env_name(var) && relative_ok(rel)).then(|| Entry::Content { app: app.into(), var: var.into(), rel: rel.into() })
        }
        library if crate::catalog::LIBRARIES.contains(&library) && relative_ok(rest) => Some(Entry::Library { library: library.into(), rel: rest.into() }),
        _ => None,
    }
}

// ---- Writer --------------------------------------------------------------------------------------

/// Counts the bytes written through it (the uncompressed tar stream).
struct Counting<W> {
    inner: W,
    count: u64,
}

impl<W: Write> Write for Counting<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.count += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

type Inner<W> = Counting<zstd::Encoder<'static, age::stream::StreamWriter<W>>>;

/// Streams a backup file: nothing is staged on disk, distro streams are held one chunk at a time.
pub struct Writer<W: Write> {
    tar: tar::Builder<Inner<W>>,
    sums: Vec<EntrySum>,
    skipped: Vec<String>,
}

fn header(size: u64, mode: u32, mtime: u64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Regular);
    h.set_size(size);
    h.set_mode(mode);
    h.set_mtime(mtime);
    h
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hashes what is read through it; after an early end of the source it yields zeros up to `size`
/// (and says so), so the tar header's size always holds.
struct Exact<R> {
    inner: R,
    left: u64,
    hash: Sha256,
    short: bool,
}

impl<R: Read> Read for Exact<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let want = buf.len().min(self.left as usize);
        let n = if self.short { 0 } else { self.inner.read(&mut buf[..want])? };
        let n = if n == 0 {
            self.short = true;
            buf[..want].fill(0);
            want
        } else {
            n
        };
        self.hash.update(&buf[..n]);
        self.left -= n as u64;
        Ok(n)
    }
}

impl<W: Write> Writer<W> {
    /// Writes the magic line and the age header to `out`, then `manifest` as the first entry.
    /// `log_n` is the scrypt work factor (`SCRYPT_LOG_N`; tests use less).
    pub fn new(out: W, password: &SecretString, manifest: &Manifest, log_n: u8) -> io::Result<Self> {
        Self::with_manifest_json(out, password, &serde_json::to_vec_pretty(manifest)?, manifest.created_unix, log_n)
    }

    /// `new` with the manifest entry as given: tests write files of an earlier format with it.
    pub(crate) fn with_manifest_json(mut out: W, password: &SecretString, body: &[u8], mtime: u64, log_n: u8) -> io::Result<Self> {
        out.write_all(MAGIC)?;
        let mut recipient = age::scrypt::Recipient::new(password.clone());
        recipient.set_work_factor(log_n);
        let enc = age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient)).map_err(io::Error::other)?;
        let age = enc.wrap_output(out)?;
        let zstd = zstd::Encoder::new(age, ZSTD_LEVEL)?;
        let mut w = Writer { tar: tar::Builder::new(Counting { inner: zstd, count: 0 }), sums: vec![], skipped: vec![] };
        w.append(MANIFEST, body.len() as u64, body, 0o600, mtime)?;
        Ok(w)
    }

    /// Uncompressed bytes written so far.
    pub fn bytes(&self) -> u64 {
        self.tar.get_ref().count
    }

    /// Appends exactly `size` bytes read from `data` as `path`. Returns false when `data` ended early
    /// (the rest was zero-filled and the path is listed in `skipped`). The manifest and the
    /// checksums are written by `new` and `finish` only.
    pub fn add_reader(&mut self, path: &str, size: u64, data: impl Read, mode: u32, mtime: u64) -> io::Result<bool> {
        match parse_entry(path) {
            Some(Entry::Manifest | Entry::Checksums) | None => Err(io::Error::new(io::ErrorKind::InvalidInput, format!("not a valid entry path: {path}"))),
            Some(_) => self.append(path, size, data, mode, mtime),
        }
    }

    fn append(&mut self, path: &str, size: u64, data: impl Read, mode: u32, mtime: u64) -> io::Result<bool> {
        let mut exact = Exact { inner: data, left: size, hash: Sha256::new(), short: false };
        let mut h = header(size, mode, mtime);
        self.tar.append_data(&mut h, path, &mut exact)?;
        if exact.short {
            self.skipped.push(format!("{path} (changed while it was read)"));
        }
        self.sums.push(EntrySum { path: path.into(), size, sha256: hex(&exact.hash.finalize()) });
        Ok(!exact.short)
    }

    pub fn add_bytes(&mut self, path: &str, data: &[u8], mode: u32, mtime: u64) -> io::Result<()> {
        self.add_reader(path, data.len() as u64, data, mode, mtime).map(|_| ())
    }

    /// Appends a stream of unknown length as consecutive chunks `<prefix>/000000`, `000001`, ...
    /// `progress` hears the total uncompressed bytes after each chunk. Returns the stream's length.
    pub fn add_stream(&mut self, prefix: &str, mut data: impl Read, mtime: u64, progress: &mut dyn FnMut(u64)) -> io::Result<u64> {
        let mut buf = vec![0u8; CHUNK];
        let (mut index, mut total) = (0u32, 0u64);
        loop {
            let mut filled = 0;
            while filled < CHUNK {
                match data.read(&mut buf[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            if filled == 0 {
                return Ok(total);
            }
            self.add_bytes(&format!("{prefix}/{}", chunk_name(index)), &buf[..filled], 0o600, mtime)?;
            total += filled as u64;
            index += 1;
            progress(self.bytes());
            if filled < CHUNK {
                return Ok(total);
            }
        }
    }

    /// Records a left-out file in `checksums.json`.
    pub fn skip(&mut self, what: String) {
        self.skipped.push(what);
    }

    /// Writes `checksums.json`, ends the tar, zstd and age streams, and returns `out` (unflushed
    /// beyond what the streams wrote; a caller with a file syncs it).
    pub fn finish(mut self, mtime: u64) -> io::Result<(W, Checksums)> {
        let sums = Checksums { entries: std::mem::take(&mut self.sums), skipped: std::mem::take(&mut self.skipped) };
        let body = serde_json::to_vec(&sums)?;
        let mut h = header(body.len() as u64, 0o600, mtime);
        self.tar.append_data(&mut h, CHECKSUMS, body.as_slice())?;
        let counting = self.tar.into_inner()?;
        let age = counting.inner.finish()?;
        Ok((age.finish()?, sums))
    }
}

// ---- Reader --------------------------------------------------------------------------------------

/// Reader errors are short codes (locale keys under `errors.`); details go to the caller's log
/// through `detail`.
#[derive(Debug, PartialEq)]
pub struct ReadError {
    pub code: &'static str,
    pub detail: String,
}

impl ReadError {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        ReadError { code, detail: detail.into() }
    }
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

fn damaged(e: impl std::fmt::Display) -> ReadError {
    ReadError::new("backup_damaged", e.to_string())
}

type Plain = zstd::Decoder<'static, BufReader<age::stream::StreamReader<BufReader<std::fs::File>>>>;

/// An opened backup: its manifest, and the rest of the archive to walk once.
pub struct Backup {
    pub manifest: Manifest,
    manifest_sum: EntrySum,
    rest: tar::Archive<Plain>,
}

/// Whether `path` starts with Konak's magic line (no password needed).
pub fn has_magic(path: &Path) -> bool {
    let mut buf = [0u8; MAGIC.len()];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut buf)).is_ok() && buf == MAGIC
}

/// Opens a backup file and reads its manifest. Errors: `backup_not_konak` (not a Konak backup),
/// `backup_wrong_password`, `backup_newer_format` (made by a newer Konak), `backup_damaged`.
pub fn open(path: &Path, password: &SecretString) -> Result<Backup, ReadError> {
    open_file(std::fs::File::open(path).map_err(|e| ReadError::new("backup_unreadable", e.to_string()))?, password)
}

/// `open` for a file already open, read from its current position.
pub fn open_file(file: std::fs::File, password: &SecretString) -> Result<Backup, ReadError> {
    let mut file = BufReader::new(file);
    let mut magic = [0u8; MAGIC.len()];
    if file.read_exact(&mut magic).is_err() || magic != MAGIC {
        return Err(ReadError::new("backup_not_konak", "no Konak magic line"));
    }
    let dec = age::Decryptor::new(file).map_err(|e| ReadError::new("backup_not_konak", e.to_string()))?;
    if !dec.is_scrypt() {
        return Err(ReadError::new("backup_not_konak", "not passphrase-encrypted"));
    }
    let mut identity = age::scrypt::Identity::new(password.clone());
    identity.set_max_work_factor(MAX_LOG_N);
    let plain = dec.decrypt(std::iter::once(&identity as &dyn age::Identity)).map_err(|e| match e {
        age::DecryptError::DecryptionFailed | age::DecryptError::NoMatchingKeys => ReadError::new("backup_wrong_password", e.to_string()),
        e => damaged(e),
    })?;
    let mut plain = zstd::Decoder::new(plain).map_err(damaged)?;
    let (manifest, manifest_sum) = read_manifest(&mut plain)?;
    Ok(Backup { manifest, manifest_sum, rest: tar::Archive::new(plain) })
}

/// Reads the first tar entry by hand (header, data, padding), so the rest of the stream can go to
/// a `tar::Archive` that starts at the next header.
fn read_manifest(r: &mut impl Read) -> Result<(Manifest, EntrySum), ReadError> {
    let mut block = [0u8; 512];
    r.read_exact(&mut block).map_err(damaged)?;
    let h = tar::Header::from_byte_slice(&block);
    let path = h.path().map_err(damaged)?.to_string_lossy().to_string();
    let size = h.size().map_err(damaged)?;
    if path != MANIFEST || h.entry_type() != tar::EntryType::Regular || size > MAX_MANIFEST {
        return Err(damaged(format!("first entry is {path}, not the manifest")));
    }
    if h.cksum().map_err(damaged)? != tar_checksum(&block) {
        return Err(damaged("manifest header checksum"));
    }
    let mut data = vec![0u8; size as usize];
    r.read_exact(&mut data).map_err(damaged)?;
    let pad = (512 - size % 512) % 512;
    io::copy(&mut r.take(pad), &mut io::sink()).map_err(damaged)?;
    let version: serde_json::Value = serde_json::from_slice(&data).map_err(damaged)?;
    match version.get("format").and_then(|f| f.as_u64()) {
        Some(f) if f > FORMAT as u64 => return Err(ReadError::new("backup_newer_format", format!("format {f}, this Konak reads up to {FORMAT}"))),
        Some(_) => {}
        None => return Err(damaged("manifest without a format")),
    }
    let manifest: Manifest = serde_json::from_slice(&data).map_err(damaged)?;
    let sum = EntrySum { path: MANIFEST.into(), size, sha256: hex(&Sha256::digest(&data)) };
    Ok((manifest, sum))
}

/// The ustar header checksum: the header's bytes summed with the checksum field read as spaces.
fn tar_checksum(block: &[u8; 512]) -> u32 {
    block.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { b as u32 }).sum()
}

/// Hashes everything read through it. With `expect` (a second read), the entry is checked as it
/// is read: more bytes than verified fail at once, a different hash at its end, before the end is
/// handed out as read; `changed` tells it.
struct Hashing<'a, R> {
    inner: &'a mut R,
    hash: Sha256,
    count: u64,
    expect: Option<&'a EntrySum>,
    changed: bool,
}

impl<R: Read> Read for Hashing<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hash.update(&buf[..n]);
        self.count += n as u64;
        if let Some(e) = self.expect {
            let at_end = n == 0 && !buf.is_empty();
            if self.count > e.size || (at_end && (self.count != e.size || hex(&self.hash.clone().finalize()) != e.sha256)) {
                self.changed = true;
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} changed since it was verified", e.path)));
            }
        }
        Ok(n)
    }
}

fn changed(detail: impl Into<String>) -> ReadError {
    ReadError::new("restore_file_changed", detail)
}

impl Backup {
    /// Walks every entry after the manifest, in archive order. `f` gets each entry (never the
    /// checksums) and may read any part of its data; the rest is read and hashed here. Returns the
    /// checksums once every entry matched them; any mismatch, a missing or misplaced
    /// `checksums.json`, an unknown entry path, a non-file entry or more than `MAX_ENTRIES` entries
    /// is `backup_damaged`.
    pub fn for_each_entry(self, mut f: impl FnMut(&Entry, &str, &mut dyn Read) -> Result<(), String>) -> Result<Checksums, ReadError> {
        self.entries(None, MAX_ENTRIES, |e, p, _, r| f(e, p, r))
    }

    /// `for_each_entry` for a second read of a file whose first read gave `verified` (its
    /// checksums' entries): each entry must be the one verified at its place, checked as it is
    /// read (`Hashing`), so an entry that differs fails (`restore_file_changed`) before its end is
    /// handed out and before the next entry is. A server that does not keep the file still between
    /// the reads cannot get other bytes used. `f` also gets each entry's modification time (Unix
    /// seconds, 0 when the backup did not know it).
    pub fn for_each_entry_again(self, verified: &[EntrySum], f: impl FnMut(&Entry, &str, u64, &mut dyn Read) -> Result<(), String>) -> Result<Checksums, ReadError> {
        self.entries(Some(verified), MAX_ENTRIES, f)
    }

    pub(crate) fn entries(mut self, expected: Option<&[EntrySum]>, max_entries: usize, mut f: impl FnMut(&Entry, &str, u64, &mut dyn Read) -> Result<(), String>) -> Result<Checksums, ReadError> {
        let mut seen = vec![self.manifest_sum.clone()];
        if expected.is_some_and(|x| x.first() != seen.first()) {
            return Err(changed("the manifest changed since it was verified"));
        }
        let mut checksums: Option<Checksums> = None;
        for entry in self.rest.entries().map_err(damaged)? {
            let mut entry = entry.map_err(damaged)?;
            if checksums.is_some() {
                return Err(damaged("entries after checksums.json"));
            }
            let path = entry.path().map_err(damaged)?.to_str().ok_or_else(|| damaged("entry path is not Unicode"))?.to_string();
            if entry.header().entry_type() != tar::EntryType::Regular {
                return Err(damaged(format!("{path} is not a regular file")));
            }
            let kind = parse_entry(&path).ok_or_else(|| damaged(format!("unexpected entry {path}")))?;
            match kind {
                Entry::Manifest => return Err(damaged("a second manifest")),
                Entry::Checksums => {
                    if entry.size() > MAX_CHECKSUMS {
                        return Err(damaged("checksums.json too large"));
                    }
                    let mut body = vec![];
                    entry.read_to_end(&mut body).map_err(damaged)?;
                    checksums = Some(serde_json::from_slice(&body).map_err(damaged)?);
                }
                kind => {
                    if seen.len() >= max_entries {
                        return Err(damaged(format!("too many entries (more than {})", max_entries - 1)));
                    }
                    let expect = match expected {
                        Some(x) => Some(x.get(seen.len()).filter(|e| e.path == path).ok_or_else(|| changed(format!("{path} was not there when the file was verified")))?),
                        None => None,
                    };
                    let mtime = entry.header().mtime().unwrap_or(0);
                    let mut h = Hashing { inner: &mut entry, hash: Sha256::new(), count: 0, expect, changed: false };
                    let handed = f(&kind, &path, mtime, &mut h);
                    if h.changed {
                        return Err(changed(format!("{path} changed since it was verified")));
                    }
                    handed.map_err(|e| ReadError::new("backup_restore_failed", e))?;
                    let rest = io::copy(&mut h, &mut io::sink());
                    if h.changed {
                        return Err(changed(format!("{path} changed since it was verified")));
                    }
                    rest.map_err(damaged)?;
                    seen.push(EntrySum { path, size: h.count, sha256: hex(&h.hash.finalize()) });
                }
            }
        }
        let sums = checksums.ok_or_else(|| damaged("no checksums.json (file cut short)"))?;
        if expected.is_some_and(|x| x != seen) {
            return Err(changed("the file changed since it was verified"));
        }
        if sums.entries != seen {
            let first = sums.entries.iter().zip(&seen).find(|(a, b)| a != b).map(|(a, _)| a.path.clone());
            return Err(damaged(format!("checksums do not match ({} listed, {} read, first difference {first:?})", sums.entries.len(), seen.len())));
        }
        Ok(sums)
    }
}

/// Reads the whole file: decrypts it and checks every entry against its checksum.
pub fn verify(path: &Path, password: &SecretString) -> Result<(Manifest, Checksums), ReadError> {
    let backup = open(path, password)?;
    let manifest = backup.manifest.clone();
    let sums = backup.for_each_entry(|_, _, _| Ok(()))?;
    Ok((manifest, sums))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const TEST_LOG_N: u8 = 10;

    pub fn pw(s: &str) -> SecretString {
        SecretString::from(s.to_string())
    }

    pub fn manifest(created: u64) -> Manifest {
        Manifest {
            format: FORMAT,
            konak_version: "0.1.0".into(),
            install_id: None,
            own_proof: None,
            created_unix: created,
            apps: vec![AppManifest {
                id: "nextcloud".into(),
                name: "cloud".into(),
                claimed: true,
                stopped: false,
                size_bytes: 10,
                volumes: vec![VolumeManifest { name: "db".into(), podman_name: "nextcloud_db".into() }],
                images: vec![],
                record: None,
                older_than_installed: false,
            }],
            libraries: BTreeMap::from([("photos".to_string(), 3)]),
            content: BTreeMap::new(),
            konak_files: vec!["ca/root.crt".into()],
        }
    }

    /// Writes a small backup to `path`; `stream` becomes `apps/nextcloud/volumes/db/...`.
    pub fn write_sample(path: &Path, password: &str, m: &Manifest, stream: &[u8]) -> Checksums {
        let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
        let mut w = Writer::new(file, &pw(password), m, TEST_LOG_N).unwrap();
        w.add_stream("apps/nextcloud/folder", &b"folder tar bytes"[..], 1, &mut |_| {}).unwrap();
        w.add_stream("apps/nextcloud/volumes/db", stream, 1, &mut |_| {}).unwrap();
        w.add_bytes("konak/ca/root.crt", b"-----BEGIN CERTIFICATE-----", 0o600, 1).unwrap();
        assert!(w.add_reader("photos/2026/a.jpg", 3, &b"jpg"[..], 0o644, 1).unwrap());
        // A file that shrank after its size was taken: padded, and listed as skipped.
        assert!(!w.add_reader("photos/2026/b.jpg", 4, &b"ab"[..], 0o644, 1).unwrap());
        let (mut file, sums) = w.finish(1).unwrap();
        file.flush().unwrap();
        sums
    }

    fn temp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("konak-format-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A backup written by Konak 0.1.2 (age 0.11), kept so an encryption library update cannot stop old
    /// backups from opening. Rewrite it only on purpose: `KONAK_WRITE_FIXTURE=1 cargo test --lib write_old_backup_fixture -- --ignored`.
    const OLD_BACKUP: &str = "src/testdata/backups/v0.1.2.konakbackup";

    #[test]
    #[ignore = "writes the fixture"]
    fn write_old_backup_fixture() {
        if std::env::var("KONAK_WRITE_FIXTURE").as_deref() == Ok("1") {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(OLD_BACKUP);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            write_sample(&path, "an old backup password", &manifest(42), b"volume bytes");
        }
    }

    #[test]
    fn a_backup_written_by_an_earlier_konak_opens() {
        let dir = temp("old");
        let expected = write_sample(&dir.join("now.konakbackup"), "x", &manifest(42), b"volume bytes");
        let _ = std::fs::remove_dir_all(&dir);
        let b = open(&Path::new(env!("CARGO_MANIFEST_DIR")).join(OLD_BACKUP), &pw("an old backup password")).unwrap();
        assert_eq!(b.manifest, manifest(42));
        let mut volume = vec![];
        let sums = b
            .for_each_entry(|e, _, r| {
                if let Entry::AppVolume { .. } = e {
                    r.read_to_end(&mut volume).map_err(|e| e.to_string())?;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(volume, b"volume bytes");
        assert_eq!(sums, expected);
        assert!(matches!(open(&Path::new(env!("CARGO_MANIFEST_DIR")).join(OLD_BACKUP), &pw("wrong")), Err(e) if e.code == "backup_wrong_password"));
    }

    #[test]
    fn round_trip() {
        let dir = temp("round");
        let path = dir.join("b.konakbackup");
        // More than one chunk, so the chunking is exercised.
        let big: Vec<u8> = (0..CHUNK + 1000).map(|i| (i % 251) as u8).collect();
        let written = write_sample(&path, "the backup password", &manifest(42), &big);
        assert!(has_magic(&path));
        let b = open(&path, &pw("the backup password")).unwrap();
        assert_eq!(b.manifest, manifest(42));
        let mut seen = vec![];
        let mut volume = vec![];
        let sums = b
            .for_each_entry(|e, p, r| {
                seen.push((e.clone(), p.to_string()));
                if let Entry::AppVolume { .. } = e {
                    r.read_to_end(&mut volume).map_err(|e| e.to_string())?;
                }
                Ok(())
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(sums, written);
        assert_eq!(volume, big, "the chunks concatenate to the stream");
        let kinds: Vec<Entry> = seen.into_iter().map(|(e, _)| e).collect();
        assert_eq!(
            kinds,
            [
                Entry::AppFolder { app: "nextcloud".into(), index: 0 },
                Entry::AppVolume { app: "nextcloud".into(), volume: "db".into(), index: 0 },
                Entry::AppVolume { app: "nextcloud".into(), volume: "db".into(), index: 1 },
                Entry::Konak("ca/root.crt".into()),
                Entry::Library { library: "photos".into(), rel: "2026/a.jpg".into() },
                Entry::Library { library: "photos".into(), rel: "2026/b.jpg".into() },
            ]
        );
        assert_eq!(sums.skipped, ["photos/2026/b.jpg (changed while it was read)"]);
        assert_eq!(sums.entries[0].path, "manifest.json");
    }

    /// A second read checks each entry against the first read's checksums as it is read: the
    /// first entry that differs (other bytes of the same size, or more bytes than verified) fails
    /// it as `restore_file_changed` before its last byte is handed out as read, and no later entry
    /// is handed out at all. A share that serves other bytes the second time cannot get them used.
    #[test]
    fn a_second_read_stops_at_the_first_entry_that_differs_from_the_verified_one() {
        let dir = temp("again");
        let path = dir.join("b.konakbackup");
        let verified = write_sample(&path, "the backup password", &manifest(1), b"volume bytes");
        let run = |stream: &[u8], m: Manifest| {
            write_sample(&path, "the backup password", &m, stream);
            let mut seen = vec![];
            let r = open(&path, &pw("the backup password")).unwrap().for_each_entry_again(&verified.entries, |_, p, _, r| {
                let read = io::copy(r, &mut io::sink()).map_err(|e| e.to_string());
                seen.push((p.to_string(), read.is_ok()));
                read.map(|_| ())
            });
            (r.map(|s| s.entries.len()).map_err(|e| e.code), seen)
        };
        let same = run(b"volume bytes", manifest(1));
        let other = run(b"volume BYTES", manifest(1));
        let longer = run(b"volume bytes and more", manifest(1));
        let manifest_changed = run(b"volume bytes", manifest(2));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(same.0, Ok(verified.entries.len()));
        let to_db = |last_ok: bool| vec![("apps/nextcloud/folder/000000".to_string(), true), ("apps/nextcloud/volumes/db/000000".to_string(), last_ok)];
        assert_eq!(other, (Err("restore_file_changed"), to_db(false)), "the reader fails at its end");
        assert_eq!(longer, (Err("restore_file_changed"), to_db(false)), "the reader fails past the verified size");
        assert_eq!(manifest_changed, (Err("restore_file_changed"), vec![]), "before any entry");
    }

    /// A file with more entries than any real backup can list is damaged, told before its list of
    /// what was read grows past the cap.
    #[test]
    fn a_file_with_too_many_entries_is_damaged() {
        let dir = temp("entries");
        let path = dir.join("b.konakbackup");
        write_sample(&path, "the backup password", &manifest(1), b"v");
        let mut handed = 0;
        let r = open(&path, &pw("the backup password")).unwrap().entries(None, 3, |_, _, _, _| {
            handed += 1;
            Ok(())
        });
        let _ = std::fs::remove_dir_all(&dir);
        let e = r.err().unwrap();
        assert_eq!((e.code, handed), ("backup_damaged", 2), "{}", e.detail);
        assert!(e.detail.contains("too many entries"), "{}", e.detail);
        const { assert!(MAX_ENTRIES as u64 * 90 > MAX_CHECKSUMS, "a checksums.json the reader takes never lists more entries than the cap") };
    }

    #[test]
    fn the_file_is_unreadable_without_the_password() {
        let dir = temp("pw");
        let path = dir.join("b.konakbackup");
        write_sample(&path, "the backup password", &manifest(1), b"secret volume data");
        let raw = std::fs::read(&path).unwrap();
        let wrong = open(&path, &pw("not the password")).err().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(wrong.code, "backup_wrong_password");
        assert!(!raw.windows(6).any(|w| w == b"secret") && !raw.windows(9).any(|w| w == b"nextcloud"), "nothing in plain text");
        assert!(raw.starts_with(b"KONAK-BACKUP\nage-encryption.org/v1\n-> scrypt "));
    }

    #[test]
    fn a_wrong_password_is_refused_at_the_age_header() {
        // Only the magic line, the age header and the payload nonce are left: a wrong password is
        // told from the scrypt stanza alone, without any payload, and the right one meets the
        // missing payload.
        let dir = temp("header");
        let path = dir.join("b.konakbackup");
        write_sample(&path, "the backup password", &manifest(1), b"data");
        let raw = std::fs::read(&path).unwrap();
        let end = raw.windows(4).position(|w| w == b"\n---").unwrap();
        let header_end = end + raw[end + 1..].iter().position(|&b| b == b'\n').unwrap() + 2;
        std::fs::write(&path, &raw[..header_end + 16]).unwrap();
        let wrong = open(&path, &pw("not the password")).err().unwrap().code;
        let right = open(&path, &pw("the backup password")).err().unwrap().code;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(wrong, "backup_wrong_password");
        assert_eq!(right, "backup_damaged");
    }

    #[test]
    fn a_changed_byte_or_a_cut_is_detected() {
        let dir = temp("tamper");
        let path = dir.join("b.konakbackup");
        let data: Vec<u8> = (0..200_000u32).flat_map(|i| i.to_le_bytes()).collect();
        write_sample(&path, "the backup password", &manifest(1), &data);
        let good = std::fs::read(&path).unwrap();
        let check = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            verify(&path, &pw("the backup password")).err().map(|e| e.code)
        };
        let mut flipped = good.clone();
        let mid = good.len() / 2;
        flipped[mid] ^= 0x01;
        let mut last = good.clone();
        *last.last_mut().unwrap() ^= 0x80;
        let results = [check(&good), check(&flipped), check(&last), check(&good[..good.len() - 100]), check(&good[..good.len() / 3])];
        let mut not_konak = good.clone();
        not_konak[0] = b'X';
        let wrong_magic = check(&not_konak);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(results[0], None);
        for r in &results[1..] {
            assert_eq!(*r, Some("backup_damaged"));
        }
        assert_eq!(wrong_magic, Some("backup_not_konak"));
    }

    #[test]
    fn a_checksum_mismatch_is_detected() {
        // A writer bug (or a file put together from two backups): the age layer is intact, but the
        // list does not match the data.
        let dir = temp("sums");
        let path = dir.join("b.konakbackup");
        let file = std::fs::File::create(&path).unwrap();
        let mut w = Writer::new(file, &pw("the backup password"), &manifest(1), TEST_LOG_N).unwrap();
        w.add_bytes("konak/state.json", b"{}", 0o600, 1).unwrap();
        w.sums[1].sha256 = "00".repeat(32);
        w.finish(1).unwrap();
        let r = verify(&path, &pw("the backup password")).err().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(r.code, "backup_damaged");
        assert!(r.detail.contains("konak/state.json"), "{}", r.detail);
    }

    #[test]
    fn a_newer_format_is_refused() {
        let dir = temp("newer");
        let path = dir.join("b.konakbackup");
        let m = Manifest { format: FORMAT + 1, ..manifest(1) };
        write_sample(&path, "the backup password", &m, b"x");
        let r = open(&path, &pw("the backup password")).err().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(r.code, "backup_newer_format");
    }

    /// A file whose tar part after the manifest is built by `f` by hand (`f` gets the manifest's
    /// checksum entry), closed without `finish`.
    fn write_raw(path: &Path, f: &dyn Fn(&mut tar::Builder<Inner<std::fs::File>>, EntrySum)) {
        let file = std::fs::File::create(path).unwrap();
        let mut w = Writer::new(file, &pw("the backup password"), &manifest(1), TEST_LOG_N).unwrap();
        let manifest_sum = w.sums.remove(0);
        f(&mut w.tar, manifest_sum);
        let counting = w.tar.into_inner().unwrap();
        counting.inner.finish().unwrap().finish().unwrap();
    }

    fn append_checksums(b: &mut tar::Builder<Inner<std::fs::File>>, entries: Vec<EntrySum>) {
        let body = serde_json::to_vec(&Checksums { entries, skipped: vec![] }).unwrap();
        b.append_data(&mut header(body.len() as u64, 0o600, 1), CHECKSUMS, body.as_slice()).unwrap();
    }

    fn empty_sum(path: &str) -> EntrySum {
        EntrySum { path: path.into(), size: 0, sha256: hex(&Sha256::digest(b"")) }
    }

    #[test]
    fn structural_surprises_are_refused() {
        let dir = temp("structure");
        let path = dir.join("b.konakbackup");
        let check = |f: &dyn Fn(&mut tar::Builder<Inner<std::fs::File>>, EntrySum)| {
            write_raw(&path, f);
            verify(&path, &pw("the backup password")).err().map(|e| (e.code, e.detail))
        };
        // Listed in the checksums like any entry, so only the type check refuses them.
        let link = check(&|b, m| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            b.append_link(&mut h, "photos/link.jpg", "/etc/passwd").unwrap();
            append_checksums(b, vec![m, empty_sum("photos/link.jpg")]);
        });
        let folder = check(&|b, m| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Directory);
            h.set_size(0);
            b.append_data(&mut h, "photos/2026", io::empty()).unwrap();
            append_checksums(b, vec![m, empty_sum("photos/2026")]);
        });
        let after = check(&|b, m| {
            append_checksums(b, vec![m]);
            b.append_data(&mut header(0, 0o600, 1), "photos/late.jpg", io::empty()).unwrap();
        });
        let none = check(&|b, _| {
            b.append_data(&mut header(0, 0o600, 1), "photos/a.jpg", io::empty()).unwrap();
        });
        let good = check(&|b, m| append_checksums(b, vec![m]));
        let _ = std::fs::remove_dir_all(&dir);
        let detail = |r: &Option<(&str, String)>, want: &str| matches!(r, Some(("backup_damaged", d)) if d.contains(want));
        assert!(detail(&link, "not a regular file"), "{link:?}");
        assert!(detail(&folder, "not a regular file"), "{folder:?}");
        assert!(detail(&after, "entries after checksums.json"), "{after:?}");
        assert!(detail(&none, "no checksums.json"), "{none:?}");
        assert_eq!(good, None, "the hand-built file itself is fine");
    }

    #[test]
    fn a_work_factor_above_the_cap_is_refused_before_scrypt_runs() {
        const { assert!(SCRYPT_LOG_N <= MAX_LOG_N, "new files must open in this build") };
        let dir = temp("workfactor");
        let path = dir.join("b.konakbackup");
        write_sample(&path, "the backup password", &manifest(1), b"x");
        // The stanza is `-> scrypt <salt> <log_n>`; claim one more than the cap (the header MAC then
        // no longer matches, but the work factor is checked first).
        let raw = std::fs::read(&path).unwrap();
        let text_end = raw.windows(4).position(|w| w == b"\n---").unwrap();
        let head = String::from_utf8(raw[..text_end].to_vec()).unwrap();
        let edited = head.replace(&format!(" {TEST_LOG_N}\n"), &format!(" {}\n", MAX_LOG_N + 1));
        assert_ne!(edited, head);
        let mut bytes = edited.into_bytes();
        bytes.extend_from_slice(&raw[text_end..]);
        std::fs::write(&path, bytes).unwrap();
        let t = std::time::Instant::now();
        let r = open(&path, &pw("the backup password")).err().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(r.code, "backup_damaged", "{}", r.detail);
        assert!(t.elapsed() < std::time::Duration::from_secs(2), "no scrypt run at 2^{}", MAX_LOG_N + 1);
    }

    /// A format-1 manifest (Photos and Media as `photos_bytes` / `media_bytes`) reads as libraries.
    #[test]
    fn a_format_1_manifest_lists_its_folders_as_libraries() {
        let v1 = r#"{"format":1,"konak_version":"0.1.0","install_id":null,"created_unix":7,"apps":[],"photos_bytes":5,"media_bytes":null,"konak_files":["state.json"]}"#;
        let m: Manifest = serde_json::from_str(v1).unwrap();
        assert_eq!((m.format, m.libraries, m.content), (1, BTreeMap::from([("photos".to_string(), 5)]), BTreeMap::new()));
        let both: Manifest = serde_json::from_str(&v1.replace(r#""media_bytes":null"#, r#""media_bytes":9"#)).unwrap();
        assert_eq!(both.libraries, BTreeMap::from([("media".to_string(), 9), ("photos".to_string(), 5)]));
    }

    #[test]
    fn entry_paths_are_strict() {
        assert_eq!(parse_entry("apps/immich/folder/000012"), Some(Entry::AppFolder { app: "immich".into(), index: 12 }));
        assert_eq!(parse_entry("apps/nextcloud/volumes/nextcloud/000000"), Some(Entry::AppVolume { app: "nextcloud".into(), volume: "nextcloud".into(), index: 0 }));
        assert_eq!(parse_entry("media/Films/a b.mkv"), Some(Entry::Library { library: "media".into(), rel: "Films/a b.mkv".into() }));
        assert_eq!(parse_entry("content/nextcloud/NC_FILES/admin/a b.txt"), Some(Entry::Content { app: "nextcloud".into(), var: "NC_FILES".into(), rel: "admin/a b.txt".into() }));
        for bad in ["", "x", "apps/Immich/folder/000000", "apps/immich/folder/12", "apps/immich/other/000000", "photos/../x", "photos//x", "photos/a\\b", "photos/C:x", "media/", "konak/./ca", "apps/a/volumes/.x/000000", "other/x", "content/nextcloud/NC_FILES", "content/nextcloud/NC_FILES/", "content/Next/NC_FILES/a", "content/nextcloud/nc_files/a", "content/nextcloud/NC_FILES/../a", "music/a.mp3"] {
            assert_eq!(parse_entry(bad), None, "{bad}");
        }
        let file = std::fs::File::create(std::env::temp_dir().join(format!("konak-format-paths-{}", std::process::id()))).unwrap();
        let mut w = Writer::new(file, &pw("the backup password"), &manifest(1), TEST_LOG_N).unwrap();
        assert!(w.add_bytes("photos/../evil", b"x", 0o600, 1).is_err());
        assert!(w.add_bytes("checksums.json", b"x", 0o600, 1).is_err());
        let _ = std::fs::remove_file(std::env::temp_dir().join(format!("konak-format-paths-{}", std::process::id())));
    }
}
