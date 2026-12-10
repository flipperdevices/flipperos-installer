//! Update bundles: one artifact set that pins a U-Boot build and a rootfs build
//! together, described by a `manifest.json` with a digest for every file.
//!
//! Published bundles are listed by the update indexer's `directory.json`: every
//! channel (`release`, `release-candidate`, `nightly`, `dev`), every version in
//! it, and the URL of every file. The installer takes from it only where each
//! build directory is, and leaves everything else to that build's manifest.
//! Inside a build directory:
//! ```text
//! u-boot/<board>/u-boot-rockchip.bin
//! boot-menu/<board>/bootmenu-falcon.itb        UFS targets only
//! recovery/<board>/recovery-falcon.itb         UFS targets only
//! profile-packs/<Profile>_<build>_stock[_inc]_pack.zst
//! profile-packs/home_<build>_pack.zst
//! mcu/<target>/flipperone-mcu-firmware.uf2     the MCU's firmware build target
//! <name>-<version>-<channel>-<n>.tar.zst        the same tree as one archive
//! ```
//!
//! Browsing costs one request in all: the index is fetched once per Refresh and
//! fills every channel. Nothing here parses a build number out of a directory
//! name — the name is the label, and the real build metadata comes from the
//! manifest once a bundle is selected.
//!
//! A bundle resolves to exactly one [`UbootBuild`] and one fully-loaded
//! [`SnapshotBuild`], so the install pipeline consumes it the same way it
//! consumes a hand-picked pair.

use serde::Deserialize;

use crate::core::model::{
    BuildDetails, BuildMeta, BundleLocation, BundleRef, ImageFile, PackFile, ProfilePack,
    SelectedBundle, SnapshotBuild, Source, SourceStamp, UbootBuild,
};
use crate::core::{archive, catalog, fetch, mcu, model};

pub type Result<T> = std::result::Result<T, String>;

/// The flashable bootloader inside a bundle's per-board U-Boot directory.
const UBOOT_IMAGE: &str = "u-boot-rockchip.bin";
/// Directory inside a bundle that holds the per-board boot menu images.
const BOOT_MENU_DIR: &str = "boot-menu";
/// The Falcon-mode boot menu FIT inside a bundle's per-board boot-menu directory.
const BOOT_MENU_IMAGE: &str = "bootmenu-falcon.itb";
/// Directory inside a bundle that holds the per-board recovery images.
const RECOVERY_DIR: &str = "recovery";
/// The Falcon-mode recovery FIT inside a bundle's per-board recovery directory.
const RECOVERY_IMAGE: &str = "recovery-falcon.itb";
/// Directory inside a bundle that holds the per-target MCU firmware images.
const MCU_DIR: &str = "mcu";
/// Directory inside a bundle that holds the profile packs and the `/home` seed.
const PACKS_DIR: &str = "profile-packs";
/// Channel of builds from per-developer topic branches, which is never picked
/// automatically.
pub const DEV_CHANNEL: &str = "dev";
/// A bundle's manifest, at the root of its build directory.
const MANIFEST: &str = "manifest.json";
/// The index's file type for a bundle's own `*.tar.zst`, which also sits at the
/// root of the build directory.
const ARCHIVE_TYPE: &str = "bundle-archive";
/// Top-level directories of a bucket copied onto removable media: the R2
/// bucket's, and the retired GCS bucket's, which cards prepared earlier carry.
const MIRROR_ROOTS: [&str; 2] = ["flipper-one", "bundles"];

// --- listing ---------------------------------------------------------------

/// The update indexer's `directory.json`: every published version of every
/// channel, with the URL of each of its files.
///
/// Only what locating a build directory needs is read. Every key defaults, so
/// the indexer can add to the format without breaking the installer.
#[derive(Debug, Default, Deserialize)]
pub struct Index {
    #[serde(default)]
    channels: Vec<IndexChannel>,
}

#[derive(Debug, Default, Deserialize)]
struct IndexChannel {
    #[serde(default)]
    id: String,
    #[serde(default)]
    versions: Vec<IndexVersion>,
}

#[derive(Debug, Default, Deserialize)]
struct IndexVersion {
    /// When the version was published, in Unix seconds.
    #[serde(default)]
    timestamp: i64,
    #[serde(default)]
    files: Vec<IndexFile>,
}

#[derive(Debug, Default, Deserialize)]
struct IndexFile {
    #[serde(default)]
    url: String,
    #[serde(default, rename = "type")]
    kind: String,
}

impl IndexVersion {
    /// URL of this version's build directory, with a trailing slash.
    ///
    /// That is where its manifest is, when the index lists one. Until it does,
    /// it is where the bundle's archive is, which the bundle keeps at its root
    /// next to the manifest.
    fn root(&self) -> Option<String> {
        let manifest = self
            .files
            .iter()
            .filter(|f| f.url.ends_with(&format!("/{MANIFEST}")))
            .min_by_key(|f| f.url.len());
        let file = manifest.or_else(|| self.files.iter().find(|f| f.kind == ARCHIVE_TYPE))?;
        if !fetch::is_url(&file.url) {
            return None;
        }
        let (dir, _) = file.url.rsplit_once('/')?;
        Some(format!("{dir}/"))
    }
}

impl Index {
    /// The channel ids, in index order.
    pub fn channels(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for c in &self.channels {
            if !c.id.is_empty() && !out.contains(&c.id) {
                out.push(c.id.clone());
            }
        }
        out
    }

    fn versions<'a>(&'a self, channel: &'a str) -> impl Iterator<Item = &'a IndexVersion> {
        self.channels
            .iter()
            .filter(move |c| c.id == channel)
            .flat_map(|c| &c.versions)
    }

