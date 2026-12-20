//! Konak's local certificate authority, for apps served over HTTPS (manifest `https: true`).
//! The root is generated here and handed to Caddy (`pki { ca local { root ... } } }`), which keeps
//! its own short-lived intermediate under it and issues leaves for `tls internal` sites.
//! The root carries an X.509 name constraint that permits only DNS names under `.local` and excludes
//! every IP address, so a leaked key cannot impersonate other sites on devices that trust it.

use crate::paths::Paths;
use crate::shell::{self, tail};
use rcgen::{BasicConstraints, CertificateParams, CidrSubnet, DnType, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa, KeyPair, KeyUsagePurpose, NameConstraints, SerialNumber};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use time::{Duration, OffsetDateTime};

pub struct Root {
    pub cert_pem: String,
    pub key_pem: String,
}

pub fn generate_root(common_name: &str) -> Result<Root, String> {
    let key = KeyPair::generate().map_err(|e| e.to_string())?;
    let mut p = root_params(common_name);
    // A serial derived from the new key: unique per root.
    let mut serial = Sha256::digest(key.serialize_der())[..16].to_vec();
    serial[0] = (serial[0] & 0x7f) | 0x40; // positive, and no leading zero byte to strip in DER
    p.serial_number = Some(SerialNumber::from_slice(&serial));
    let cert = p.self_signed(&key).map_err(|e| e.to_string())?;
    Ok(Root { cert_pem: cert.pem(), key_pem: key.serialize_pem() })
}

/// What every Konak root carries (`check_restored_root` accepts exactly this).
fn root_params(common_name: &str) -> CertificateParams {
    let mut p = CertificateParams::default();
    p.distinguished_name.push(DnType::CommonName, common_name);
    p.distinguished_name.push(DnType::OrganizationName, "Konak");
    // Path length 1: Caddy's intermediate sits under the root, leaves under the intermediate, and
    // nothing below that. serverAuth only: the root cannot vouch for code signing, mail and so on.
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    p.name_constraints = Some(NameConstraints {
        permitted_subtrees: vec![GeneralSubtree::DnsName("local".into())],
        excluded_subtrees: vec![
            GeneralSubtree::IpAddress(CidrSubnet::from_v4_prefix([0; 4], 0)),
            GeneralSubtree::IpAddress(CidrSubnet::from_v6_prefix([0; 16], 0)),
        ],
    });
    let now = OffsetDateTime::now_utc();
    p.not_before = now - Duration::days(1);
    p.not_after = now + Duration::days(3650);
    p
}

/// Current user's SID, for ACLs that do not depend on how the account name is spelled.
fn user_sid() -> Result<String, String> {
    let out = shell::run("whoami.exe", &["/user", "/fo", "csv", "/nh"]);
    out.text.trim().rsplit(',').next().map(|s| s.trim_matches('"').to_string()).filter(|s| s.starts_with("S-1-")).ok_or(format!("cannot read user SID: {}", out.text))
}

/// Removes inherited access and grants full control to the current user only.
fn restrict_to_user(path: &Path, dir: bool) -> Result<(), String> {
    let grant = format!("*{}:{}F", user_sid()?, if dir { "(OI)(CI)" } else { "" });
    let out = shell::run("icacls.exe", &[&path.to_string_lossy(), "/inheritance:r", "/grant:r", &grant]);
    if !out.ok {
        return Err(format!("icacls failed: {}", tail(&out.text, 2)));
    }
    Ok(())
}

/// Creates Caddy's storage folder, which holds the intermediate CA key Caddy derives from the root,
/// with the same current-user-only ACL as the root's folder.
pub fn prepare_caddy_storage(paths: &Paths) -> Result<(), String> {
    let dir = paths.caddy_storage();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    restrict_to_user(&dir, true)
}

/// Serializes `ensure` between the callers in this process (the supervisor and UI commands), so two
/// of them never generate two roots and leave a key next to the other one's certificate.
static ENSURE_LOCK: Mutex<()> = Mutex::new(());

