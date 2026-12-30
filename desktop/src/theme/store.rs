//! Where themes live: a built-in set compiled into the binary, and the ones
//! the owner installed under `<config>/themes/<id>/`.
//!
//! An installed theme is its package extracted: `manifest.json` (the pack's
//! `theme.json`, byte for byte) and `assets/<file>` at the paths the manifest
//! declares. It is re-read through the same checks as a package
//! ([`parse_manifest`], [`check_image`]), so a hand-edited directory cannot
//! smuggle in anything a package could not. Installing is atomic: the new
//! directory is written beside the old one and renamed over it, so a crash
//! leaves either the previous theme or the new one, never half of either.
//!
//! An installed theme with a built-in's id (a newer download of it) shadows
//! the built-in; removing it brings the built-in back.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::color_scheme::ColorScheme;

use super::pack::{
    check_image, is_identifier, is_semver, parse_manifest, unpack, Manifest, ThemePack,
    ASSET_BYTES, MANIFEST_BYTES,
};

const MANIFEST_FILE: &str = "manifest.json";
const PUBLISHED_SHA_FILE: &str = ".published-sha256";

/// Canonical installation key for a versioned theme (`"<id>@<version>"`).
pub fn install_key(id: &str, version: &str) -> String {
    format!("{id}@{version}")
}

/// Parse an installation selector: either `"<id>@<version>"` or bare `"<id>"`.
pub fn split_install_key(selector: &str) -> Option<(&str, Option<&str>)> {
    if let Some((id, ver)) = selector.split_once('@') {
        (is_identifier(id) && is_semver(ver)).then_some((id, Some(ver)))
    } else {
        is_identifier(selector).then_some((selector, None))
    }
}