    /// The builds in a channel, newest first.
    ///
    /// Ordering is by publish time, not directory name: a directory name starts
    /// with the version, and a dated nightly-style version sorts above a newer
    /// `0.1.0` one by name. A version whose build directory cannot be told is
    /// left out, and counted by [`Self::unplaced`].
    pub fn builds(&self, channel: &str) -> Vec<BundleRef> {
        let mut versions: Vec<&IndexVersion> = self.versions(channel).collect();
        versions.sort_by_key(|v| std::cmp::Reverse(v.timestamp));
        let mut out: Vec<BundleRef> = Vec::new();
        for root in versions.iter().filter_map(|v| v.root()) {
            let r = remote_ref(channel, &root);
            if !out.iter().any(|o| o.id == r.id) {
                out.push(r);
            }
        }
        out
    }

    /// How many versions of a channel list neither a manifest nor an archive to
    /// find their build directory by.
    pub fn unplaced(&self, channel: &str) -> usize {
        self.versions(channel)
            .filter(|v| v.root().is_none())
            .count()
    }
}

/// Fetch the bundle index.
pub fn index(url: &str) -> Result<Index> {
    fetch::json(url)
}

/// A reference to the build directory at `root`, a URL ending in a slash.
fn remote_ref(channel: &str, root: &str) -> BundleRef {
    let dir = root
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(root)
        .to_string();
    BundleRef {
        id: format!("{channel}/{dir}"),
        channel: channel.to_string(),
        dir,
        location: BundleLocation::Remote {
            base: root.to_string(),
        },
        source: Source::Server,
        archive: None,
    }
}

// --- manifest --------------------------------------------------------------

/// A bundle's `manifest.json`.
#[derive(Debug, Default, Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub schema: u32,
    #[serde(default)]
    pub bundle: Meta,
    #[serde(default)]
    pub sourcestamps: Vec<SourceStamp>,
    #[serde(default)]
    pub files: Vec<FileEntry>,
}

/// The manifest's `bundle` section.
#[derive(Debug, Default, Deserialize)]
pub struct Meta {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub description: String,
    /// Filename of the bundle's own archive.
    #[serde(default)]
    pub archive: String,
    /// Build that produced the bundle. Note this is nested *here* rather than at
    /// the manifest's top level, which is why [`BuildDetails`] must never be
    /// deserialized straight from a bundle manifest: all of its fields default,
    /// so it would silently yield an empty build instead of an error.
    #[serde(default)]
    pub build: BuildMeta,
}

/// One file in a bundle, with the digest of its stored (compressed) bytes.
#[derive(Debug, Deserialize)]
pub struct FileEntry {
    pub path: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime: String,
    #[serde(default)]
    pub sha256: Option<String>,
    /// Which bundle item the file came from (`u-boot`, `profile-packs`, …).
    #[serde(default)]
    pub item: String,
}

impl FileEntry {
    fn digest(&self) -> Option<String> {
        self.sha256
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    }
}

impl Manifest {
    /// The build metadata and source revisions, for the details popup. Built
    /// explicitly from the nested `bundle.build` — see [`Meta::build`].
    pub fn details(&self) -> BuildDetails {
        BuildDetails {
            build: self.bundle.build.clone(),
            sourcestamps: self.sourcestamps.clone(),
        }
    }

    /// Board ids this bundle ships a flashable U-Boot image for, sorted.
    pub fn device_types(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for f in &self.files {
            let Some(dir) = f.path.strip_suffix(&format!("/{UBOOT_IMAGE}")) else {
                continue;
            };
            let Some(board) = dir.strip_prefix("u-boot/") else {
                continue;
            };
            if !board.is_empty() && !board.contains('/') && !out.iter().any(|b| b == board) {
                out.push(board.to_string());
            }
        }
        out.sort();
        out
    }

    /// The per-board U-Boot directory to install from: the detected board when
    /// this bundle ships it, else the generic build.
    pub fn board_dir(&self, board_id: &str) -> String {
        if self.device_types().iter().any(|t| t == board_id) {
            board_id.to_string()
        } else {
            catalog::board_dir(board_id).to_string()
        }
    }
}

/// Read a bundle's manifest, from the update server or a local directory.
pub fn read_manifest(location: &BundleLocation) -> Result<Manifest> {
    fetch::json(&location.manifest())
}

