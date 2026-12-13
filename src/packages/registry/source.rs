//! Where the registry's index comes from (`RegistrySource`): `GitHubSource` reads a repo's published index over HTTPS
//! (ureq), `MockGitHubSource` builds the same index from the packages compiled into this Forge, as if it had been
//! downloaded from GitHub. The mock is the default while `FORGE_REGISTRY` is unset or `mock`
//! (`FORGE_REGISTRY=github` uses the real source).
//!
//! A source only fetches bytes. Trust is decided by the registry (`super::verify`): an entry's bundle must match its
//! SHA-256 and its signature must verify against the keys the registry trusts (the release keys for GitHub, the mock's
//! own key for the mock).

use super::{Entry, Index, Permissions};
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::sync::OnceLock;
use std::time::Duration;

/// The default source: Forge's own repo.
pub const DEFAULT_REPO: &str = "pyANSH/pitlane";
/// The index a repo publishes: an asset of its latest release.
pub const INDEX_ASSET: &str = "forge-packages.json";
/// No index is anywhere near this; a bundle of Phase B neither.
const MAX_INDEX: u64 = 2 * 1024 * 1024;
const MAX_BUNDLE: u64 = 64 * 1024 * 1024;

/// The URL of a repo's index (`owner/repo`).
pub fn index_url(repo: &str) -> String {
    format!("https://github.com/{repo}/releases/latest/download/{INDEX_ASSET}")
}

/// A place packages are found.
pub trait RegistrySource: Send + Sync {
    /// `owner/repo`.
    fn repo(&self) -> &str;
    /// True for the mock (the window shows a "mock registry" chip).
    fn mocked(&self) -> bool;
    /// The repo's index of packages.
    fn fetch_index(&self) -> Result<Index, String>;
    /// A package's bundle (an entry's `download_url`).
    fn download(&self, url: &str) -> Result<Vec<u8>, String>;
}

// GitHub ----------------------------------------------------------------------------------------------------------------

/// A GitHub repo's published index, over HTTPS. Never used by tests (no network in tests).
pub struct GitHubSource {
    pub repo: String,
}

impl GitHubSource {
    fn get(url: &str, max: u64) -> Result<Vec<u8>, String> {
        if !url.starts_with("https://github.com/") && !url.starts_with("https://objects.githubusercontent.com/") && !url.starts_with("https://raw.githubusercontent.com/") {
            return Err(format!("{url} is not on GitHub: Forge only downloads packages from GitHub"));
        }
        let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(30))).build().into();
        let mut r = agent.get(url).call().map_err(|x| format!("GitHub didn't answer for {url}: {x}"))?;
        r.body_mut().with_config().limit(max).read_to_vec().map_err(|x| format!("{url} couldn't be read: {x}"))
    }
}

impl RegistrySource for GitHubSource {
    fn repo(&self) -> &str {
        &self.repo
    }
    fn mocked(&self) -> bool {
        false
    }
    fn fetch_index(&self) -> Result<Index, String> {
        let bytes = Self::get(&index_url(&self.repo), MAX_INDEX)?;
        super::parse_index(&bytes)
    }
    fn download(&self, url: &str) -> Result<Vec<u8>, String> {
        Self::get(url, MAX_BUNDLE)
    }
}

// the mock ----------------------------------------------------------------------------------------------------------------

/// The packages compiled into this Forge, published as if by `pyANSH/pitlane` on GitHub: fake URLs under its releases,
/// each package's own version, bundles signed by a key made for this process (`mock_key`). Another repo added as a
/// source publishes nothing in the mock.
pub struct MockGitHubSource {
    pub repo: String,
}

/// The mock's signing key (made once per process; its public half is what the registry trusts in mock mode).
fn mock_pair() -> &'static Ed25519KeyPair {
    static K: OnceLock<Ed25519KeyPair> = OnceLock::new();
    K.get_or_init(|| {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).expect("a key");
        Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("its own key")
    })
}

/// The public key the registry trusts in mock mode.
pub fn mock_key() -> Vec<u8> {
    mock_pair().public_key().as_ref().to_vec()
}

/// The release tag the mock "publishes" under: this Forge's version.
fn tag() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

/// A mock bundle's bytes: what a downloaded bundle of a compiled-in package would be.
pub fn mock_bundle(name: &str, version: u32) -> Vec<u8> {
    format!("forge-package-bundle v1\nname: {name}\nversion: {version}\ncompiled-in: true\n").into_bytes()
}

impl MockGitHubSource {
    fn entry(&self, p: &dyn crate::packages::Package) -> Entry {
        let bundle = mock_bundle(p.name(), p.version());
        let sha = crate::update::manifest::hex(ring::digest::digest(&ring::digest::SHA256, &bundle).as_ref());
        let mut e = Entry {
            name: p.name().into(),
            title: p.title().into(),
            summary: p.summary().into(),
            version: p.version(),
            needs: p.needs().iter().map(|s| s.to_string()).collect(),
            min_forge_version: env!("CARGO_PKG_VERSION").into(),
            download_url: format!("https://github.com/{}/releases/download/{}/{}-{}.forgepkg", self.repo, tag(), p.name(), p.version()),
            sha256: sha,
            signature: String::new(),
            permissions: Permissions::of(p),
            changelog: format!("{} {}: compiled into Forge {}.", p.title(), p.version(), env!("CARGO_PKG_VERSION")),
            source: String::new(),
        };
        e.signature = crate::update::manifest::hex(mock_pair().sign(e.statement().as_bytes()).as_ref());
        e
    }
}

impl RegistrySource for MockGitHubSource {
    fn repo(&self) -> &str {
        &self.repo
    }
    fn mocked(&self) -> bool {
        true
    }
    fn fetch_index(&self) -> Result<Index, String> {
        let packages = if self.repo.eq_ignore_ascii_case(DEFAULT_REPO) { crate::packages::ALL.iter().map(|p| self.entry(*p)).collect() } else { vec![] };
        Ok(Index { format: 1, packages })
    }
    fn download(&self, url: &str) -> Result<Vec<u8>, String> {
        let prefix = format!("https://github.com/{}/releases/download/{}/", self.repo, tag());
        let file = url.strip_prefix(&prefix).and_then(|f| f.strip_suffix(".forgepkg")).ok_or_else(|| format!("the mock registry has no file at {url}"))?;
        let (name, version) = file.rsplit_once('-').ok_or_else(|| format!("the mock registry has no file at {url}"))?;
        let p = crate::packages::get(name).filter(|p| version.parse() == Ok(p.version())).ok_or_else(|| format!("the mock registry has no file at {url}"))?;
        Ok(mock_bundle(p.name(), p.version()))
    }
}