/// Comparable key for `X.Y.Z` semver strings (`1.10.0 > 1.2.0 > 1.0.0`).
pub fn semver_tuple(version: &str) -> (u64, u64, u64) {
    let mut parts = version.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

/// A pack compiled into the binary (`assets/themes/builtin/`, built by
/// `assets/themes/build-builtin.py`; all CC0-1.0).
pub struct Builtin {
    pub id: &'static str,
    pub bytes: &'static [u8],
}

macro_rules! builtin {
    ($id:literal) => {
        Builtin {
            id: $id,
            bytes: include_bytes!(concat!("../../assets/themes/builtin/", $id, ".muqun-theme")),
        }
    };
}

/// In the order the Installed tab lists them; the first is the default.
pub const BUILTIN: &[Builtin] = &[
    builtin!("cover-courier"),
    builtin!("akiba-overdrive"),
    builtin!("jade-tempest"),
    builtin!("eclipse-archivist"),
    builtin!("vanguard-drifter"),
    builtin!("scene-voyager"),
];

/// A built-in pack, unpacked once on first use.
pub fn builtin(id: &str) -> Option<Arc<ThemePack>> {
    static CACHE: OnceLock<Mutex<BTreeMap<&'static str, Arc<ThemePack>>>> = OnceLock::new();
    let entry = BUILTIN.iter().find(|b| b.id == id)?;
    let cache = CACHE.get_or_init(Default::default);
    if let Some(pack) = cache.lock().unwrap().get(entry.id) {
        return Some(pack.clone());
    }
    match unpack(entry.bytes) {
        Ok(pack) => {
            let pack = Arc::new(pack);
            cache.lock().unwrap().insert(entry.id, pack.clone());
            Some(pack)
        }
        Err(err) => {
            tracing::error!(id, "a built-in theme does not unpack: {err:#}");
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Builtin,
    Installed,
    /// Installed, with the id of a built-in it shadows.
    InstalledOverBuiltin,
}

impl Origin {
    pub fn removable(self) -> bool {
        self != Origin::Builtin
    }
}

/// Four colours of a variant, for a card without a picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Swatch {
    pub background: String,
    pub surface: String,
    pub primary: String,
    pub text: String,
}

/// What a library card shows.
#[derive(Debug, Clone, PartialEq)]
pub struct ThemeEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: Option<String>,
    pub license: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub origin: Origin,
    pub light: Swatch,
    pub dark: Swatch,
    /// The card picture, once a thumbnail exists (`service.rs`).
    pub thumbnail: Option<PathBuf>,
}

impl ThemeEntry {
    /// Distinct installation key: `"<id>"` for unshadowed built-ins,
    /// `"<id>@<version>"` for installed packages so multiple versions coexist
    /// without overwriting a user's selected version.
    pub fn install_id(&self) -> String {
        match self.origin {
            Origin::Builtin => self.id.clone(),
            Origin::Installed | Origin::InstalledOverBuiltin => {
                install_key(&self.id, &self.version)
            }
        }
    }

    pub fn from_manifest(m: &Manifest, origin: Origin) -> Self {
        let swatch = |v: &super::pack::Variant| Swatch {
            background: v.colors.background.clone(),
            surface: v.colors.surface.clone(),
            primary: v.colors.primary.clone(),
            text: v.colors.text.clone(),
        };
        Self {
            id: m.id.clone(),
            name: m.name.clone(),
            version: m.version.clone(),
            author: m.author.clone(),
            license: m.license.clone(),
            description: m.description.clone(),
            tags: m.tags.clone(),
            origin,
            light: swatch(&m.variants.light),
            dark: swatch(&m.variants.dark),
            thumbnail: None,
        }
    }
}

/// A theme ready to apply: its manifest, and its images on demand.
#[derive(Clone)]
pub enum Loaded {
    Builtin(Arc<ThemePack>),
    Installed {
        manifest: Arc<Manifest>,
        dir: PathBuf,
    },
}

impl Loaded {
    pub fn manifest(&self) -> &Manifest {
        match self {
            Loaded::Builtin(pack) => &pack.manifest,
            Loaded::Installed { manifest, .. } => manifest,
        }
    }

    /// Asset `id`'s bytes, re-checked (digest, format, size) when read from disk.
    pub fn asset(&self, id: &str) -> anyhow::Result<Option<Arc<[u8]>>> {
        match self {
            Loaded::Builtin(pack) => Ok(pack.asset(id)),
            Loaded::Installed { manifest, dir } => {
                let Some(asset) = manifest.assets.get(id) else {
                    return Ok(None);
                };
                // Validated by `parse_manifest`: `assets/<plain name>.<ext>`.
                let Some(path) = &asset.path else {
                    return Ok(None);
                };
                let bytes = read_bounded(&dir.join(path), ASSET_BYTES)?;
                check_image(path, asset.sha256.as_deref(), &bytes)?;
                Ok(Some(bytes.into()))
            }
        }
    }

    /// The Home hero image for `scheme` ([`Manifest::cover_asset`]).
    #[allow(dead_code)]
    pub fn cover(&self, scheme: ColorScheme) -> Option<Arc<[u8]>> {
        let id = self.manifest().cover_asset(scheme == ColorScheme::Dark)?;
        self.asset(id)
            .inspect_err(|err| tracing::warn!(id, "theme cover unreadable: {err:#}"))
            .ok()
            .flatten()
    }

    /// The gallery picture (`preview`), if the pack has one.
    pub fn preview(&self) -> Option<Arc<[u8]>> {
        let id = self.manifest().preview.as_deref()?;
        self.asset(id).ok().flatten()
    }
}

/// Read at most `limit` bytes; a longer file is an error, not a truncation.
pub fn read_bounded(path: &Path, limit: u64) -> anyhow::Result<Vec<u8>> {
    let file = std::fs::File::open(path)
        .map_err(|err| anyhow::anyhow!("cannot read {}: {err}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= limit,
        "{} is larger than {} MiB",
        path.display(),
        limit / (1024 * 1024)
    );
    Ok(bytes)
}

pub struct ThemeStore {
    dir: PathBuf,
}

impl ThemeStore {
    /// `dir` is `<config>/themes`. Leftovers of an interrupted install are
    /// removed.
    pub fn open(dir: PathBuf) -> Self {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(".tmp-") || name.starts_with(".old-") {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
        Self { dir }
    }

    fn versioned_dir(&self, id: &str, version: &str) -> Option<PathBuf> {
        (is_identifier(id) && is_semver(version)).then(|| self.dir.join(install_key(id, version)))
    }

    fn legacy_dir(&self, id: &str) -> Option<PathBuf> {
        is_identifier(id).then(|| self.dir.join(id))
    }

    fn read_manifest_in(
        dir: &Path,
        expected_id: &str,
        expected_ver: Option<&str>,
    ) -> anyhow::Result<Manifest> {
        let bytes = read_bounded(&dir.join(MANIFEST_FILE), MANIFEST_BYTES as u64)?;
        let manifest = parse_manifest(&bytes)?;
        anyhow::ensure!(
            manifest.id == expected_id,
            "{} holds theme {}",
            dir.display(),
            manifest.id
        );
        if let Some(ver) = expected_ver {
            anyhow::ensure!(
                manifest.version == ver,
                "{} holds version {} instead of {ver}",
                dir.display(),
                manifest.version
            );
        }
        Ok(manifest)
    }

    fn installed_dirs_for_id(&self, id: &str) -> Vec<(String, PathBuf, Manifest)> {
        if !is_identifier(id) {
            return Vec::new();
        }
        let mut found: BTreeMap<String, (PathBuf, Manifest)> = BTreeMap::new();
        if let Some(legacy) = self.legacy_dir(id) {
            if legacy.join(MANIFEST_FILE).is_file() {
                if let Ok(m) = Self::read_manifest_in(&legacy, id, None) {
                    found.insert(m.version.clone(), (legacy, m));
                }
            }
        }
        let prefix = format!("{id}@");
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let Some(ver) = name.strip_prefix(&prefix) else {
                    continue;
                };
                if !is_semver(ver) {
                    continue;
                }
                let path = entry.path();
                if !path.join(MANIFEST_FILE).is_file() {
                    continue;
                }
                if let Ok(m) = Self::read_manifest_in(&path, id, Some(ver)) {
                    // Versioned `<id>@<version>` supersedes a legacy `<id>` of the same version.
                    found.insert(m.version.clone(), (path, m));
                }
            }
        }
        let mut out: Vec<(String, PathBuf, Manifest)> = found
            .into_iter()
            .map(|(ver, (dir, m))| (ver, dir, m))
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(semver_tuple(&a.0)));
        out
    }

    pub fn is_installed(&self, selector: &str) -> bool {
        let Some((id, ver)) = split_install_key(selector) else {
            return false;
        };
        match ver {
            Some(v) => {
                self.versioned_dir(id, v)
                    .is_some_and(|d| d.join(MANIFEST_FILE).is_file())
                    || self.legacy_dir(id).is_some_and(|d| {
                        d.join(MANIFEST_FILE).is_file()
                            && Self::read_manifest_in(&d, id, Some(v)).is_ok()
                    })
            }
            None => !self.installed_dirs_for_id(id).is_empty(),
        }
    }

    /// The theme `selector` (`"<id>@<version>"` or bare `"<id>"`), installed first, else built-in.
    pub fn load(&self, selector: &str) -> anyhow::Result<Loaded> {
        let (id, ver) = split_install_key(selector)
            .ok_or_else(|| anyhow::anyhow!("not a theme id: {selector}"))?;
        if let Some(v) = ver {
            if let Some(dir) = self.versioned_dir(id, v) {
                if dir.join(MANIFEST_FILE).is_file() {
                    let manifest = Self::read_manifest_in(&dir, id, Some(v))?;
                    return Ok(Loaded::Installed {
                        manifest: Arc::new(manifest),
                        dir,
                    });
                }
            }
            if let Some(legacy) = self.legacy_dir(id) {
                if legacy.join(MANIFEST_FILE).is_file() {
                    if let Ok(manifest) = Self::read_manifest_in(&legacy, id, Some(v)) {
                        return Ok(Loaded::Installed {
                            manifest: Arc::new(manifest),
                            dir: legacy,
                        });
                    }
                }
            }
            if let Some(pack) = builtin(id).filter(|p| p.manifest.version == v) {
                return Ok(Loaded::Builtin(pack));
            }
            anyhow::bail!("theme {selector} is not installed");
        }
        if let Some(legacy) = self.legacy_dir(id) {
            if legacy.join(MANIFEST_FILE).is_file() {
                let manifest = Self::read_manifest_in(&legacy, id, None)?;
                return Ok(Loaded::Installed {
                    manifest: Arc::new(manifest),
                    dir: legacy,
                });
            }
        }
        if let Some((_, dir, manifest)) = self.installed_dirs_for_id(id).into_iter().next() {
            return Ok(Loaded::Installed {
                manifest: Arc::new(manifest),
                dir,
            });
        }
        builtin(id)
            .map(Loaded::Builtin)
            .ok_or_else(|| anyhow::anyhow!("theme {id} is not installed"))
    }

    /// Every theme: built-ins in their order, then installed ones by name and
    /// semver descending (preserving multiple versions of the same theme ID).
    /// An installed directory that no longer reads is skipped with a warning.
    pub fn list(&self) -> Vec<ThemeEntry> {
        let mut installed: BTreeMap<(String, String), Manifest> = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let dir_name = entry.file_name().to_string_lossy().to_string();
                let path = entry.path();
                if !path.join(MANIFEST_FILE).is_file() {
                    continue;
                }
                let Some((id, ver_opt)) = split_install_key(&dir_name) else {
                    continue;
                };
                match Self::read_manifest_in(&path, id, ver_opt) {
                    Ok(m) => {
                        let key = (m.id.clone(), m.version.clone());
                        if ver_opt.is_some() || !installed.contains_key(&key) {
                            installed.insert(key, m);
                        }
                    }
                    Err(err) => tracing::warn!(dir = %dir_name, "installed theme skipped: {err:#}"),
                }
            }
        }
        let mut list = Vec::new();
        for b in BUILTIN {
            if let Some(pack) = builtin(b.id) {
                // Any installed copy of a built-in's ID (e.g. a newer download
                // of `cover-courier`) shadows the built-in with its highest
                // installed version (`InstalledOverBuiltin`), while retaining
                // any additional historical installed versions in `rest`.
                let newest_for_builtin = installed
                    .keys()
                    .filter(|(id, _)| id == b.id)
                    .max_by_key(|(_, ver)| semver_tuple(ver))
                    .cloned();
                if let Some(shadow_key) = newest_for_builtin {
                    if let Some(m) = installed.remove(&shadow_key) {
                        list.push(ThemeEntry::from_manifest(&m, Origin::InstalledOverBuiltin));
                    }
                } else {
                    list.push(ThemeEntry::from_manifest(&pack.manifest, Origin::Builtin));
                }
            }
        }
        let mut rest: Vec<ThemeEntry> = installed
            .into_values()
            .map(|m| ThemeEntry::from_manifest(&m, Origin::Installed))
            .collect();
        rest.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.id.cmp(&b.id))
                .then_with(|| semver_tuple(&b.version).cmp(&semver_tuple(&a.version)))
        });
        list.extend(rest);
        list
    }

    /// Install `pack` as `<dir>/<id>@<version>`, replacing a same-version local
    /// copy atomically while preserving any other installed versions of `<id>`.
    #[cfg(test)]
    pub fn install(&self, pack: &ThemePack) -> anyhow::Result<()> {
        self.install_with_digest(pack, None, None)
    }

    /// Install `pack` keyed by `manifest.id@manifest.version`.
    /// When `<id>@<version>` was previously installed with a verified catalogue
    /// SHA-256 (`.published-sha256`), a re-install or local import with a
    /// different package SHA-256 is refused so immutable published versions
    /// cannot be silently mutated in place.
    pub fn install_with_digest(
        &self,
        pack: &ThemePack,
        package_sha256: Option<&str>,
        published_sha256: Option<&str>,
    ) -> anyhow::Result<()> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = &pack.manifest.id;
        let version = &pack.manifest.version;
        let target = self
            .versioned_dir(id, version)
            .ok_or_else(|| anyhow::anyhow!("not a valid theme id@version: {id}@{version}"))?;
        let recorded_published_sha = [Some(target.as_path()), self.legacy_dir(id).as_deref()]
            .into_iter()
            .flatten()
            .find_map(|d| {
                let same_ver = d.join(MANIFEST_FILE).is_file()
                    && Self::read_manifest_in(d, id, Some(version)).is_ok();
                if !same_ver {
                    return None;
                }
                std::fs::read_to_string(d.join(PUBLISHED_SHA_FILE))
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
        if let Some(ref existing_sha) = recorded_published_sha {
            let incoming = published_sha256.or(package_sha256);
            if let Some(incoming_sha) = incoming {
                anyhow::ensure!(
                    incoming_sha == existing_sha,
                    "version {version} of {id} is already installed from the published catalogue with a different checksum; bump version in theme.json for new changes"
                );
            }
        }
        let effective_published_sha = published_sha256.or(recorded_published_sha.as_deref());
        std::fs::create_dir_all(&self.dir)?;
        let unique = format!(
            "{id}-{version}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let tmp = self.dir.join(format!(".tmp-{unique}"));
        let result = (|| -> anyhow::Result<()> {
            std::fs::create_dir_all(tmp.join("assets"))?;
            write_synced(&tmp.join(MANIFEST_FILE), &pack.manifest_json)?;
            if let Some(sha) = effective_published_sha {
                write_synced(&tmp.join(PUBLISHED_SHA_FILE), sha.as_bytes())?;
            }
            for (asset_id, asset) in &pack.manifest.assets {
                let (Some(path), Some(bytes)) = (&asset.path, pack.assets.get(asset_id)) else {
                    anyhow::bail!("asset {asset_id} has no bytes");
                };
                write_synced(&tmp.join(path), bytes)?;
            }
            if target.exists() {
                let old = self.dir.join(format!(".old-{unique}"));
                std::fs::rename(&target, &old)?;
                if let Err(err) = std::fs::rename(&tmp, &target) {
                    let _ = std::fs::rename(&old, &target);
                    return Err(err.into());
                }
                let _ = std::fs::remove_dir_all(&old);
            } else {
                std::fs::rename(&tmp, &target)?;
            }
            // Migrate a legacy unversioned `<dir>/<id>` only if it held this exact
            // same version; older versions in `<dir>/<id>` stay untouched.
            if let Some(legacy) = self.legacy_dir(id) {
                if legacy != target
                    && legacy.join(MANIFEST_FILE).is_file()
                    && Self::read_manifest_in(&legacy, id, Some(version)).is_ok()
                {
                    let _ = std::fs::remove_dir_all(&legacy);
                }
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&tmp);
        }
        result.map_err(|err| anyhow::anyhow!("could not install {id}@{version}: {err:#}"))
    }

    /// Remove an installed theme version (`"<id>@<version>"` or bare `"<id>"`).
    /// A built-in (not shadowed) cannot be.
    pub fn remove(&self, selector: &str) -> anyhow::Result<()> {
        let Some((id, ver)) = split_install_key(selector) else {
            anyhow::bail!("not a theme id: {selector}");
        };
        let target = match ver {
            Some(v) => {
                let vdir = self.versioned_dir(id, v);
                if let Some(d) = vdir.filter(|d| d.join(MANIFEST_FILE).is_file()) {
                    d
                } else if let Some(legacy) = self.legacy_dir(id).filter(|d| {
                    d.join(MANIFEST_FILE).is_file()
                        && Self::read_manifest_in(d, id, Some(v)).is_ok()
                }) {
                    legacy
                } else {
                    anyhow::bail!("{selector} is built in and cannot be removed");
                }
            }
            None => {
                if let Some(legacy) = self
                    .legacy_dir(id)
                    .filter(|d| d.join(MANIFEST_FILE).is_file())
                {
                    legacy
                } else if let Some((_, dir, _)) = self.installed_dirs_for_id(id).into_iter().next()
                {
                    dir
                } else {
                    anyhow::bail!("{id} is built in and cannot be removed");
                }
            }
        };
        let safe_tag = selector.replace('@', "-");
        let old = self
            .dir
            .join(format!(".old-{safe_tag}-{}-rm", std::process::id()));
        std::fs::rename(&target, &old)?;
        std::fs::remove_dir_all(&old)?;
        Ok(())
    }
}

fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::pack::tests::valid_package;

    pub(crate) fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "muqun-desktop-themes-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn every_builtin_unpacks_and_the_set_stays_small() {
        let total: usize = BUILTIN.iter().map(|b| b.bytes.len()).sum();
        assert!(total < 6 * 1024 * 1024, "{total} bytes embedded");
        for b in BUILTIN {
            let pack = builtin(b.id).unwrap_or_else(|| panic!("{}", b.id));
            assert_eq!(pack.manifest.id, b.id);
            assert_eq!(pack.manifest.license.as_deref(), Some("CC0-1.0"));
            assert!(pack.manifest.preview.is_some());
            for dark in [false, true] {
                let cover = pack.manifest.cover_asset(dark).unwrap();
                assert!(pack.asset(cover).is_some(), "{} {cover}", b.id);
            }
        }
    }

    #[test]
    fn install_list_load_and_remove() {
        let dir = scratch("install");
        let store = ThemeStore::open(dir.clone());
        let pack = unpack(&valid_package("demo-one")).unwrap();
        store.install(&pack).unwrap();
        assert!(store.is_installed("demo-one"));
        let list = store.list();
        assert_eq!(list.len(), BUILTIN.len() + 1);
        let entry = list.iter().find(|e| e.id == "demo-one").unwrap();
        assert_eq!(entry.origin, Origin::Installed);

        let loaded = store.load("demo-one").unwrap();
        assert_eq!(loaded.manifest().id, "demo-one");
        assert!(loaded.preview().is_some());

        // Reinstall of the same id@version replaces in place and leaves nothing beside it.
        let expected_dir = format!("demo-one@{}", pack.manifest.version);
        store.install(&pack).unwrap();
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, [expected_dir]);

        store.remove("demo-one").unwrap();
        assert!(!store.is_installed("demo-one"));
        assert!(store.load("demo-one").is_err());
        assert!(store.remove("cover-courier").is_err(), "built in");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_installed_copy_shadows_its_builtin_until_removed() {
        let dir = scratch("shadow");
        let store = ThemeStore::open(dir.clone());
        let pack = unpack(&valid_package("cover-courier")).unwrap();
        store.install(&pack).unwrap();
        let list = store.list();
        assert_eq!(list.len(), BUILTIN.len());
        assert_eq!(list[0].origin, Origin::InstalledOverBuiltin);
        assert!(matches!(
            store.load("cover-courier").unwrap(),
            Loaded::Installed { .. }
        ));
        store.remove("cover-courier").unwrap();
        assert!(matches!(
            store.load("cover-courier").unwrap(),
            Loaded::Builtin(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tampered_installed_asset_is_refused_on_read() {
        let dir = scratch("tamper");
        let store = ThemeStore::open(dir.clone());
        use sha2::Digest as _;
        let png = crate::theme::pack::tests::png();
        let sha = hex::encode(sha2::Sha256::digest(&png));
        let manifest = crate::theme::pack::tests::manifest_with_preview("demo-two", Some(&sha));
        let bytes = crate::theme::pack::tests::zip(
            &[("theme.json", &manifest), ("assets/preview.png", &png)],
            false,
        );
        let unpacked = unpack(&bytes).unwrap();
        let ver_dir = format!("demo-two@{}", unpacked.manifest.version);
        store.install(&unpacked).unwrap();
        std::fs::write(
            dir.join(format!("{ver_dir}/assets/preview.png")),
            b"swapped",
        )
        .unwrap();
        let loaded = store.load("demo-two").unwrap();
        assert!(loaded.asset("preview").is_err());
        assert!(loaded.preview().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interrupted_installs_are_cleaned_up_and_odd_directories_ignored() {
        let dir = scratch("leftovers");
        std::fs::create_dir_all(dir.join(".tmp-demo-1-0/assets")).unwrap();
        std::fs::create_dir_all(dir.join("Not An Id")).unwrap();
        std::fs::create_dir_all(dir.join("empty-dir")).unwrap();
        let store = ThemeStore::open(dir.clone());
        assert!(!dir.join(".tmp-demo-1-0").exists());
        assert_eq!(store.list().len(), BUILTIN.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multiple_versions_coexist_and_published_checksums_remain_immutable() {
        use sha2::Digest as _;
        let dir = scratch("multiver");
        let store = ThemeStore::open(dir.clone());

        let make_ver_pkg = |id: &str, ver: &str, desc: &str| -> (Vec<u8>, String) {
            let png = crate::theme::pack::tests::png();
            let mut m: serde_json::Value =
                serde_json::from_slice(&crate::theme::pack::tests::manifest_with_preview(id, None))
                    .unwrap();
            m["version"] = serde_json::json!(ver);
            m["description"] = serde_json::json!(desc);
            let m_bytes = serde_json::to_vec(&m).unwrap();
            let pkg = crate::theme::pack::tests::zip(
                &[("theme.json", &m_bytes), ("assets/preview.png", &png)],
                false,
            );
            let sha = hex::encode(sha2::Sha256::digest(&pkg));
            (pkg, sha)
        };

        // 1. Install v1.0.0 as a verified published release, then import v1.1.0 locally:
        // both remain installed, selectable by `id@version`, and v1.0.0 is never overwritten!
        let (pkg_100, sha_100) = make_ver_pkg("neon-relay", "1.0.0", "First release");
        store
            .install_with_digest(&unpack(&pkg_100).unwrap(), Some(&sha_100), Some(&sha_100))
            .unwrap();

        let (pkg_110_a, sha_110_a) = make_ver_pkg("neon-relay", "1.1.0", "Draft A");
        store
            .install_with_digest(&unpack(&pkg_110_a).unwrap(), Some(&sha_110_a), None)
            .unwrap();

        let entries: Vec<_> = store
            .list()
            .into_iter()
            .filter(|e| e.id == "neon-relay")
            .collect();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].install_id(), "neon-relay@1.1.0");
        assert_eq!(entries[1].install_id(), "neon-relay@1.0.0");

        let v100 = store.load("neon-relay@1.0.0").unwrap();
        assert_eq!(
            v100.manifest().description.as_deref(),
            Some("First release")
        );

        // 2. Local author re-importing unverified v1.1.0 with updated description replaces v1.1.0 in place.
        let (pkg_110_b, sha_110_b) = make_ver_pkg("neon-relay", "1.1.0", "Draft B");
        store
            .install_with_digest(&unpack(&pkg_110_b).unwrap(), Some(&sha_110_b), None)
            .unwrap();
        assert_eq!(
            store
                .load("neon-relay@1.1.0")
                .unwrap()
                .manifest()
                .description
                .as_deref(),
            Some("Draft B")
        );

        // 3. Attempting to overwrite immutable published v1.0.0 with altered bytes is refused!
        let (pkg_100_mutated, sha_100_mutated) =
            make_ver_pkg("neon-relay", "1.0.0", "Tampered 1.0.0");
        let err = store
            .install_with_digest(
                &unpack(&pkg_100_mutated).unwrap(),
                Some(&sha_100_mutated),
                None,
            )
            .expect_err("published version must refuse conflicting checksum");
        assert!(format!("{err:#}").contains("different checksum"), "{err:#}");
        assert_eq!(
            store
                .load("neon-relay@1.0.0")
                .unwrap()
                .manifest()
                .description
                .as_deref(),
            Some("First release")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