/// Resolve a bundle into the pinned U-Boot image and the fully-loaded snapshot
/// build the install pipeline consumes.
pub fn resolve(
    reference: &BundleRef,
    location: &BundleLocation,
    manifest: &Manifest,
    board_id: &str,
    mcu_target: Option<&str>,
) -> Result<SelectedBundle> {
    let board_dir = manifest.board_dir(board_id);
    let details = manifest.details();
    let source = match location {
        BundleLocation::Remote { .. } => Source::Server,
        BundleLocation::Dir { root } => Source::Local { root: root.clone() },
    };

    // U-Boot: exactly one image, for the board we resolved.
    let image_rel = format!("u-boot/{board_dir}/{UBOOT_IMAGE}");
    let image = manifest
        .files
        .iter()
        .find(|f| f.path == image_rel)
        .ok_or_else(|| {
            format!(
                "bundle {} ships no {image_rel} (it has: {})",
                reference.dir,
                manifest.device_types().join(", ")
            )
        })?;
    // The Falcon boot menu for the same board, when the bundle ships one. Bundles
    // predating it simply have no such file, and installing from them still works
    // — the boot menu is only ever written on UFS, where its absence costs a
    // graphical menu rather than a boot.
    let menu_rel = format!("{BOOT_MENU_DIR}/{board_dir}/{BOOT_MENU_IMAGE}");
    let boot_menu = manifest
        .files
        .iter()
        .find(|f| f.path == menu_rel)
        .map(|f| ImageFile {
            location: location.join(&menu_rel),
            source: source.clone(),
            size_bytes: f.size,
            sha256: f.digest(),
        });
    // The Falcon recovery image, on the same terms: optional, per board, and
    // written only on UFS — the one kind of target with a logical unit for it.
    let recovery_rel = format!("{RECOVERY_DIR}/{board_dir}/{RECOVERY_IMAGE}");
    let recovery = manifest
        .files
        .iter()
        .find(|f| f.path == recovery_rel)
        .map(|f| ImageFile {
            location: location.join(&recovery_rel),
            source: source.clone(),
            size_bytes: f.size,
            sha256: f.digest(),
        });
    // The MCU firmware is per MCU build target rather than per board: one board
    // takes either image depending on its revision, which only the kernel can
    // tell. Without a target there is nothing to pick by.
    let mcu_firmware = mcu_target.and_then(|target| {
        let rel = format!("{MCU_DIR}/{target}/{}", mcu::IMAGE_NAME);
        manifest
            .files
            .iter()
            .find(|f| f.path == rel)
            .map(|f| ImageFile {
                location: location.join(&rel),
                source: source.clone(),
                size_bytes: f.size,
                sha256: f.digest(),
            })
    });

    let uboot = UbootBuild {
        id: reference.id.clone(),
        label: format!("u-boot {}", manifest.bundle.version),
        mtime: image.mtime.clone(),
        image_location: location.join(&image_rel),
        manifest_location: location.manifest(),
        source: source.clone(),
        size_bytes: image.size,
        sha256: image.digest(),
        details: Some(details.clone()),
        // The bundle's menu hangs off the bundle, not off this build.
        boot_menu: None,
        loaded: true,
    };

    // Profile packs and the shared /home seed. Unlike a rootfs build's manifest,
    // the paths here are nested, so each location keeps its full relative path.
    let mut profiles: Vec<ProfilePack> = Vec::new();
    let mut home_pack: Option<PackFile> = None;
    for f in &manifest.files {
        let Some(fname) = f.path.strip_prefix(&format!("{PACKS_DIR}/")) else {
            continue;
        };
        if fname.contains('/') {
            continue;
        }
        let pack = PackFile {
            location: location.join(&f.path),
            source: source.clone(),
            size_bytes: f.size,
            sha256: f.digest(),
        };
        if catalog::parse_home_pack(fname).is_some() {
            home_pack = Some(pack);
            continue;
        }
        let Some((name, build_num, is_inc)) = catalog::parse_pack(fname) else {
            continue;
        };
        let entry = match profiles.iter_mut().find(|p| p.name == name) {
            Some(p) => p,
            None => {
                profiles.push(ProfilePack {
                    name: name.clone(),
                    build: build_num.clone(),
                    full: None,
                    incremental: None,
                });
                profiles.last_mut().unwrap()
            }
        };
        if is_inc {
            entry.incremental = Some(pack);
        } else {
            entry.full = Some(pack);
        }
    }
    model::sort_profiles(&mut profiles);
    if let Err(e) = model::base_profile(&profiles) {
        return Err(format!("bundle {} ships {e}", reference.dir));
    }

    let build = SnapshotBuild {
        id: reference.id.clone(),
        label: format!("rootfs {}", manifest.bundle.version),
        mtime: manifest.bundle.build.timestamp.clone(),
        source,
        base_location: location.join(""),
        build_number: manifest.bundle.build.number,
        profiles,
        home_pack,
        loaded: true,
        details: Some(details),
    };

    Ok(SelectedBundle {
        reference: reference.clone(),
        name: manifest.bundle.name.clone(),
        version: manifest.bundle.version.clone(),
        channel: if manifest.bundle.channel.is_empty() {
            reference.channel.clone()
        } else {
            manifest.bundle.channel.clone()
        },
        description: manifest.bundle.description.clone(),
        archive: manifest.bundle.archive.clone(),
        board_dir,
        device_types: manifest.device_types(),
        uboot,
        boot_menu,
        recovery,
        mcu_firmware,
        build,
    })
}

/// Read and resolve a bundle in one step.
pub fn load(
    reference: &BundleRef,
    board_id: &str,
    mcu_target: Option<&str>,
) -> Result<SelectedBundle> {
    let manifest = match &reference.archive {
        Some(path) => {
            let bytes = archive::read_manifest(path)?;
            serde_json::from_slice(&bytes).map_err(|e| format!("parse manifest in {path}: {e}"))?
        }
        None => read_manifest(&reference.location)?,
    };
    if manifest.schema != 1 {
        return Err(format!(
            "bundle {} declares manifest schema {}, which this installer does not understand",
            reference.dir, manifest.schema
        ));
    }
    resolve(
        reference,
        &reference.location,
        &manifest,
        board_id,
        mcu_target,
    )
}

/// Where an archive-backed bundle is unpacked to: a directory named after the
/// archive, inside the scratch dir.
///
/// Chosen when the archive is first listed, so a bundle resolved from it already
/// describes its files at the paths they will occupy once unpacked.
pub fn unpack_dest(cache_dir: &str, archive_path: &str) -> String {
    let stem = archive_path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(archive_path)
        .trim_end_matches(archive::ARCHIVE_SUFFIX);
    format!("{}/{stem}", cache_dir.trim_end_matches('/'))
}

/// Unpack an archive-backed bundle into the directory its reference already
/// points at. A no-op for a bundle that is not an archive.
///
/// Returns the number of bytes written.
pub fn unpack(reference: &BundleRef, on_progress: &mut dyn FnMut(u64)) -> Result<u64> {
    let Some(path) = &reference.archive else {
        return Ok(0);
    };
    let BundleLocation::Dir { root } = &reference.location else {
        return Err(format!(
            "{path}: an archive bundle must unpack to a directory"
        ));
    };
    let written = archive::unpack(path, root, on_progress)?;
    Ok(written)
}

