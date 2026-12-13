//! Forge's local certificate authority (PLAN-v5 §11 "local HTTPS names"): made once per Forge data folder by `rcgen`
//! (ECDSA P-256, ring), it signs a certificate per name on demand (`issue`). Nothing outside this computer trusts it
//! until the person does (a person action: Settings > Local domains shows the file and the command per OS; the
//! Trust button runs the per-user command on Windows / macOS only when clicked).
//!
//! Files in `<data>/local-ca/`: `forge-local-ca.crt` (the certificate, PEM: public, what the person trusts) and
//! `forge-local-ca.key` (the private key, sealed with the vault key and owner-only).
//!
//! The CA carries name constraints: it can only vouch for `localhost` and its subdomains, `.local` names (mDNS), the
//! names under a custom suffix, and private / loopback / Tailscale addresses. A copied key can't impersonate a real
//! website even where the CA is trusted.

use rcgen::{BasicConstraints, CertificateParams, CidrSubnet, DistinguishedName, DnType, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose, NameConstraints, SanType, SerialNumber};
use serde_json::{Value, json};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

pub const DIR: &str = "local-ca";
pub const CERT_FILE: &str = "forge-local-ca.crt";
pub const KEY_FILE: &str = "forge-local-ca.key";
/// Binds the sealed key to its place (opened under another label it fails).
const AAD: &[u8] = b"forge local ca key";

/// The CA, loaded: its certificate and what signs new ones.
pub struct Ca {
    /// The certificate (DER), what a trust store takes.
    #[cfg_attr(not(test), allow(dead_code))]
    pub cert_der: Vec<u8>,
    /// `<data>/local-ca/forge-local-ca.crt`.
    pub path: PathBuf,
    /// SHA-256 of the certificate (`AB:CD:...`), what iOS / Android / certmgr show to compare.
    pub fingerprint: String,
    issuer: Issuer<'static, KeyPair>,
}

impl std::fmt::Debug for Ca {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ca").field("path", &self.path).field("fingerprint", &self.fingerprint).finish()
    }
}

pub fn dir(data: &Path) -> PathBuf {
    data.join(DIR)
}