/// Creates the root on first use. The key is written only after its folder is locked down. Both
/// files are written under temporary names and renamed into place, the certificate last: a root
/// counts as present only when both files exist, so an interrupted run is simply redone.
pub fn ensure(paths: &Paths) -> Result<(), String> {
    let _guard = ENSURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if paths.ca_cert().exists() && paths.ca_key().exists() {
        return Ok(());
    }
    let dir = paths.ca_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    restrict_to_user(&dir, true)?;
    // A certificate whose key is gone: kept aside, so the next "trust" and the uninstall take it
    // out of the trusted roots too (`untrust_retired`); the new root would overwrite it.
    if paths.ca_cert().exists() {
        let aside = dir.join(format!("{RETIRED_PREFIX}{}.crt", crate::installer::now()));
        std::fs::rename(paths.ca_cert(), &aside).map_err(|e| e.to_string())?;
        crate::log(paths, &format!("ca: the root's key is missing; its certificate is kept as {} and a new root is made", aside.display()));
    }
    let host = std::env::var("COMPUTERNAME").unwrap_or_default();
    let root = generate_root(format!("Konak Local CA {host}").trim())?;
    let (key_tmp, cert_tmp) = (dir.join("root.key.tmp"), dir.join("root.crt.tmp"));
    std::fs::write(&key_tmp, &root.key_pem).map_err(|e| e.to_string())?;
    restrict_to_user(&key_tmp, false)?;
    std::fs::write(&cert_tmp, &root.cert_pem).map_err(|e| e.to_string())?;
    std::fs::rename(&key_tmp, paths.ca_key()).map_err(|e| e.to_string())?;
    std::fs::rename(&cert_tmp, paths.ca_cert()).map_err(|e| e.to_string())?;
    crate::log(paths, "ca: root created");
    Ok(())
}

fn cert_der(cert: &Path) -> Result<Vec<u8>, String> {
    pem_der(&std::fs::read_to_string(cert).map_err(|e| format!("no root certificate: {e}"))?)
}

fn pem_der(pem: &str) -> Result<Vec<u8>, String> {
    let b64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| e.to_string())
}

/// SHA-256 of a DER certificate as colon-separated upper-case hex.
fn fingerprint_of(der: &[u8]) -> String {
    Sha256::digest(der).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

/// The DER of a file that holds exactly one PEM certificate block and nothing else (whitespace
/// around it aside).
fn single_pem_der(pem: &str) -> Result<Vec<u8>, String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let body = pem.trim().strip_prefix(BEGIN).and_then(|r| r.strip_suffix(END)).ok_or("not one PEM certificate block")?;
    if body.contains("-----") {
        return Err("more than one PEM block".into());
    }
    let b64: String = body.split_whitespace().collect();
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| format!("bad base64: {e}"))
}

/// A root a restore may install: the PEM files as Konak writes them again, and its fingerprint.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckedRoot {
    pub cert_pem: String,
    pub key_pem: String,
    pub fingerprint: String,
}

/// The fingerprint of a backup's root certificate, when the file is one PEM certificate block
/// (whether or not it passes `check_restored_root`).
pub fn restored_fingerprint(cert_pem: &str) -> Option<String> {
    single_pem_der(cert_pem).ok().map(|d| fingerprint_of(&d))
}

/// The longest life `check_restored_root` accepts, in days: `root_params`' 3651 and one of slack.
const ROOT_DAYS_MAX: i64 = 3652;