/// What to keep of an uploaded bundle archive: the files an install of `extras`
/// onto this board can read, and everything the installer does not know to be
/// unneeded.
///
/// The filter only ever *skips* what it recognises as someone else's — other
/// boards' images, other MCU targets' firmware, profile packs nobody selected —
/// and keeps anything else (a layout file, notes, files a newer bundle format
/// adds), since dropping a file the install turns out to need would only show up
/// once the target has been wiped.
pub fn upload_filter(
    manifest: &Manifest,
    board_dir: &str,
    mcu_target: Option<&str>,
    extras: &[String],
) -> archive::Keep {
    let board_dir = board_dir.to_string();
    let mcu_target = mcu_target.map(str::to_string);
    let extras = extras.to_vec();
    let filter = move |rel: &std::path::Path| -> bool {
        let mut parts = rel.iter().map(|c| c.to_str().unwrap_or(""));
        let top = parts.next().unwrap_or("");
        let second = parts.next();
        match top {
            "u-boot" | BOOT_MENU_DIR | RECOVERY_DIR => second.is_none_or(|d| d == board_dir),
            MCU_DIR => second.is_none_or(|t| mcu_target.as_deref() == Some(t)),
            PACKS_DIR => {
                let Some(fname) = second.filter(|_| parts.next().is_none()) else {
                    return true;
                };
                if catalog::parse_home_pack(fname).is_some() {
                    return true;
                }
                // A full pack is the base, which every install needs.
                match catalog::parse_pack(fname) {
                    Some((_, _, false)) => true,
                    Some((name, _, true)) => extras.contains(&name),
                    None => true,
                }
            }
            _ => true,
        }
    };
    let expected = manifest
        .files
        .iter()
        .map(|f| (std::path::PathBuf::from(&f.path), f.digest()))
        .filter(|(path, _)| filter(path))
        .collect();
    archive::Keep {
        filter: Box::new(filter),
        expected,
    }
}