/// `AB:CD:..` over SHA-256 of `der`.
pub fn fingerprint(der: &[u8]) -> String {
    crate::hash::sha256(der).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

fn when(secs_from_now: i64) -> time::OffsetDateTime {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    time::OffsetDateTime::from_unix_timestamp(now + secs_from_now).unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
}

const DAY: i64 = 24 * 3600;

/// The CA's own parameters. `extra`: a custom names' suffix not under `localhost` (allowed by the constraints too).
fn ca_params(cn: &str, extra: &[String]) -> CertificateParams {
    let mut p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    dn.push(DnType::OrganizationName, "Forge (this computer only)");
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    p.not_before = when(-DAY);
    p.not_after = when(10 * 365 * DAY);
    let mut permitted = vec![GeneralSubtree::DnsName("localhost".into()), GeneralSubtree::DnsName("local".into())];
    for s in extra {
        if s != "localhost" && !s.ends_with(".localhost") {
            permitted.push(GeneralSubtree::DnsName(s.clone()));
        }
    }
    for (a, n) in [([127, 0, 0, 0], 8), ([10, 0, 0, 0], 8), ([172, 16, 0, 0], 12), ([192, 168, 0, 0], 16), ([100, 64, 0, 0], 10)] {
        permitted.push(GeneralSubtree::IpAddress(CidrSubnet::from_v4_prefix(a, n)));
    }
    permitted.push(GeneralSubtree::IpAddress(CidrSubnet::from_v6_prefix(std::net::Ipv6Addr::LOCALHOST.octets(), 128)));
    p.name_constraints = Some(NameConstraints { permitted_subtrees: permitted, excluded_subtrees: vec![] });
    p
}

impl Ca {
    /// Loads the CA of `data`, making it on first use. `extra`: a names' suffix outside `localhost` (only used when
    /// the CA is made). A certificate whose key can't be opened (vault key changed) is an error, never replaced in
    /// silence: a new CA has to be trusted again.
    pub fn load_or_create(data: &Path, sealer: &crate::vault::Sealer, extra: &[String]) -> Result<Ca, String> {
        let d = dir(data);
        let (cp, kp) = (d.join(CERT_FILE), d.join(KEY_FILE));
        if cp.exists() || kp.exists() {
            let pem = std::fs::read_to_string(&cp).map_err(|x| format!("{}: {x}", cp.display()))?;
            let sealed = std::fs::read_to_string(&kp).map_err(|x| format!("{}: {x}", kp.display()))?;
            crate::vault::tighten_key_file(&kp);
            let plain = sealer.open_bytes(sealed.trim(), AAD).ok_or_else(|| format!("{} can't be opened (Forge's vault key changed). Delete the folder {} to make a new local CA, then trust it again.", kp.display(), d.display()))?;
            let v: Value = serde_json::from_slice(&plain).map_err(|_| format!("{} is damaged", kp.display()))?;
            let key = KeyPair::from_pem(v["key"].as_str().unwrap_or("")).map_err(|x| format!("{}: {x}", kp.display()))?;
            let cn = v["cn"].as_str().unwrap_or("Forge local CA").to_string();
            let der = pem_der(&pem).ok_or_else(|| format!("{} is not a PEM certificate", cp.display()))?;
            return Ok(Ca { fingerprint: fingerprint(&der), cert_der: der, path: cp, issuer: Issuer::new(ca_params(&cn, &[]), key) });
        }
        std::fs::create_dir_all(&d).map_err(|x| format!("{}: {x}", d.display()))?;
        let key = KeyPair::generate().map_err(|x| x.to_string())?;
        let cn = format!("Forge local CA {}", crate::vault::hex(&crate::vault::random_bytes::<3>()));
        let params = ca_params(&cn, extra);
        let cert = params.self_signed(&key).map_err(|x| x.to_string())?;
        let sealed = sealer.seal_bytes(json!({"cn": cn, "key": key.serialize_pem()}).to_string().as_bytes(), AAD);
        crate::vault::write_private(&kp, sealed.as_bytes())?;
        let pem = cert.pem();
        std::fs::write(&cp, &pem).map_err(|x| format!("{}: {x}", cp.display()))?;
        let der = cert.der().to_vec();
        Ok(Ca { fingerprint: fingerprint(&der), cert_der: der, path: cp, issuer: Issuer::new(params, key) })
    }

    /// A server certificate for `names` (DNS names) and `ips`, valid 397 days (Apple's limit for a TLS certificate),
    /// with a fresh key. DER: (certificate, PKCS#8 key).
    pub fn issue(&self, names: &[String], ips: &[IpAddr]) -> Result<(Vec<u8>, Vec<u8>), String> {
        let mut p = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, names.first().cloned().or_else(|| ips.first().map(|i| i.to_string())).unwrap_or_else(|| "localhost".into()));
        p.distinguished_name = dn;
        for n in names {
            p.subject_alt_names.push(SanType::DnsName(n.clone().try_into().map_err(|_| format!("`{n}` is not a name"))?));
        }
        for i in ips {
            p.subject_alt_names.push(SanType::IpAddress(*i));
        }
        p.is_ca = IsCa::ExplicitNoCa;
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        p.use_authority_key_identifier_extension = true;
        p.serial_number = Some(SerialNumber::from_slice(&crate::vault::random_bytes::<16>()));
        p.not_before = when(-DAY);
        p.not_after = when(397 * DAY);
        let key = KeyPair::generate().map_err(|x| x.to_string())?;
        let cert = p.signed_by(&key, &self.issuer).map_err(|x| x.to_string())?;
        Ok((cert.der().to_vec(), key.serialize_der()))
    }
}

/// Each engine's CA, loaded once (by its data folder).
static SHARED: std::sync::Mutex<Vec<(PathBuf, std::sync::Arc<Ca>)>> = std::sync::Mutex::new(vec![]);

/// This engine's CA (made on first use; a custom names' suffix outside `localhost` goes into its constraints).
pub fn shared(e: &crate::engine::Engine) -> Result<std::sync::Arc<Ca>, String> {
    let mut g = SHARED.lock().unwrap_or_else(|x| x.into_inner());
    if let Some((_, c)) = g.iter().find(|(d, _)| d == &e.data) {
        return Ok(c.clone());
    }
    let suffix = super::config::read(&super::config::global_path(e, super::NAME)).ok().flatten().and_then(|d| d.front.get("suffix").and_then(|v| v.as_str()).map(String::from));
    let c = std::sync::Arc::new(Ca::load_or_create(&e.data, e.vault.sealer(), &suffix.into_iter().collect::<Vec<_>>())?);
    g.push((e.data.clone(), c.clone()));
    Ok(c)
}