/// Accepts a root brought back by a restore only if it is exactly the kind `generate_root` makes:
/// one PEM block and nothing else; the subject `CN=Konak ..., O=Konak`; a life of at most
/// `ROOT_DAYS_MAX` days; a self-signed CA (subject = issuer, valid signature) with
/// pathLenConstraint 1; KeyUsage exactly keyCertSign, cRLSign and digitalSignature; EKU exactly
/// serverAuth; name constraints exactly "permit DNS `local`, exclude every IPv4 and IPv6 address";
/// basic and name constraints marked critical (as rcgen writes them, RFC 5280);
/// no other extensions but the key identifiers; its SubjectPublicKeyInfo byte-equal to the key's;
/// and valid now. The returned PEM is re-encoded from the parsed DER and the key is re-serialized,
/// so the archive's bytes are never written as they came.
pub fn check_restored_root(cert_pem: &str, key_pem: &str) -> Result<CheckedRoot, String> {
    use rcgen::PublicKeyData;
    use x509_parser::extensions::{GeneralName, ParsedExtension};
    use x509_parser::prelude::{FromDer, X509Certificate};
    let der = single_pem_der(cert_pem)?;
    let (rest, cert) = X509Certificate::from_der(&der).map_err(|e| format!("not an X.509 certificate: {e}"))?;
    if !rest.is_empty() {
        return Err("bytes after the certificate".into());
    }
    let key = KeyPair::from_pem(key_pem).map_err(|e| format!("not a private key: {e}"))?;
    if cert.public_key().raw != key.subject_public_key_info().as_slice() {
        return Err("the certificate is not for this key".into());
    }
    if cert.subject().as_raw() != cert.issuer().as_raw() || cert.verify_signature(None).is_err() {
        return Err("not self-signed".into());
    }
    if !cert.validity().is_valid() {
        return Err("expired or not yet valid".into());
    }
    // `root_params` gives a root 3651 days (one before it was made, 3650 after); a day of slack.
    if cert.validity().not_after.timestamp() - cert.validity().not_before.timestamp() > ROOT_DAYS_MAX * 86_400 {
        return Err("valid for longer than a Konak root".into());
    }
    // `root_params`' subject: one common name `Konak ...`, then the organization `Konak`.
    {
        use x509_parser::oid_registry::{OID_X509_COMMON_NAME, OID_X509_ORGANIZATION_NAME};
        let parts: Vec<_> = cert.subject().iter_rdn().map(|r| r.iter().map(|a| (a.attr_type().clone(), a.as_str().ok())).collect::<Vec<_>>()).collect();
        let konak = matches!(&parts[..], [cn, o]
            if matches!(&cn[..], [(t, Some(n))] if *t == OID_X509_COMMON_NAME && n.starts_with("Konak "))
            && matches!(&o[..], [(t, Some("Konak"))] if *t == OID_X509_ORGANIZATION_NAME));
        if !konak {
            return Err("the subject is not a Konak root's".into());
        }
    }
    let (mut bc, mut ku, mut eku, mut nc) = (false, false, false, false);
    for ext in cert.extensions() {
        match ext.parsed_extension() {
            ParsedExtension::BasicConstraints(b) if ext.critical && b.ca && b.path_len_constraint == Some(1) && !bc => bc = true,
            // digitalSignature (bit 0), keyCertSign (bit 5), cRLSign (bit 6).
            ParsedExtension::KeyUsage(k) if k.flags == 0b110_0001 && !ku => ku = true,
            ParsedExtension::ExtendedKeyUsage(e)
                if e.server_auth && !e.any && !e.client_auth && !e.code_signing && !e.email_protection && !e.time_stamping && !e.ocsp_signing && e.other.is_empty() && !eku =>
            {
                eku = true
            }
            ParsedExtension::NameConstraints(n) if ext.critical && !nc => {
                let permitted: Vec<&GeneralName> = n.permitted_subtrees.iter().flatten().map(|s| &s.base).collect();
                let excluded: Vec<&GeneralName> = n.excluded_subtrees.iter().flatten().map(|s| &s.base).collect();
                let ok = matches!(permitted[..], [GeneralName::DNSName("local")])
                    && matches!(excluded[..], [GeneralName::IPAddress(v4), GeneralName::IPAddress(v6)] if *v4 == [0u8; 8] && *v6 == [0u8; 32]);
                if !ok {
                    return Err("name constraints are not Konak's".into());
                }
                nc = true;
            }
            ParsedExtension::SubjectKeyIdentifier(_) | ParsedExtension::AuthorityKeyIdentifier(_) => {}
            other => return Err(format!("unexpected extension: {other:?}")),
        }
    }
    if !(bc && ku && eku && nc) {
        return Err("not a Konak root (constraints missing)".into());
    }
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&der);
    let lines: Vec<&str> = b64.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap_or_default()).collect();
    // CRLF, as rcgen (the `pem` crate) writes the roots Konak makes.
    let cert_pem = format!("-----BEGIN CERTIFICATE-----\r\n{}\r\n-----END CERTIFICATE-----\r\n", lines.join("\r\n"));
    Ok(CheckedRoot { cert_pem, key_pem: key.serialize_pem(), fingerprint: fingerprint_of(&der) })
}

/// Installs a root brought back by a restore (checked by `check_restored_root`), the way `ensure`
/// writes a new one (folder and key locked down to the current user, the certificate renamed into
/// place last). Caddy's intermediate and the leaves it issued under the old root are deleted, so it
/// derives new ones from this root at its next start.
pub fn install_root(paths: &Paths, root: &CheckedRoot) -> Result<(), String> {
    let _guard = ENSURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = paths.ca_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    restrict_to_user(&dir, true)?;
    let (key_tmp, cert_tmp) = (dir.join("root.key.tmp"), dir.join("root.crt.tmp"));
    std::fs::write(&key_tmp, &root.key_pem).map_err(|e| e.to_string())?;
    restrict_to_user(&key_tmp, false)?;
    std::fs::write(&cert_tmp, &root.cert_pem).map_err(|e| e.to_string())?;
    std::fs::rename(&key_tmp, paths.ca_key()).map_err(|e| e.to_string())?;
    std::fs::rename(&cert_tmp, paths.ca_cert()).map_err(|e| e.to_string())?;
    let storage = paths.caddy_storage();
    for p in [storage.join("pki").join("authorities").join("local"), storage.join("certificates").join("local")] {
        if let Err(e) = std::fs::remove_dir_all(&p) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("cannot clear {}: {e}", p.display()));
            }
        }
    }
    crate::log(paths, "ca: root restored from a backup");
    Ok(())
}