/// The extra profiles an operator asked for by name, as the build spells them.
///
/// `spec` is `all` (every extra profile; also what an empty spec means), `none`
/// (the base alone), or names separated by commas or whitespace, matched without
/// regard to case. The base is always deployed, so naming it is accepted and
/// adds nothing. An unknown name is an error that lists the valid ones, so a
/// typo cannot silently install less than was asked for.
pub fn parse_profiles(spec: &str, build: &SnapshotBuild) -> Result<Vec<String>> {
    let base = build.base().map_or("", |p| p.name.as_str());
    let available: Vec<&str> = build.extra_profiles().map(|p| p.name.as_str()).collect();
    let spec = spec.trim();
    if spec.is_empty() || spec.eq_ignore_ascii_case("all") {
        return Ok(available.iter().map(|s| s.to_string()).collect());
    }
    if spec.eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    let mut out: Vec<String> = Vec::new();
    for word in spec
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|w| !w.is_empty())
    {
        if word.eq_ignore_ascii_case(base) {
            continue;
        }
        let Some(name) = available.iter().find(|n| n.eq_ignore_ascii_case(word)) else {
            return Err(format!(
                "this bundle has no profile '{word}' (it has: {})",
                std::iter::once(base)
                    .chain(available.iter().copied())
                    .filter(|n| !n.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        if !out.iter().any(|o| o == name) {
            out.push(name.to_string());
        }
    }
    Ok(out)
}

// --- local discovery -------------------------------------------------------

/// Find bundles on mounted removable media and at explicitly given paths.
///
/// Probed per root, in order: an unpacked bundle at the root itself, unpacked
/// bundles laid out like a bucket (`flipper-one/<channel>/<build>/`, or the
/// older `bundles/<channel>/<build>/`), and any `*.tar.zst`. Validating an archive is cheap: a bundle archive stores its
/// manifest as the first member, so only the head has to be decompressed.
pub fn discover_local(
    paths: &[String],
    media: &[(String, String)],
    cache_dir: &str,
) -> Vec<BundleRef> {
    let mut out: Vec<BundleRef> = Vec::new();

    for path in paths {
        if path.ends_with(archive::ARCHIVE_SUFFIX) {
            if let Some(r) = archive_ref(path, cache_dir) {
                out.push(r);
            }
        } else if let Some(r) = dir_ref(path) {
            out.push(r);
        }
    }

    for (device, root) in media {
        let label = format!("media {device}");
        if let Some(r) = dir_ref(root) {
            out.push(with_channel(r, &label));
        }
        // A bucket layout, mirrored onto a card.
        for top in MIRROR_ROOTS {
            let bundles_root = format!("{}/{top}", root.trim_end_matches('/'));
            for channel in read_dirs(&bundles_root) {
                for build in read_dirs(&format!("{bundles_root}/{channel}")) {
                    if let Some(r) = dir_ref(&format!("{bundles_root}/{channel}/{build}")) {
                        out.push(with_channel(r, &label));
                    }
                }
            }
        }
        for file in read_files(root) {
            if file.ends_with(archive::ARCHIVE_SUFFIX) {
                let path = format!("{}/{file}", root.trim_end_matches('/'));
                if let Some(r) = archive_ref(&path, cache_dir) {
                    out.push(with_channel(r, &label));
                }
            }
        }
    }

    out.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.id.cmp(&b.id)));
    out.dedup_by(|a, b| a.id == b.id);
    out
}

fn with_channel(mut r: BundleRef, channel: &str) -> BundleRef {
    r.channel = channel.to_string();
    r
}

/// A reference to an unpacked bundle directory, if it holds a bundle manifest.
fn dir_ref(root: &str) -> Option<BundleRef> {
    let root = root.trim_end_matches('/').to_string();
    let location = BundleLocation::Dir { root: root.clone() };
    let manifest: Manifest = fetch::json(&location.manifest()).ok()?;
    if manifest.bundle.name.is_empty() {
        return None;
    }
    Some(BundleRef {
        id: root.clone(),
        channel: "local".to_string(),
        dir: local_label(&manifest, &root),
        location,
        source: Source::Local { root },
        archive: None,
    })
}

/// A reference to a `*.tar.zst` bundle, if its head holds a bundle manifest.
///
/// The location already points at the scratch directory the archive will be
/// unpacked into, so the bundle resolved from it describes its files where they
/// will actually be. `archive` being set is what records that the unpacking is
/// still owed.
fn archive_ref(path: &str, cache_dir: &str) -> Option<BundleRef> {
    let bytes = archive::read_manifest(path).ok()?;
    let manifest: Manifest = serde_json::from_slice(&bytes).ok()?;
    if manifest.bundle.name.is_empty() {
        return None;
    }
    let root = unpack_dest(cache_dir, path);
    Some(BundleRef {
        id: path.to_string(),
        channel: "local".to_string(),
        dir: local_label(&manifest, path),
        location: BundleLocation::Dir { root: root.clone() },
        source: Source::Local { root },
        archive: Some(path.to_string()),
    })
}

/// Label a local bundle by what its manifest says rather than where it sits — a
/// copied bundle can live anywhere.
fn local_label(manifest: &Manifest, fallback: &str) -> String {
    let version = &manifest.bundle.version;
    if version.is_empty() {
        return fallback
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(fallback)
            .to_string();
    }
    match manifest.bundle.build.number {
        Some(n) => format!("{version}-{n}"),
        None => version.clone(),
    }
}

fn read_dirs(path: &str) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

fn read_files(path: &str) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real `manifest.json` from the nightly channel, trimmed to four boards
    /// and three sourcestamps. Sizes and digests are the published ones.
    const MANIFEST: &str = include_str!("testdata/bundle-manifest.json");

    /// A real `directory.json` from the update indexer, trimmed to a few
    /// versions per channel and a few files per version. One nightly version
    /// also lists its manifest, as the indexer is due to, and one release
    /// version lists neither a manifest nor an archive.
    const INDEX: &str = include_str!("testdata/bundle-index.json");

    /// A remote nightly build, as the index would describe it.
    fn nightly(dir: &str) -> BundleRef {
        remote_ref(
            "nightly",
            &format!("https://update.invalid/flipper-one/nightly/{dir}/"),
        )
    }

    fn parse(json: &str) -> Manifest {
        serde_json::from_str(json).expect("manifest parses")
    }

    fn index() -> Index {
        serde_json::from_str(INDEX).expect("index parses")
    }

    fn dirs(refs: &[BundleRef]) -> Vec<&str> {
        refs.iter().map(|r| r.dir.as_str()).collect()
    }

    #[test]
    fn lists_the_channels_in_index_order() {
        assert_eq!(
            index().channels(),
            ["release", "release-candidate", "nightly", "dev"]
        );
    }

    #[test]
    fn sorts_builds_by_publish_time() {
        // Listed oldest first here, and the older one sorts above by name.
        let release = index().builds("release");
        assert_eq!(
            dirs(&release),
            ["0.1.0-3-gbc5aaa3-144", "20261113-f35d2eb-141"]
        );
    }

    #[test]
    fn locates_a_build_by_its_archive() {
        let release = index().builds("release");
        let r = &release[0];
        assert_eq!(r.id, "release/0.1.0-3-gbc5aaa3-144");
        assert_eq!(r.channel, "release");
        assert_eq!(r.source, Source::Server);
        assert_eq!(
            r.location.manifest(),
            "https://update.invalid/bundles/release/0.1.0-3-gbc5aaa3-144/manifest.json"
        );
        assert_eq!(
            r.location.join("u-boot/flipper-one/u-boot-rockchip.bin"),
            "https://update.invalid/bundles/release/0.1.0-3-gbc5aaa3-144/u-boot/flipper-one/u-boot-rockchip.bin"
        );
    }

    #[test]
    fn a_listed_manifest_wins_over_the_archive() {
        // The index's manifest sits on another host than the archive, so which
        // one the build directory came from shows.
        let nightly = index().builds("nightly");
        assert_eq!(
            nightly[0].location.manifest(),
            "https://r2.invalid/flipper-one/nightly/20261126-71d7136-158/manifest.json"
        );
        assert!(nightly[1]
            .location
            .manifest()
            .starts_with("https://update.invalid/bundles/nightly/"));
    }

    #[test]
    fn dev_builds_of_one_version_stay_apart() {
        // Every dev build here is version `0.1.0`, from different branches.
        let dev = index().builds("dev");
        assert_eq!(dirs(&dev), ["0.1.0-143", "0.1.0-142", "0.1.0-140"]);
        assert_eq!(dev[2].id, "dev/0.1.0-140");
        assert!(dev[2]
            .location
            .manifest()
            .ends_with("/dev/unknown/refs-pull-3-head/0.1.0-140/manifest.json"));
    }

    #[test]
    fn leaves_out_a_version_it_cannot_place() {
        let index = index();
        assert_eq!(index.builds("release").len(), 2);
        assert_eq!(index.unplaced("release"), 1);
        assert_eq!(index.unplaced("nightly"), 0);
        assert!(index.builds("no-such-channel").is_empty());
    }

    #[test]
    fn an_index_parses_with_keys_missing_or_added() {
        let index: Index = serde_json::from_str("{}").unwrap();
        assert!(index.channels().is_empty());
        let index: Index = serde_json::from_str(
            r#"{"channels":[{"id":"nightly","new":1,"versions":[{"files":[
                {"url":"https://u.invalid/n/b/x.tar.zst","type":"bundle-archive","size":3}
              ]}]}],"generated":"now"}"#,
        )
        .unwrap();
        assert_eq!(dirs(&index.builds("nightly")), ["b"]);
    }

    #[test]
    fn resolves_a_manifest_into_a_pinned_pair() {
        let manifest = parse(MANIFEST);
        let reference = nightly("20260812-83ddb68-15");
        let bundle = resolve(
            &reference,
            &reference.location,
            &manifest,
            "flipper-one",
            None,
        )
        .unwrap();

        // U-Boot: the right board's image, with its published size and digest.
        assert_eq!(bundle.board_dir, "flipper-one");
        assert!(bundle
            .uboot
            .image_location
            .ends_with("/u-boot/flipper-one/u-boot-rockchip.bin"));
        assert_eq!(bundle.uboot.size_bytes, 9944064);
        assert_eq!(
            bundle.uboot.sha256.as_deref(),
            Some("4c383d5b2c89245de80d7f3f1c84f0db7ee79995eebebf12e6479016f71255b5")
        );
        // The boot menu comes from the same board's boot-menu directory.
        let menu = bundle.boot_menu.as_ref().expect("boot menu");
        assert!(
            menu.location
                .ends_with("/boot-menu/flipper-one/bootmenu-falcon.itb"),
            "{}",
            menu.location
        );
        assert_eq!(menu.size_bytes, 40765440);
        assert_eq!(
            menu.sha256.as_deref(),
            Some("495f4fa9ee07deed190d353910671816b359e649c332917383eafacbeef83ead")
        );
        // As does the recovery image, from its own directory.
        let recovery = bundle.recovery.as_ref().expect("recovery image");
        assert!(
            recovery
                .location
                .ends_with("/recovery/flipper-one/recovery-falcon.itb"),
            "{}",
            recovery.location
        );
        assert_eq!(recovery.size_bytes, 44997120);
        assert_eq!(
            recovery.sha256.as_deref(),
            Some("cbb7aaf5cba24724cccbf47a9bef2687006900cf26125795613ea116af9292f2")
        );
        // Nothing further to fetch for either build.
        assert!(bundle.uboot.loaded);
        assert!(bundle.build.loaded);

        // Profiles: the base first, then alphabetical.
        let names: Vec<&str> = bundle
            .build
            .profiles
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "Minimal",
                "Desktop",
                "No-Graphics",
                "Router",
                "TV-Media-Box"
            ]
        );

        // The profile build number comes from the pack filename (the rootfs
        // build), not from the bundle's own build number.
        let base = bundle.build.base().unwrap();
        assert_eq!(base.build, "917");
        assert_eq!(base.stock_subvol(), "@Minimal_917_stock");
        assert_eq!(bundle.build.build_number, Some(15));

        let full = base.full.as_ref().unwrap();
        assert_eq!(full.size_bytes, 885256880);
        assert_eq!(
            full.sha256.as_deref(),
            Some("8b7dfd2b6ae80d616f339ba8f9f4b80b01a640aed16858aa0d9cdad898b0019d")
        );
        // Locations keep the nested `profile-packs/` segment.
        assert!(
            full.location
                .ends_with("/profile-packs/Minimal_917_stock_pack.zst"),
            "{}",
            full.location
        );
        // Every pack carries a digest, and the extras are incrementals.
        let desktop = bundle
            .build
            .profiles
            .iter()
            .find(|p| p.name == "Desktop")
            .unwrap();
        assert!(desktop.full.is_none());
        assert!(desktop.incremental.as_ref().unwrap().sha256.is_some());

        // The /home seed is a seed, not a profile called "home".
        assert!(!names.contains(&"home"));
        let home = bundle.build.home_pack.as_ref().unwrap();
        assert!(home.location.ends_with("/profile-packs/home_917_pack.zst"));

        assert_eq!(bundle.channel, "nightly");
        assert_eq!(bundle.version, "20260812-83ddb68");
        assert!(bundle.archive.ends_with(".tar.zst"));
    }

    #[test]
    fn takes_build_details_from_the_nested_bundle_section() {
        let manifest = parse(MANIFEST);
        let details = manifest.details();
        assert_eq!(details.build.number, Some(15));
        assert_eq!(details.build.builder, "update-bundle");
        assert_eq!(details.sourcestamps.len(), 3);

        // Deserializing `BuildDetails` straight from a bundle manifest does not
        // fail — every field defaults — it silently loses the build. Which is
        // exactly why `details()` exists.
        let naive: BuildDetails = serde_json::from_str(MANIFEST).unwrap();
        assert_eq!(naive.build.number, None);
    }

    #[test]
    fn lists_device_types_and_falls_back_to_generic() {
        let manifest = parse(MANIFEST);
        assert_eq!(
            manifest.device_types(),
            ["evb", "flipper-one", "generic", "nanopi-m5"]
        );
        assert_eq!(manifest.board_dir("nanopi-m5"), "nanopi-m5");
        // An unknown board gets the generic bootloader.
        assert_eq!(manifest.board_dir("some-new-board"), "generic");
    }

    #[test]
    fn missing_board_image_is_an_error() {
        let mut manifest = parse(MANIFEST);
        manifest
            .files
            .retain(|f| !f.path.starts_with("u-boot/generic/"));
        let reference = nightly("x");
        let err = resolve(
            &reference,
            &reference.location,
            &manifest,
            "unknown-board",
            None,
        )
        .unwrap_err();
        assert!(err.contains("ships no u-boot/generic/"), "{err}");
    }

    #[test]
    fn a_bundle_without_the_falcon_images_still_resolves() {
        // Bundles predating the Falcon images ship no `boot-menu/` or `recovery/`
        // tree. They are still installable — both are optional in a way the
        // bootloader is not.
        let mut manifest = parse(MANIFEST);
        manifest
            .files
            .retain(|f| !f.path.starts_with("boot-menu/") && !f.path.starts_with("recovery/"));
        let reference = nightly("x");
        let bundle = resolve(
            &reference,
            &reference.location,
            &manifest,
            "flipper-one",
            None,
        )
        .unwrap();
        assert!(bundle.boot_menu.is_none());
        assert!(bundle.recovery.is_none());
    }

    #[test]
    fn a_board_without_a_falcon_image_takes_none_of_anothers() {
        // Each lookup is pinned to the resolved board directory, so a board that
        // ships a bootloader but no Falcon image must not pick up a neighbour's.
        let mut manifest = parse(MANIFEST);
        manifest.files.retain(|f| {
            !f.path.starts_with("boot-menu/flipper-one/")
                && !f.path.starts_with("recovery/flipper-one/")
        });
        let reference = nightly("x");
        let bundle = resolve(
            &reference,
            &reference.location,
            &manifest,
            "flipper-one",
            None,
        )
        .unwrap();
        assert!(bundle.boot_menu.is_none());
        assert!(bundle.recovery.is_none());
    }

    #[test]
    fn the_mcu_firmware_is_picked_by_the_mcu_target() {
        // One board takes either image depending on its revision, so the image
        // follows the target the kernel reports rather than the board directory.
        let manifest = parse(MANIFEST);
        let reference = nightly("x");
        for (target, size, digest) in [
            (
                "f1",
                964096,
                "5815d4534c58eefdc5139733df995878fc0d7f34781476e50a759cab08a4b9c6",
            ),
            (
                "f2",
                963072,
                "88c5d319ced25ed7167a8044506fef5ac6326cfcbf9b8ac40eba9c366bcfcf2d",
            ),
        ] {
            let bundle = resolve(
                &reference,
                &reference.location,
                &manifest,
                "flipper-one",
                Some(target),
            )
            .unwrap();
            let image = bundle.mcu_firmware.expect("an MCU image");
            assert!(
                image
                    .location
                    .ends_with(&format!("/mcu/{target}/flipperone-mcu-firmware.uf2")),
                "{}",
                image.location
            );
            assert_eq!(image.size_bytes, size);
            assert_eq!(image.sha256.as_deref(), Some(digest));
        }
    }

    #[test]
    fn no_mcu_target_or_no_image_for_it_means_no_mcu_firmware() {
        let manifest = parse(MANIFEST);
        let reference = nightly("x");
        // A board whose revision the kernel does not know has no target at all.
        let bundle = resolve(
            &reference,
            &reference.location,
            &manifest,
            "flipper-one",
            None,
        )
        .unwrap();
        assert!(bundle.mcu_firmware.is_none());
        // A target the bundle ships nothing for takes no other target's image.
        let bundle = resolve(
            &reference,
            &reference.location,
            &manifest,
            "flipper-one",
            Some("f3"),
        )
        .unwrap();
        assert!(bundle.mcu_firmware.is_none());
    }

    #[test]
    fn the_full_pack_is_the_base_whatever_its_name() {
        let mut manifest = parse(MANIFEST);
        for f in &mut manifest.files {
            f.path = f
                .path
                .replace("/Minimal_", "/Basic_")
                .replace("/Desktop_", "/Desktop-Computer_");
        }
        let reference = nightly("x");
        let bundle = resolve(
            &reference,
            &reference.location,
            &manifest,
            "flipper-one",
            None,
        )
        .unwrap();
        let build = &bundle.build;
        assert_eq!(build.base().unwrap().name, "Basic");
        let extras: Vec<&str> = build.extra_profiles().map(|p| p.name.as_str()).collect();
        assert_eq!(
            extras,
            ["Desktop-Computer", "No-Graphics", "Router", "TV-Media-Box"]
        );
        assert!(parse_profiles("basic", build).unwrap().is_empty());
        let err = parse_profiles("Desktop", build).unwrap_err();
        assert!(
            err.contains("Basic, Desktop-Computer, No-Graphics"),
            "{err}"
        );

        let keep = upload_filter(&manifest, "flipper-one", None, &[]);
        assert!((keep.filter)(std::path::Path::new(
            "profile-packs/Basic_917_stock_pack.zst"
        )));
    }

    #[test]
    fn missing_full_pack_is_an_error() {
        let mut manifest = parse(MANIFEST);
        manifest.files.retain(|f| !f.path.contains("Minimal"));
        let reference = nightly("x");
        let err = resolve(
            &reference,
            &reference.location,
            &manifest,
            "flipper-one",
            None,
        )
        .unwrap_err();
        assert!(err.contains("no full profile pack"), "{err}");
    }

    #[test]
    fn several_full_packs_are_an_error() {
        let mut manifest = parse(MANIFEST);
        for f in &mut manifest.files {
            f.path = f.path.replace("Router_917_stock_inc", "Router_917_stock");
        }
        let reference = nightly("x");
        let err = resolve(
            &reference,
            &reference.location,
            &manifest,
            "flipper-one",
            None,
        )
        .unwrap_err();
        assert!(
            err.contains("several full profile packs (Minimal, Router)"),
            "{err}"
        );
    }

    #[test]
    fn resolves_from_a_local_directory() {
        let manifest = parse(MANIFEST);
        let location = BundleLocation::Dir {
            root: "/mnt/sd/bundle".to_string(),
        };
        let reference = BundleRef {
            id: "/mnt/sd/bundle".into(),
            channel: "local".into(),
            dir: "20260812-83ddb68-15".into(),
            location: location.clone(),
            source: Source::Local {
                root: "/mnt/sd/bundle".into(),
            },
            archive: None,
        };
        let bundle = resolve(&reference, &location, &manifest, "flipper-one", None).unwrap();
        assert_eq!(
            bundle.uboot.image_location,
            "/mnt/sd/bundle/u-boot/flipper-one/u-boot-rockchip.bin"
        );
        assert_eq!(
            bundle.uboot.source,
            Source::Local {
                root: "/mnt/sd/bundle".into()
            }
        );
    }

    #[test]
    fn joins_locations_without_doubling_slashes() {
        let remote = BundleLocation::Remote {
            base: "https://update.invalid/flipper-one/nightly/b/".to_string(),
        };
        assert_eq!(
            remote.join("profile-packs/x.zst"),
            "https://update.invalid/flipper-one/nightly/b/profile-packs/x.zst"
        );
        assert_eq!(
            remote.manifest(),
            "https://update.invalid/flipper-one/nightly/b/manifest.json"
        );
        let dir = BundleLocation::Dir {
            root: "/mnt/sd/bundle".to_string(),
        };
        assert_eq!(dir.join("/manifest.json"), "/mnt/sd/bundle/manifest.json");
    }

    #[test]
    fn finds_bundles_mirrored_in_either_bucket_layout() {
        let root = std::env::temp_dir().join("flipperos-bundle-mirrors");
        let _ = std::fs::remove_dir_all(&root);
        for (dir, number) in [("flipper-one/nightly/b-2", 2), ("bundles/nightly/b-1", 1)] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(
                root.join(dir).join("manifest.json"),
                format!(
                    r#"{{"schema":1,"bundle":{{"name":"flipperone-update",
                        "version":"v","build":{{"number":{number}}}}}}}"#
                ),
            )
            .unwrap();
        }
        let media = [("/dev/sdz1".to_string(), root.to_string_lossy().into_owned())];

        let found = discover_local(&[], &media, "/run/unused");
        let _ = std::fs::remove_dir_all(&root);
        let labels: Vec<&str> = found.iter().map(|r| r.dir.as_str()).collect();
        assert_eq!(labels, ["v-2", "v-1"]);
        assert!(found.iter().all(|r| r.channel == "media /dev/sdz1"));
    }

    #[test]
    fn labels_a_local_bundle_from_its_manifest() {
        let manifest = parse(MANIFEST);
        assert_eq!(local_label(&manifest, "/mnt/sd/x"), "20260812-83ddb68-15");
        // No manifest version to go on: fall back to the path's last segment.
        let empty = Manifest::default();
        assert_eq!(local_label(&empty, "/mnt/sd/thing/"), "thing");
    }

    #[test]
    fn an_upload_keeps_this_boards_files_and_the_picked_profiles() {
        let manifest = parse(MANIFEST);
        let keep = upload_filter(&manifest, "flipper-one", Some("f1"), &["Desktop".into()]);
        let kept = |p: &str| (keep.filter)(std::path::Path::new(p));

        assert!(kept("manifest.json"));
        assert!(kept("u-boot/flipper-one/u-boot-rockchip.bin"));
        assert!(kept("u-boot/flipper-one/idbloader.img"));
        assert!(!kept("u-boot/evb/u-boot-rockchip.bin"));
        assert!(kept("boot-menu/flipper-one/bootmenu-falcon.itb"));
        assert!(!kept("boot-menu/generic/bootmenu-falcon.itb"));
        assert!(kept("recovery/flipper-one/recovery-falcon.itb"));
        assert!(!kept("recovery/nanopi-m5/recovery-falcon.itb"));
        assert!(kept("mcu/f1/flipperone-mcu-firmware.uf2"));
        assert!(!kept("mcu/f2/flipperone-mcu-firmware.uf2"));
        assert!(kept("profile-packs/Minimal_917_stock_pack.zst"));
        assert!(kept("profile-packs/home_917_pack.zst"));
        assert!(kept("profile-packs/Desktop_917_stock_inc_pack.zst"));
        assert!(!kept("profile-packs/Router_917_stock_inc_pack.zst"));
        // Anything it does not recognise as someone else's stays.
        assert!(kept("flipperos-btrfs.toml"));
        assert!(kept("profile-packs/README"));

        // Every listed file that is kept must turn up, with its digest.
        let mut expected: Vec<_> = keep
            .expected
            .keys()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        expected.sort();
        assert_eq!(
            expected,
            [
                "boot-menu/flipper-one/bootmenu-falcon.itb",
                "mcu/f1/flipperone-mcu-firmware.elf",
                "mcu/f1/flipperone-mcu-firmware.uf2",
                "profile-packs/Desktop_917_stock_inc_pack.zst",
                "profile-packs/Minimal_917_stock_pack.zst",
                "profile-packs/home_917_pack.zst",
                "recovery/flipper-one/recovery-falcon.itb",
                "u-boot/flipper-one/idbloader.img",
                "u-boot/flipper-one/u-boot-rockchip.bin",
            ]
        );
        assert!(keep.expected.values().all(|d| d.is_some()));

        // Without an MCU the kernel can update, no MCU firmware is kept at all.
        let keep = upload_filter(&manifest, "flipper-one", None, &[]);
        assert!(!(keep.filter)(std::path::Path::new(
            "mcu/f1/flipperone-mcu-firmware.uf2"
        )));
    }

    #[test]
    fn parses_a_profile_selection() {
        let manifest = parse(MANIFEST);
        let reference = nightly("20260812-83ddb68-15");
        let bundle = resolve(
            &reference,
            &reference.location,
            &manifest,
            "flipper-one",
            None,
        )
        .unwrap();
        let build = &bundle.build;
        let all = ["Desktop", "No-Graphics", "Router", "TV-Media-Box"];

        assert_eq!(parse_profiles("all", build).unwrap(), all);
        assert_eq!(parse_profiles("", build).unwrap(), all);
        assert_eq!(parse_profiles(" ALL ", build).unwrap(), all);
        assert!(parse_profiles("none", build).unwrap().is_empty());
        assert!(parse_profiles("minimal", build).unwrap().is_empty());
        assert_eq!(
            parse_profiles("desktop, router  Desktop", build).unwrap(),
            ["Desktop", "Router"]
        );
        let err = parse_profiles("Desktop,Gaming", build).unwrap_err();
        assert!(err.contains("no profile 'Gaming'"), "{err}");
        assert!(err.contains("Minimal, Desktop, No-Graphics"), "{err}");
    }
}