/// The CA file as Windows sees it (WSL), asked of `wslpath` once.
pub fn windows_path_cached(path: &str) -> Option<String> {
    static W: std::sync::Mutex<Vec<(String, Option<String>)>> = std::sync::Mutex::new(vec![]);
    let mut g = W.lock().unwrap_or_else(|x| x.into_inner());
    if let Some((_, w)) = g.iter().find(|(p, _)| p == path) {
        return w.clone();
    }
    let w = crate::platform::windows_path(path);
    g.push((path.to_string(), w.clone()));
    w
}

/// The DER bytes of the first certificate in a PEM text.
pub fn pem_der(pem: &str) -> Option<Vec<u8>> {
    let b = pem.split("-----BEGIN CERTIFICATE-----").nth(1)?.split("-----END CERTIFICATE-----").next()?;
    let s: String = b.chars().filter(|c| !c.is_whitespace()).collect();
    unb64(&s)
}

fn unb64(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let s = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &c in s {
        acc = (acc << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

// trusting it ---------------------------------------------------------------------------------------------------------

/// Where the window's Trust button can run the per-user command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Windows,
    /// Forge in WSL: the browser runs on Windows, so the CA goes into Windows' store (certutil.exe through WSL).
    Wsl,
    Mac,
    Linux,
}

pub fn this_os() -> Os {
    if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::Mac
    } else if crate::platform::in_wsl() {
        Os::Wsl
    } else {
        Os::Linux
    }
}

/// The per-user command that trusts the CA file `path` (as the OS that runs it spells it): Windows' current-user
/// Root store (Windows asks the person to confirm), macOS's login keychain (macOS asks for the password). Linux has
/// none without root: None (the window shows the commands to run).
pub fn trust_argv(os: Os, path: &str, home: &str) -> Option<(String, Vec<String>)> {
    match os {
        Os::Windows => Some(("certutil".into(), vec!["-user".into(), "-addstore".into(), "Root".into(), path.into()])),
        Os::Wsl => Some(("certutil.exe".into(), vec!["-user".into(), "-addstore".into(), "Root".into(), path.into()])),
        Os::Mac => Some(("security".into(), vec!["add-trusted-cert".into(), "-r".into(), "trustRoot".into(), "-k".into(), format!("{home}/Library/Keychains/login.keychain-db"), path.into()])),
        Os::Linux => None,
    }
}

fn quote(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-:\\~".contains(c)) { s.to_string() } else { format!("\"{s}\"") }
}

/// Every OS's way to trust the CA, for the window: `[{os, steps: [..], command?}]`. `path`: the file here;
/// `windows_path`: the same file as Windows sees it (WSL).
pub fn instructions(path: &str, windows_path: Option<&str>) -> Value {
    let wp = windows_path.unwrap_or(path);
    json!([
        {"os": "Windows", "command": format!("certutil -user -addstore Root {}", quote(wp)),
         "steps": ["Run the command in PowerShell or Command Prompt (no administrator needed), then answer Yes when Windows asks.", "Chrome, Edge and Firefox (with its default enterprise roots setting) trust it after a restart of the browser."]},
        {"os": "macOS", "command": format!("security add-trusted-cert -r trustRoot -k ~/Library/Keychains/login.keychain-db {}", quote(path)),
         "steps": ["Run the command in Terminal and enter your password when macOS asks.", "Safari and Chrome trust it at once; Firefox: Settings > Privacy & Security > Certificates > View Certificates > Authorities > Import."]},
        {"os": "Linux", "command": format!("sudo cp {} /usr/local/share/ca-certificates/forge-local-ca.crt && sudo update-ca-certificates", quote(path)),
         "steps": ["Debian / Ubuntu: the command above. Fedora / Arch: sudo trust anchor <file>.", format!("Chrome and Firefox keep their own store (NSS): certutil -d sql:$HOME/.pki/nssdb -A -t C,, -n \"Forge local CA\" -i {} (package libnss3-tools), and in Firefox import it under Settings > Certificates.", quote(path))]},
    ])
}