/// SHA-256 fingerprint as colon-separated upper-case hex, the form phones and browsers display.
pub fn fingerprint(paths: &Paths) -> Result<String, String> {
    Ok(fingerprint_of(&cert_der(&paths.ca_cert())?))
}

/// SHA-1 of a DER certificate as lower-case hex: the thumbprint Windows files the certificate under.
fn thumbprint_of(der: &[u8]) -> Result<String, String> {
    use windows_sys::Win32::Security::Cryptography::{CryptHashCertificate, CALG_SHA1};
    let (mut hash, mut len) = ([0u8; 20], 20u32);
    let size = u32::try_from(der.len()).map_err(|_| "certificate too large")?;
    // SAFETY: input and output buffers with their lengths; no provider handle (the default one).
    let ok = unsafe { CryptHashCertificate(0, CALG_SHA1, 0, der.as_ptr(), size, hash.as_mut_ptr(), &mut len) };
    if ok == 0 || len != 20 {
        return Err(format!("cannot hash the certificate: {}", std::io::Error::last_os_error()));
    }
    Ok(hash.iter().map(|b| format!("{b:02x}")).collect())
}

/// Adds the root to the current user's trusted roots (no admin). Windows shows a confirmation dialog.
pub fn trust_on_this_pc(paths: &Paths) -> Result<(), String> {
    let out = shell::run("certutil.exe", &["-user", "-addstore", "Root", &paths.ca_cert().to_string_lossy()]);
    if !out.ok {
        return Err(format!("certutil -addstore failed: {}", tail(&out.text, 3)));
    }
    Ok(())
}

/// Removes the root from the current user's trusted roots (uninstall). Windows may ask to confirm.
pub fn untrust_on_this_pc(paths: &Paths) -> Result<(), String> {
    untrust_cert(&paths.ca_cert())
}

/// The CertId `certutil -delstore` gets for `cert`: its SHA-1 thumbprint, which names exactly one
/// certificate. A serial would not: certutil also reads a token such as `01` as a store index or a
/// name, and a root brought back by a restore may carry any serial.
fn store_id(cert: &Path) -> Result<String, String> {
    thumbprint_of(&cert_der(cert)?)
}

fn untrust_cert(cert: &Path) -> Result<(), String> {
    let out = shell::run("certutil.exe", &["-user", "-delstore", "Root", &store_id(cert)?]);
    if !out.ok {
        return Err(format!("certutil -delstore failed: {}", tail(&out.text, 3)));
    }
    Ok(())
}

/// Whether the root in the Konak home is in the current user's Root store (reading shows no dialog).
fn trusted_here(paths: &Paths) -> Result<bool, String> {
    cert_trusted(&paths.ca_cert())
}

fn cert_trusted(cert: &Path) -> Result<bool, String> {
    let cert = shell::ps_quote(&cert.to_string_lossy());
    let script = format!("$c = [Security.Cryptography.X509Certificates.X509Certificate2]::new({cert}); Test-Path ('Cert:\\CurrentUser\\Root\\' + $c.Thumbprint)");
    let out = shell::run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", &script]);
    match out.text.trim() {
        "True" => Ok(true),
        "False" => Ok(false),
        _ => Err(format!("cannot read the certificate store: {}", tail(&out.text, 2))),
    }
}

/// Before a restored root replaces the current one: the current root leaves this user's trusted
/// roots if it is there, since the uninstall only knows the root in the Konak home. An error when
/// it stays trusted (the user declined Windows' confirmation): the root is then not replaced.
pub fn untrust_if_trusted(paths: &Paths) -> Result<String, String> {
    if !paths.ca_cert().is_file() {
        return Ok("no root certificate yet".into());
    }
    if !trusted_here(paths)? {
        return Ok("the current root is not trusted on this PC".into());
    }
    untrust_on_this_pc(paths)?;
    if trusted_here(paths)? {
        return Err("the current root is still trusted on this PC (removal declined?)".into());
    }
    Ok(UNTRUSTED.into())
}

/// The name start of a root certificate whose key was lost (`ensure`).
const RETIRED_PREFIX: &str = "root-retired-";

/// The certificates of earlier roots whose key was lost, oldest first.
fn retired_roots(paths: &Paths) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(paths.ca_dir())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(RETIRED_PREFIX) && n.ends_with(".crt")))
        .collect();
    out.sort();
    out
}

/// Takes earlier roots whose key was lost out of this user's trusted roots (Windows asks to
/// confirm each), and forgets each one that is no longer trusted. An error names those that stay.
pub fn untrust_retired(paths: &Paths) -> Result<String, String> {
    let (mut removed, mut stayed) = (0, vec![]);
    for cert in retired_roots(paths) {
        let r = cert_trusted(&cert).and_then(|t| {
            if t {
                untrust_cert(&cert)?;
                if cert_trusted(&cert)? {
                    return Err("still trusted (removal declined?)".into());
                }
                removed += 1;
            }
            Ok(())
        });
        match r {
            Ok(()) => {
                let _ = std::fs::remove_file(&cert);
            }
            Err(e) => stayed.push(format!("{}: {e}", cert.display())),
        }
    }
    if stayed.is_empty() {
        Ok(format!("{removed} earlier root(s) removed from the trusted roots"))
    } else {
        Err(stayed.join("; "))
    }
}

/// `untrust_if_trusted`'s answer when it removed the root (the caller may have to trust it again).
pub const UNTRUSTED: &str = "the current root was removed from this PC's trusted roots";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_is_a_constrained_ca() {
        let root = generate_root("Konak Test CA").unwrap();
        assert!(root.cert_pem.starts_with("-----BEGIN CERTIFICATE-----"));
        assert!(root.key_pem.contains("PRIVATE KEY"));
        let b64: String = root.cert_pem.lines().filter(|l| !l.starts_with("-----")).collect();
        use base64::Engine;
        let der = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
        // nameConstraints OID 2.5.29.30 and the permitted dNSName "local" ([2] IA5String).
        assert!(der.windows(5).any(|w| w == [0x06, 0x03, 0x55, 0x1d, 0x1e]));
        assert!(der.windows(7).any(|w| w == [0x82, 0x05, b'l', b'o', b'c', b'a', b'l']));
        // basicConstraints cA TRUE with pathLenConstraint 1, and EKU 2.5.29.37 with only serverAuth.
        assert!(der.windows(8).any(|w| w == [0x30, 0x06, 0x01, 0x01, 0xff, 0x02, 0x01, 0x01]));
        assert!(der.windows(5).any(|w| w == [0x06, 0x03, 0x55, 0x1d, 0x25]));
        let kp = [0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03]; // id-kp arc, 1.3.6.1.5.5.7.3
        let purposes: Vec<u8> = der.windows(10).filter(|w| w[..9] == kp).map(|w| w[9]).collect();
        assert_eq!(purposes, [1], "serverAuth and nothing else");
        use x509_parser::prelude::{FromDer, X509Certificate};
        let (_, cert) = X509Certificate::from_der(&der).unwrap();
        assert_eq!(cert.raw_serial().len(), 16);
        // RFC 5280: name constraints critical (basic constraints too), so a client that does not
        // know an extension cannot take the root as unconstrained.
        let critical = |oid: &str| cert.extensions().iter().find(|e| e.oid.to_id_string() == oid).map(|e| e.critical);
        assert_eq!((critical("2.5.29.19"), critical("2.5.29.30")), (Some(true), Some(true)));
    }

    /// A restored root whose basic or name constraints are not marked critical is refused; the same
    /// extensions marked critical pass.
    #[test]
    fn a_restored_root_needs_critical_constraints() {
        use x509_parser::prelude::{FromDer, X509Certificate};
        let key = KeyPair::generate().unwrap();
        let key_pem = key.serialize_pem();
        let der = pem_der(&root_params("Konak Test CA").self_signed(&key).unwrap().pem()).unwrap();
        let (_, cert) = X509Certificate::from_der(&der).unwrap();
        let value = |oid: &str| cert.extensions().iter().find(|e| e.oid.to_id_string() == oid).unwrap().value.to_vec();
        let (bc, nc) = (value("2.5.29.19"), value("2.5.29.30"));
        let make = |oid: &[u64], content: &[u8], critical: bool| {
            let mut p = root_params("Konak Test CA");
            if oid == [2, 5, 29, 19] {
                p.is_ca = IsCa::NoCa;
            } else {
                p.name_constraints = None;
            }
            let mut ext = rcgen::CustomExtension::from_oid_content(oid, content.to_vec());
            ext.set_criticality(critical);
            p.custom_extensions.push(ext);
            p.self_signed(&key).unwrap().pem()
        };
        for (what, oid, content) in [("basic constraints", &[2u64, 5, 29, 19][..], &bc), ("name constraints", &[2, 5, 29, 30][..], &nc)] {
            assert!(check_restored_root(&make(oid, content, true), &key_pem).is_ok(), "{what} marked critical");
            assert!(check_restored_root(&make(oid, content, false), &key_pem).is_err(), "{what} not marked critical must be refused");
        }
    }

    #[test]
    fn only_a_konak_root_passes_the_restore_check() {
        let root = generate_root("Konak Test CA").unwrap();
        let ok = check_restored_root(&root.cert_pem, &root.key_pem).unwrap();
        // Re-encoded from the DER: the same text for a root Konak wrote.
        assert_eq!(ok.cert_pem.trim(), root.cert_pem.trim());
        assert_eq!(Some(ok.fingerprint.clone()), restored_fingerprint(&root.cert_pem));
        assert_eq!(ok.fingerprint.len(), 32 * 3 - 1);
        assert!(KeyPair::from_pem(&ok.key_pem).is_ok());
        // Surrounding whitespace is fine; anything else in the file is not.
        assert!(check_restored_root(&format!("\n{}\n\n", root.cert_pem), &root.key_pem).is_ok());
        // Item 45.11 (C11): what is written is re-encoded from the DER, never the archive's text.
        let respelled = check_restored_root(&format!("\n{}\n", root.cert_pem.replace("\r\n", "\n")), &root.key_pem).unwrap();
        assert_eq!(respelled.cert_pem, root.cert_pem);

        let other = generate_root("Konak Other CA").unwrap();
        let refused = |cert: &str, key: &str| check_restored_root(cert, key).unwrap_err();
        assert!(refused(&format!("{}{}", root.cert_pem, other.cert_pem), &root.key_pem).contains("more than one"));
        assert!(refused(&format!("{}junk", root.cert_pem), &root.key_pem).contains("PEM"));
        assert!(refused(&format!("junk\n{}", root.cert_pem), &root.key_pem).contains("PEM"));
        assert!(refused(&root.cert_pem, &other.key_pem).contains("not for this key"));
        assert!(refused(&root.cert_pem, "not a key").contains("private key"));

        // Certificates that differ from Konak's profile in one point each, all for the same key.
        let key = KeyPair::generate().unwrap();
        let make = |f: &dyn Fn(&mut CertificateParams)| {
            let mut p = root_params("Konak Test CA");
            f(&mut p);
            p.self_signed(&key).unwrap().pem()
        };
        let key_pem = key.serialize_pem();
        assert!(check_restored_root(&make(&|_| {}), &key_pem).is_ok());
        type Change<'a> = &'a dyn Fn(&mut CertificateParams);
        let cases: [(&str, Change); 18] = [
            ("no name constraints", &|p| p.name_constraints = None),
            ("another permitted name", &|p| p.name_constraints.as_mut().unwrap().permitted_subtrees = vec![GeneralSubtree::DnsName("com".into())]),
            ("IPs allowed", &|p| p.name_constraints.as_mut().unwrap().excluded_subtrees.clear()),
            ("unlimited path", &|p| p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained)),
            ("not a CA", &|p| p.is_ca = IsCa::NoCa),
            ("any EKU", &|p| p.extended_key_usages.push(ExtendedKeyUsagePurpose::Any)),
            ("more key usage", &|p| p.key_usages.push(KeyUsagePurpose::KeyEncipherment)),
            ("expired", &|p| {
                p.not_before = OffsetDateTime::now_utc() - Duration::days(30);
                p.not_after = OffsetDateTime::now_utc() - Duration::days(1);
            }),
            // Item 44.7: a longer life than Konak gives its roots, and a subject Konak never writes.
            ("valid for 20 years", &|p| p.not_after = OffsetDateTime::now_utc() + Duration::days(7300)),
            ("another organization", &|p| p.distinguished_name.push(DnType::OrganizationName, "Example Bank")),
            ("an extra name part", &|p| p.distinguished_name.push(DnType::OrganizationalUnitName, "IT")),
            ("not a Konak name", &|p| p.distinguished_name.push(DnType::CommonName, "Example Bank Root")),
            // Item 45.11: C3b, C3c, C5b, C5c, C7, C1b.
            ("client auth EKU", &|p| p.extended_key_usages.push(ExtendedKeyUsagePurpose::ClientAuth)),
            ("code signing EKU", &|p| p.extended_key_usages.push(ExtendedKeyUsagePurpose::CodeSigning)),
            ("another EKU", &|p| p.extended_key_usages.push(ExtendedKeyUsagePurpose::Other(vec![1, 3, 6, 1, 4, 1, 311, 10, 3, 4]))),
            ("only IPv4 excluded", &|p| p.name_constraints.as_mut().unwrap().excluded_subtrees.truncate(1)),
            ("only IPv6 excluded", &|p| {
                p.name_constraints.as_mut().unwrap().excluded_subtrees.remove(0);
            }),
            ("an unknown extension", &|p| p.custom_extensions.push(rcgen::CustomExtension::from_oid_content(&[1, 3, 6, 1, 4, 1, 99999, 1], vec![0x05, 0x00]))),
        ];
        for (what, f) in cases {
            assert!(check_restored_root(&make(f), &key_pem).is_err(), "{what} must be refused");
        }
        // Subject = issuer, but signed by another key: not self-signed.
        let other_key = KeyPair::generate().unwrap();
        let params = root_params("Konak Test CA");
        let issuer = rcgen::Issuer::from_params(&params, &other_key);
        let forged = params.signed_by(&key, &issuer).unwrap().pem();
        assert!(refused(&forged, &key_pem).contains("self-signed"));
        // Item 45.11 (C9b): signed by its own key, but naming another issuer: not self-signed.
        let mut other_name = root_params("Konak Test CA");
        other_name.distinguished_name.push(DnType::OrganizationalUnitName, "Issuer");
        let named = params.signed_by(&key, &rcgen::Issuer::from_params(&other_name, &key)).unwrap().pem();
        assert!(refused(&named, &key_pem).contains("self-signed"));
        // Item 45.11 (C1b): basic constraints with pathLen 1 but cA false (critical) is not a CA.
        let mut not_ca = root_params("Konak Test CA");
        not_ca.is_ca = IsCa::NoCa;
        let mut bc = rcgen::CustomExtension::from_oid_content(&[2, 5, 29, 19], vec![0x30, 0x03, 0x02, 0x01, 0x01]);
        bc.set_criticality(true);
        not_ca.custom_extensions.push(bc);
        assert!(check_restored_root(&not_ca.self_signed(&key).unwrap().pem(), &key_pem).is_err(), "cA false");
    }

    #[test]
    fn concurrent_ensure_leaves_one_matching_root() {
        let home = std::env::temp_dir().join(format!("konak-ca-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let paths = Paths { home: home.clone(), distro: String::new(), bin: home.clone(), media: home.clone(), photos: home.clone(), data: home.clone() };
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| ensure(&paths).unwrap());
            }
        });
        let key = KeyPair::from_pem(&std::fs::read_to_string(paths.ca_key()).unwrap()).unwrap();
        let der = cert_der(&paths.ca_cert()).unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(paths.ca_dir()).unwrap().flatten().map(|e| e.file_name()).collect();
        let _ = std::fs::remove_dir_all(&home);
        // The certificate carries the public half of the key on disk.
        assert!(der.windows(key.public_key_raw().len()).any(|w| w == key.public_key_raw()));
        assert_eq!(leftovers.len(), 2, "no temp files left: {leftovers:?}");
    }

    /// Ledger 04 Tier 1 #8: a root whose key is gone is replaced, and its certificate is kept aside
    /// for `untrust_retired`, which forgets one that is not trusted here (reading needs no dialog).
    #[test]
    fn a_root_without_its_key_is_kept_aside_until_untrusted() {
        let home = std::env::temp_dir().join(format!("konak-ca-retire-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let paths = Paths { home: home.clone(), distro: String::new(), bin: home.clone(), media: home.clone(), photos: home.clone(), data: home.clone() };
        ensure(&paths).unwrap();
        let old = std::fs::read_to_string(paths.ca_cert()).unwrap();
        std::fs::remove_file(paths.ca_key()).unwrap();
        ensure(&paths).unwrap();
        let new = std::fs::read_to_string(paths.ca_cert()).unwrap();
        let retired = retired_roots(&paths);
        let kept = retired.first().and_then(|p| std::fs::read_to_string(p).ok());
        let untrusted = untrust_retired(&paths);
        let left = retired_roots(&paths);
        let _ = std::fs::remove_dir_all(&home);
        assert_ne!(old, new);
        assert_eq!(retired.len(), 1);
        assert_eq!(kept.as_deref(), Some(old.as_str()));
        assert_eq!(untrusted.as_deref(), Ok("0 earlier root(s) removed from the trusted roots"));
        assert!(left.is_empty(), "{left:?}");
    }

    /// A root leaves the store by its SHA-1 thumbprint, the exact name Windows keeps it under, never
    /// by its serial: certutil reads a short serial such as `01` (a restored root may carry any) as
    /// a store index or a name too. Checked against .NET's own thumbprint of the file.
    #[test]
    fn a_root_leaves_the_store_by_its_thumbprint() {
        let dir = std::env::temp_dir().join(format!("konak-ca-thumb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = KeyPair::generate().unwrap();
        let mut p = root_params("Konak Test CA");
        p.serial_number = Some(SerialNumber::from_slice(&[1]));
        let cert = dir.join("short-serial.crt");
        std::fs::write(&cert, p.self_signed(&key).unwrap().pem()).unwrap();
        let id = store_id(&cert);
        let script = format!("[Security.Cryptography.X509Certificates.X509Certificate2]::new({}).Thumbprint", shell::ps_quote(&cert.to_string_lossy()));
        let dotnet = shell::run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", &script]).text.trim().to_lowercase();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(dotnet.len(), 40, "{dotnet}");
        assert_eq!(id, Ok(dotnet));
    }

    /// A typographic apostrophe in the Konak home (a user `O’Brien`) does not break the read of the
    /// trust store, which `untrust_if_trusted` and the uninstall depend on.
    #[test]
    fn the_store_is_read_for_a_path_with_a_typographic_apostrophe() {
        let home = std::env::temp_dir().join(format!("konak-ca-O\u{2019}Brien-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let paths = Paths { home: home.clone(), distro: String::new(), bin: home.clone(), media: home.clone(), photos: home.clone(), data: home.clone() };
        ensure(&paths).unwrap();
        let trusted = cert_trusted(&paths.ca_cert());
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(trusted, Ok(false));
    }

    #[test]
    fn caddy_storage_is_user_only() {
        let home = std::env::temp_dir().join(format!("konak-caddy-acl-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: String::new(), bin: home.clone(), media: home.clone(), photos: home.clone(), data: home.clone() };
        prepare_caddy_storage(&paths).unwrap();
        // `icacls /save` writes SDDL, so entries are read by SID (or SDDL alias), not by localized name.
        let saved = std::env::temp_dir().join(format!("konak-caddy-acl-{}.sddl", std::process::id()));
        let out = shell::run("icacls.exe", &[&paths.caddy_storage().to_string_lossy(), "/save", &saved.to_string_lossy()]);
        let bytes = std::fs::read(&saved).unwrap_or_default();
        let _ = std::fs::remove_file(&saved);
        let sid = user_sid().unwrap();
        let _ = std::fs::remove_dir_all(&home);
        // The file is UTF-16LE with a BOM.
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        let saved = String::from_utf16_lossy(&units);
        let dacl = saved.lines().find(|l| l.starts_with("D:")).map(|l| l.trim().to_string()).unwrap_or_else(|| panic!("no DACL: {} / {saved}", out.text));
        let aces: Vec<Vec<&str>> = dacl.split('(').skip(1).map(|a| a.trim_end_matches(')').split(';').collect()).collect();
        assert!(!aces.is_empty(), "{dacl}");
        // Nothing inherited (flag ID).
        assert!(aces.iter().all(|a| !a[1].contains("ID")), "{dacl}");
        // The built-in Administrator account (RID 500) is written as the alias LA.
        let is_user = |t: &str| t == sid || (t == "LA" && sid.ends_with("-500"));
        // SYSTEM and the Administrators group always read everything anyway; an elevated process
        // whose temp parent has no inheritable entries gets both from its token's default DACL.
        let is_admin = |t: &str| matches!(t, "SY" | "BA" | "S-1-5-18" | "S-1-5-32-544");
        assert!(aces.iter().any(|a| is_user(a[5])), "the current user has no entry: {dacl}");
        assert!(aces.iter().all(|a| is_user(a[5]) || is_admin(a[5])), "{sid}: {dacl}");
    }

    /// Manual check against the real Caddy (README "Checking the local CA"): writes a root (with the
    /// ACL) and a Caddyfile on 127.0.0.1 high ports into KONAK_CA_CHECK_DIR.
    #[test]
    #[ignore]
    fn write_root_and_caddyfile_for_manual_check() {
        use crate::services::{caddyfile, CaddyFiles, Route, WebPorts};
        let home = std::path::PathBuf::from(std::env::var("KONAK_CA_CHECK_DIR").expect("set KONAK_CA_CHECK_DIR"));
        let paths = Paths { home: home.clone(), distro: String::new(), bin: home.clone(), media: home.clone(), photos: home.clone(), data: home.clone() };
        ensure(&paths).unwrap();
        println!("fingerprint {}", fingerprint(&paths).unwrap());
        println!("thumbprint {}", store_id(&paths.ca_cert()).unwrap());
        let routes = [Route { id: "test".into(), name: "test".into(), port: 17199, https: true, lan: false }];
        let (cert, key, site) = (paths.ca_cert(), paths.ca_key(), paths.site_dir());
        let files = CaddyFiles { storage: &paths.caddy_storage(), site: &site, ca: Some((&cert, &key)) };
        let c = caddyfile("127.0.0.1", &routes, &files, WebPorts { http: 18080, https: 18443 });
        // A name outside .local, which the name constraint must make clients reject.
        let c = c + "https://outside.example:18443 {\n\tbind 127.0.0.1\n\ttls internal\n\trespond \"outside\"\n}\n";
        std::fs::write(home.join("Caddyfile"), c).unwrap();
    }
}