/// Runs the per-user trust command for this OS. Only ever from the person's click (the route is the person's at
/// this computer's window). `Ok`: what the command said.
pub fn run_trust(path: &Path) -> Result<String, String> {
    let os = this_os();
    let p = match os {
        Os::Wsl => crate::platform::windows_path(&path.to_string_lossy()).ok_or("Couldn't find the CA file's Windows path (wslpath).")?,
        _ => path.to_string_lossy().into_owned(),
    };
    let home = crate::platform::home().to_string_lossy().into_owned();
    let Some((prog, args)) = trust_argv(os, &p, &home) else {
        return Err("On Linux trusting a certificate needs root: run the commands shown in Settings > Local domains.".into());
    };
    let mut c = std::process::Command::new(&prog);
    c.args(&args);
    match crate::supervisor::run_capture(&mut c, std::time::Duration::from_secs(180)) {
        Ok((0, out)) => Ok(out.trim().to_string()),
        Ok((code, out)) => Err(format!("{prog} stopped with {code}: {}", out.trim().lines().last().unwrap_or(""))),
        Err(x) => Err(format!("{prog}: {x}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ca_is_made_once_sealed_and_signs_names() {
        let tmp = std::env::temp_dir().join(format!("forge-ca-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&tmp).unwrap();
        let sealer = crate::vault::Sealer::load(&tmp).unwrap();
        let a = Ca::load_or_create(&tmp, &sealer, &["dev.test".into()]).unwrap();
        let b = Ca::load_or_create(&tmp, &sealer, &[]).unwrap();
        assert_eq!(a.cert_der, b.cert_der, "made once");
        assert_eq!(a.fingerprint.len(), 32 * 3 - 1);
        let key = std::fs::read_to_string(tmp.join(DIR).join(KEY_FILE)).unwrap();
        assert!(key.starts_with("v1:") && !key.contains("PRIVATE KEY"), "sealed");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(tmp.join(DIR).join(KEY_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(pem_der(&std::fs::read_to_string(&a.path).unwrap()).unwrap(), a.cert_der);
        // A leaf from the reloaded CA chains to the stored certificate (rustls' own verifier, as a browser would).
        let (leaf, _key) = b.issue(&["web.shop.localhost".into()], &["127.0.0.1".parse().unwrap()]).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(rustls::pki_types::CertificateDer::from(a.cert_der.clone())).unwrap();
        let v = rustls::client::WebPkiServerVerifier::builder_with_provider(std::sync::Arc::new(roots), std::sync::Arc::new(rustls::crypto::ring::default_provider())).build().unwrap();
        use rustls::client::danger::ServerCertVerifier;
        let now = rustls::pki_types::UnixTime::now();
        let leaf = rustls::pki_types::CertificateDer::from(leaf);
        assert!(v.verify_server_cert(&leaf, &[], &rustls::pki_types::ServerName::try_from("web.shop.localhost").unwrap(), &[], now).is_ok());
        assert!(v.verify_server_cert(&leaf, &[], &rustls::pki_types::ServerName::try_from("api.shop.localhost").unwrap(), &[], now).is_err());
        // The name constraints: a certificate for a real website is refused even though the CA signed it.
        let (bad, _) = b.issue(&["example.com".into()], &[]).unwrap();
        assert!(v.verify_server_cert(&rustls::pki_types::CertificateDer::from(bad), &[], &rustls::pki_types::ServerName::try_from("example.com").unwrap(), &[], now).is_err());
        // Another vault key: an error, never a new CA in silence.
        let other = tmp.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let s2 = crate::vault::Sealer::load(&other).unwrap();
        assert!(Ca::load_or_create(&tmp, &s2, &[]).unwrap_err().contains("can't be opened"));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn trust_commands_are_per_user() {
        let (p, a) = trust_argv(Os::Windows, r"C:\f.crt", "").unwrap();
        assert_eq!((p.as_str(), a.join(" ").as_str()), ("certutil", r"-user -addstore Root C:\f.crt"));
        assert_eq!(trust_argv(Os::Wsl, "x", "").unwrap().0, "certutil.exe");
        let (p, a) = trust_argv(Os::Mac, "/d/f.crt", "/Users/me").unwrap();
        assert_eq!(p, "security");
        assert!(a.contains(&"/Users/me/Library/Keychains/login.keychain-db".to_string()) && !a.iter().any(|x| x == "-d"), "the login keychain, not the admin domain: {a:?}");
        assert_eq!(trust_argv(Os::Linux, "x", ""), None);
        let i = instructions("/home/me/.forge/local-ca/forge-local-ca.crt", Some(r"\\wsl.localhost\U\f.crt"));
        assert_eq!(i[0]["command"], r#"certutil -user -addstore Root \\wsl.localhost\U\f.crt"#);
        assert!(i[2]["command"].as_str().unwrap().contains("update-ca-certificates"));
    }
}
