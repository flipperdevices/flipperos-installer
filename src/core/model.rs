//! Data model shared by both frontends and the installer engine.
//!
//! Everything here is plain data: it is [`Clone`] so the [`Controller`] can hand
//! immutable snapshots to each frontend, and (de)serializable so it can be read
//! from the image server API and from on-disk snapshot manifests.
//!
//! [`Controller`]: crate::core::Controller

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Where a boot image or snapshot was found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source {
    /// Fetched from the remote image server.
    Server,
    /// Discovered on a piece of removable media (SD/USB), already mounted.
    Removable {
        /// Backing device, e.g. `/dev/sda1`.
        device: String,
        /// Mount point the file was found under.
        mountpoint: String,
    },
    /// A plain local directory: a bundle unpacked into the scratch dir, one
    /// passed with `--bundle`, or staged artifacts verified before the install.
    Local {
        /// Directory the files live under.
        root: String,
    },
}

impl Source {
    pub fn label(&self) -> String {
        match self {
            Source::Server => "server".to_string(),
            Source::Removable { device, .. } => format!("media {device}"),
            Source::Local { .. } => "local".to_string(),
        }
    }
}

/// Class of block storage as understood by the RK3576 boot ROM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StorageKind {
    /// Universal Flash Storage.
    Ufs,
    /// eMMC.
    Emmc,
    /// SD/microSD card.
    SdCard,
    /// USB mass storage.
    Usb,
    /// Anything else (loopback, ram, unknown).
    Other,
}

impl StorageKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            StorageKind::Ufs => "UFS",
            StorageKind::Emmc => "eMMC",
            StorageKind::SdCard => "SD",
            StorageKind::Usb => "USB",
            StorageKind::Other => "other",
        }
    }

    /// Whether the RK3576 boot ROM can boot from this class of device.
    pub fn boot_rom_capable(&self) -> bool {
        matches!(
            self,
            StorageKind::Ufs | StorageKind::Emmc | StorageKind::SdCard
        )
    }

    /// Whether this is media an operator can pull out — which is what makes a
    /// device a *source* to read bundles from rather than something to
    /// auto-select as an install target.
    ///
    /// Answered from the class, not from sysfs: `/sys/block/<disk>/removable`
    /// is wrong in both directions. The mmc block driver never sets it, so an
    /// SD card reads 0, and a USB disk commonly reads 0 as well.
    pub fn is_removable(&self) -> bool {
        matches!(self, StorageKind::SdCard | StorageKind::Usb)
    }
}

/// A discovered block device that could be a flash target.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StorageDevice {
    /// Whole-disk node, e.g. `/dev/mmcblk0` or `/dev/sda`.
    pub path: String,
    pub kind: StorageKind,
    pub model: String,
    pub size_bytes: u64,
    /// Removable *media*, derived from [`StorageKind::is_removable`] — not the
    /// kernel's `removable` flag, which does not answer this. Do not re-wire it.
    pub removable: bool,
    /// Native logical block (sector) size in bytes, as reported by the kernel.
    /// 512 for most eMMC/SD, typically 4096 for UFS. GPT geometry must be
    /// written in these units or the kernel won't recognise the table.
    pub logical_block_size: u64,
}

impl StorageDevice {
    /// Human-friendly size, e.g. `29.7 GiB`.
    pub fn human_size(&self) -> String {
        human_bytes(self.size_bytes)
    }

    /// Whether the RK3576 boot ROM can boot from this device.
    pub fn boot_rom_capable(&self) -> bool {
        self.kind.boot_rom_capable()
    }

    pub fn summary(&self) -> String {
        format!(
            "{} [{}] {} — {}",
            self.path,
            self.kind.as_str(),
            self.human_size(),
            self.model
        )
    }
}

/// A selectable U-Boot build (one entry from the image server's `/u-boot`
/// listing). The flashable image is `<board>/u-boot-rockchip.bin` inside it.
/// One entry of a build manifest's `sourcestamps`: a source repository and the
/// exact revision that went into the build.
///
/// Serialized into the target's metadata partition, where a field the manifest
/// left out is left out too rather than stored empty.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SourceStamp {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub codebase: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repository: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub revision: String,
}

/// The `build` section of a build manifest.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct BuildMeta {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub builder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub timestamp: String,
}

/// A build manifest's `build` + `sourcestamps` sections, shown in the details
/// popup and recorded in the metadata partition. Deserializes directly from the
/// manifest (other fields are ignored).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct BuildDetails {
    #[serde(default)]
    pub build: BuildMeta,
    #[serde(default)]
    pub sourcestamps: Vec<SourceStamp>,
}

#[derive(Clone, Debug)]
pub struct UbootBuild {
    /// Stable id: the build's directory segment on the server.
    pub id: String,
    /// Short human label (revision + date).
    pub label: String,
    /// Modification time (ISO-8601), used for newest-first sorting.
    pub mtime: String,
    /// URL (server) or path (media) of the flashable `u-boot-rockchip.bin`.
    pub image_location: String,
    /// Location of this build's `manifest.json`, for lazily loading contents.
    pub manifest_location: String,
    pub source: Source,
    /// Size of the image in bytes; 0 until the manifest has been read.
    pub size_bytes: u64,
    /// SHA-256 the manifest publishes for the image, if it publishes one.
    /// `None` after loading means the build shipped no digest.
    pub sha256: Option<String>,
    /// Build + source details from the manifest; `None` until fetched.
    pub details: Option<BuildDetails>,
    /// The Falcon boot menu this build carries in its own directory, if it
    /// carries one. `None` until the manifest has been read, and after that for
    /// every build that predates the boot menu or postdates the split that moved
    /// it into a listing of its own — see [`AppState::boot_menu_builds`]. Only a
    /// fallback now, for an origin that publishes no such listing.
    pub boot_menu: Option<ImageFile>,
    /// Whether this build's manifest has been read (filling [`Self::size_bytes`],
    /// [`Self::sha256`], [`Self::details`] and [`Self::boot_menu`]). Mirrors
    /// [`SnapshotBuild::loaded`]: both kinds of build carry a manifest and are
    /// loaded through the same path.
    pub loaded: bool,
}

/// One image file a run writes as is, rather than receiving it into the
/// filesystem: the file a manifest lists, with the size and digest it publishes.
///
/// Two of them are Falcon-mode FIT images — a kernel plus an initramfs that
/// U-Boot starts without going through a full boot — written raw to a fixed place
/// on the target: the boot menu (`bootmenu-falcon.itb`), which goes to the start
/// of the loader partition, and the recovery system (`recovery-falcon.itb`),
/// which goes to its own logical unit. Both are UFS-only for the same reason: the
/// boot ROM reads U-Boot from a boot LU there, leaving the loader partition free,
/// and only a UFS device has the spare logical unit.
#[derive(Clone, Debug)]
pub struct ImageFile {
    /// URL (server) or path (media) of the image.
    pub location: String,
    pub source: Source,
    pub size_bytes: u64,
    /// SHA-256 the manifest publishes for the image, if it publishes one.
    pub sha256: Option<String>,
}

impl UbootBuild {
    /// Build number from the (lazily fetched) manifest, if known.
    pub fn build_number(&self) -> Option<u64> {
        self.details.as_ref().and_then(|d| d.build.number)
    }

    /// Identifier shown in the lists: the manifest build number once fetched,
    /// otherwise the human label as a placeholder/fallback.
    pub fn display_name(&self) -> String {
        match self.build_number() {
            Some(n) => format!("#{n}"),
            None => self.label.clone(),
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "{} ({}, {})",
            self.display_name(),
            human_time(&self.mtime),
            self.source.label()
        )
    }

    /// Multi-line details for the info popup, or a loading placeholder.
    pub fn details_text(&self) -> String {
        format_details(self.details.as_ref())
    }
}

/// One build directory of an image listing (`falcon-bootmenu/`,
/// `falcon-recovery/`), holding one [`ImageFile`] per board.
///
/// The image server builds these separately from the bootloader, so they are
/// picked separately too — the counterpart of [`UbootBuild`] for everything that
/// is not the bootloader itself.
#[derive(Clone, Debug)]
pub struct ImageBuild {
    /// Stable id: the build's directory segment on the server.
    pub id: String,
    /// Short human label (revision + date).
    pub label: String,
    /// Modification time (ISO-8601), used for newest-first sorting.
    pub mtime: String,
    /// URL (server) or path (media) of the image this build was listed for.
    pub image_location: String,
    /// Location of this build's `manifest.json`, for lazily loading contents.
    pub manifest_location: String,
    pub source: Source,
    /// Size of the image in bytes; 0 until the manifest has been read.
    pub size_bytes: u64,
    /// SHA-256 the manifest publishes for the image, if it publishes one.
    pub sha256: Option<String>,
    /// Build + source details from the manifest; `None` until fetched.
    pub details: Option<BuildDetails>,
    /// Whether this build's manifest has been read.
    pub loaded: bool,
}

impl ImageBuild {
    /// Build number from the (lazily fetched) manifest, if known.
    pub fn build_number(&self) -> Option<u64> {
        self.details.as_ref().and_then(|d| d.build.number)
    }

    /// Identifier shown in the lists: the manifest build number once fetched,
    /// otherwise the human label as a placeholder/fallback.
    pub fn display_name(&self) -> String {
        match self.build_number() {
            Some(n) => format!("#{n}"),
            None => self.label.clone(),
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "{} ({}, {})",
            self.display_name(),
            human_time(&self.mtime),
            self.source.label()
        )
    }

    /// Multi-line details for the info popup, or a loading placeholder.
    pub fn details_text(&self) -> String {
        format_details(self.details.as_ref())
    }

    /// The image this build offers for the board it was listed for. `None` until
    /// the manifest has been read, since neither the size nor the digest the
    /// install verifies against is known before that.
    pub fn image(&self) -> Option<ImageFile> {
        if !self.loaded {
            return None;
        }
        Some(ImageFile {
            location: self.image_location.clone(),
            source: self.source.clone(),
            size_bytes: self.size_bytes,
            sha256: self.sha256.clone(),
        })
    }
}

/// One downloadable pack file (a zstd-compressed `btrfs send` stream).
#[derive(Clone, Debug)]
pub struct PackFile {
    /// URL (server) or path (media) of the `.zst` pack.
    pub location: String,
    pub source: Source,
    pub size_bytes: u64,
    /// SHA-256 the manifest publishes for this pack, if any. Covers the pack as
    /// stored, i.e. the *compressed* bytes.
    pub sha256: Option<String>,
}

/// A profile within a snapshot build, with its full and/or incremental packs.
#[derive(Clone, Debug)]
pub struct ProfilePack {
    /// Profile name as used on the server, e.g. `Basic`, `Router`.
    pub name: String,
    /// Build number as it appears in the pack filenames, e.g. `694`.
    pub build: String,
    /// Full stock pack (`<name>_<build>_stock_pack.zst`).
    pub full: Option<PackFile>,
    /// Incremental pack vs. the base profile (`<name>_<build>_stock_inc_pack.zst`).
    pub incremental: Option<PackFile>,
}

impl ProfilePack {
    /// Whether this profile is a base: one shipped as a full pack, which every
    /// incremental pack is received on top of. The profiles get renamed from
    /// time to time, so the pack kind is what tells the base apart, not its name.
    pub fn is_base(&self) -> bool {
        self.full.is_some()
    }

    /// Received (RO) stock subvolume name, matching the pack filename without
    /// the `_pack.zst` suffix, e.g. `@Basic_694_stock`.
    pub fn stock_subvol(&self) -> String {
        format!("@{}_{}_stock", self.name, self.build)
    }

    /// Deployed (writable) root subvolume name, e.g. `@Basic`.
    pub fn root_subvol(&self) -> String {
        format!("@{}", self.name)
    }

    pub fn summary(&self) -> String {
        let size = self
            .incremental
            .as_ref()
            .or(self.full.as_ref())
            .map(|p| human_bytes(p.size_bytes))
            .unwrap_or_else(|| "?".to_string());
        format!("{} ({size})", self.name)
    }
}

/// A selectable snapshot (rootfs) build. Its per-profile packs are loaded lazily
/// from the build's own manifest once the build is selected.
#[derive(Clone, Debug)]
pub struct SnapshotBuild {
    /// Stable id: the build's directory segment on the server.
    pub id: String,
    /// Short human label.
    pub label: String,
    /// Modification time (ISO-8601), used for newest-first sorting.
    pub mtime: String,
    pub source: Source,
    /// Base URL/path of the build directory (ends with `/`).
    pub base_location: String,
    /// Build number, if known (filled when profiles are loaded).
    pub build_number: Option<u64>,
    /// Profiles available in this build (empty until loaded).
    pub profiles: Vec<ProfilePack>,
    /// Shared, version-independent `/home` seed pack (a full `btrfs send` of
    /// `@home`), if the build ships one. Filled when profiles are loaded.
    pub home_pack: Option<PackFile>,
    /// Whether [`Self::profiles`] has been fetched.
    pub loaded: bool,
    /// Build + source details from the manifest; `None` until fetched.
    pub details: Option<BuildDetails>,
}

impl SnapshotBuild {
    /// Build number, from the profile listing (`build_number`) or the lazily
    /// fetched manifest details, if known.
    pub fn resolved_build_number(&self) -> Option<u64> {
        self.build_number
            .or_else(|| self.details.as_ref().and_then(|d| d.build.number))
    }

    /// Identifier shown in the lists: the manifest build number once fetched,
    /// otherwise the human label as a placeholder/fallback.
    pub fn display_name(&self) -> String {
        match self.resolved_build_number() {
            Some(n) => format!("#{n}"),
            None => self.label.clone(),
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "{} ({}, {})",
            self.display_name(),
            human_time(&self.mtime),
            self.source.label()
        )
    }

    /// Multi-line details for the info popup, or a loading placeholder.
    pub fn details_text(&self) -> String {
        format_details(self.details.as_ref())
    }

    /// The mandatory base profile, if the build has exactly one.
    pub fn base(&self) -> Option<&ProfilePack> {
        base_profile(&self.profiles).ok()
    }

    /// Profiles the user may opt into on top of the base.
    pub fn extra_profiles(&self) -> impl Iterator<Item = &ProfilePack> {
        self.profiles.iter().filter(|p| !p.is_base())
    }
}

/// The base profile among a build's: the sole one shipped as a full pack.
///
/// Every other pack is an incremental received on top of it, so a build with no
/// full pack has nothing to start from, and one with several leaves no way to
/// tell which the incrementals were made against.
pub fn base_profile(profiles: &[ProfilePack]) -> Result<&ProfilePack, String> {
    let mut bases = profiles.iter().filter(|p| p.is_base());
    match (bases.next(), bases.next()) {
        (Some(base), None) => Ok(base),
        (None, _) => Err("no full profile pack to use as the base".to_string()),
        (Some(_), Some(_)) => Err(format!(
            "several full profile packs ({}), so none can be told to be the base",
            profiles
                .iter()
                .filter(|p| p.is_base())
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Order a build's profiles as the lists show them: the base first, then the
/// rest by name.
pub fn sort_profiles(profiles: &mut [ProfilePack]) {
    profiles.sort_by(|a, b| {
        b.is_base()
            .cmp(&a.is_base())
            .then_with(|| a.name.cmp(&b.name))
    });
}

// --- update bundles --------------------------------------------------------

/// Where a bundle's files live. A bundle is either served from the update
/// server or sits unpacked in a local directory; a `*.tar.zst` bundle becomes a
/// [`BundleLocation::Dir`] once it has been unpacked into the scratch dir.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BundleLocation {
    /// Remote build directory, ending in `/`.
    Remote { base: String },
    /// Local directory holding `manifest.json`, ending in `/`.
    Dir { root: String },
}

impl BundleLocation {
    /// Join a path relative to the bundle root.
    pub fn join(&self, rel: &str) -> String {
        let base = match self {
            BundleLocation::Remote { base } => base,
            BundleLocation::Dir { root } => root,
        };
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            rel.trim_start_matches('/')
        )
    }

    /// Location of the bundle's `manifest.json`.
    pub fn manifest(&self) -> String {
        self.join("manifest.json")
    }
}

/// A listed bundle build directory, before its manifest has been read. Cheap:
/// everything here comes from the listing, so browsing costs no request per
/// build.
#[derive(Clone, Debug)]
pub struct BundleRef {
    /// Stable id used by the UI and by [`Selection::bundle`], e.g.
    /// `nightly/20260812-83ddb68-15` or the path of a local bundle.
    pub id: String,
    /// Channel this build was listed under, e.g. `nightly`, or `local` for a
    /// bundle found on media.
    pub channel: String,
    /// Build directory name, which is also how the build is labelled.
    pub dir: String,
    pub location: BundleLocation,
    pub source: Source,
    /// Set when this bundle came from a `*.tar.zst` that must be unpacked
    /// before it can be installed from.
    pub archive: Option<String>,
}

impl BundleRef {
    /// Row label in the build lists.
    pub fn label(&self) -> String {
        self.dir.clone()
    }

    pub fn summary(&self) -> String {
        format!("{} ({}, {})", self.dir, self.channel, self.source.label())
    }
}

/// A bundle whose manifest has been read: one pinned U-Boot image and one
/// fully-loaded snapshot build, so the install pipeline consumes it exactly as
/// it consumes a hand-picked pair.
#[derive(Clone, Debug)]
pub struct SelectedBundle {
    pub reference: BundleRef,
    /// `bundle.name` from the manifest, e.g. `flipperone-update`.
    pub name: String,
    /// `bundle.version` from the manifest, e.g. `20260812-83ddb68`.
    pub version: String,
    /// `bundle.channel` from the manifest.
    pub channel: String,
    pub description: String,
    /// Name of the bundle's own `*.tar.zst`, as published. Informational: the
    /// remote install path fetches individual files instead.
    pub archive: String,
    /// Per-board U-Boot directory the images were taken from.
    pub board_dir: String,
    /// Board ids this bundle ships U-Boot images for.
    pub device_types: Vec<String>,
    pub uboot: UbootBuild,
    /// The Falcon boot menu for [`Self::board_dir`], if the bundle ships one.
    pub boot_menu: Option<ImageFile>,
    /// The Falcon recovery image for [`Self::board_dir`], if the bundle ships
    /// one.
    pub recovery: Option<ImageFile>,
    /// The MCU firmware for the board's MCU build target, if the bundle ships
    /// one for it.
    pub mcu_firmware: Option<ImageFile>,
    pub build: SnapshotBuild,
}

impl SelectedBundle {
    /// Short label for the summary row. Kept brief: the GUI's value chip is
    /// 158 px wide and elides.
    pub fn label(&self) -> String {
        match self.build.resolved_build_number() {
            Some(n) => format!("{} #{n}", self.channel),
            None => format!("{} {}", self.channel, self.reference.dir),
        }
    }
}

/// Progress of a lazily fetched listing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LoadState {
    /// Not requested yet.
    #[default]
    Idle,
    /// A worker is fetching it.
    Loading,
    Loaded,
    Failed(String),
}

/// One lazily fetched level of the bundle hierarchy.
#[derive(Clone, Debug)]
pub struct Listing<T> {
    pub items: Vec<T>,
    pub state: LoadState,
}

// Hand-written so an empty listing does not require `T: Default`.
impl<T> Default for Listing<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            state: LoadState::default(),
        }
    }
}

impl<T> Listing<T> {
    pub fn is_pending(&self) -> bool {
        matches!(self.state, LoadState::Idle | LoadState::Loading)
    }
}

/// The lazily listed bundle hierarchy. Held behind an `Arc` in [`AppState`] so
/// the snapshot broadcast on every mutation stays a refcount bump rather than a
/// deep copy of every level.
#[derive(Clone, Debug, Default)]
pub struct CatalogCache {
    /// Channel names offered by the bundle index, in index order.
    pub channels: Listing<String>,
    /// Builds per channel, newest first.
    pub builds: HashMap<String, Listing<BundleRef>>,
    /// Bundles found on removable media or passed with `--bundle`.
    pub local: Listing<BundleRef>,
}

/// Which kind of source the operator is installing from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InstallMode {
    /// An update bundle: a pinned U-Boot + rootfs pair. The default.
    #[default]
    Bundle,
    /// A hand-picked U-Boot build and rootfs build from the image server.
    Custom,
}

impl InstallMode {
    pub fn label(&self) -> &'static str {
        match self {
            InstallMode::Bundle => "bundle",
            InstallMode::Custom => "custom",
        }
    }
}

/// Whether artifacts are checked before the target is touched, or as they are
/// written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FetchMode {
    /// Download every needed artifact into the scratch dir and verify it
    /// against the manifest *before* anything destructive happens, then install
    /// from the local copies.
    #[default]
    VerifyFirst,
    /// Stream straight into the install. Artifacts are still hashed on the way
    /// through, but a mismatch can only be reported after the bytes have landed,
    /// so it is a warning rather than a failure.
    Stream,
}

impl FetchMode {
    pub fn label(&self) -> &'static str {
        match self {
            FetchMode::VerifyFirst => "verify first",
            FetchMode::Stream => "stream",
        }
    }
}

/// Detected board / SoC identity.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BoardInfo {
    /// Device-tree `compatible` strings, most-specific first.
    pub compatible: Vec<String>,
    /// Human model string from the device tree.
    pub model: String,
    /// SoC identifier, e.g. `rockchip,rk3576`.
    pub soc: String,
    /// Canonical board id used to query the image server, e.g. `flipper-one`.
    pub board_id: String,
}

/// The board's MCU, as the kernel's firmware update driver reports it (see
/// [`crate::core::mcu`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McuInfo {
    /// The firmware build target matching this board revision (`f1`, `f2`),
    /// which names the directory the MCU images are published under. `None` on
    /// a revision the driver does not know, which leaves no image to pick.
    pub target: Option<String>,
    /// The firmware version the MCU runs now, as `major.minor.patch`. Firmware
    /// that predates updates over I2C reads as `0.0.0`.
    pub version: String,
}

/// The user's current selections in the installer.
#[derive(Clone, Debug, Default)]
pub struct Selection {
    /// Target whole-disk device path.
    pub target_device: Option<String>,
    /// Selected U-Boot build id. [`InstallMode::Custom`] only.
    pub uboot: Option<String>,
    /// Selected Falcon boot menu build id. [`InstallMode::Custom`] only.
    pub boot_menu: Option<String>,
    /// Selected Falcon recovery build id. [`InstallMode::Custom`] only.
    pub recovery: Option<String>,
    /// Selected MCU firmware build id. [`InstallMode::Custom`] only.
    pub mcu: Option<String>,
    /// Selected snapshot build id. [`InstallMode::Custom`] only.
    pub snapshot_build: Option<String>,
    /// Extra profile names to deploy (the base is always deployed implicitly).
    pub profiles: Vec<String>,
    /// Whether we install from a bundle or from a hand-picked pair.
    pub mode: InstallMode,
    /// Selected bundle id ([`BundleRef::id`]). [`InstallMode::Bundle`] only.
    pub bundle: Option<String>,
    /// Whether artifacts are verified before the target is touched.
    pub fetch: FetchMode,
}

/// High-level state machine of the installer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// Probing the board, its MCU and its storage.
    #[default]
    Discovering,
    /// The hardware is known; looking for bundles on removable media and the
    /// update server. The menus wait, as their lists are still filling, but an
    /// upload, which brings its own bundle, need not.
    Searching,
    /// Idle, waiting for the operator to make selections.
    Ready,
    /// Rewriting a UFS target's logical units before an install can start.
    Provisioning,
    /// Erasing one whole storage device.
    Erasing,
    /// Receiving an update bundle uploaded over the network. `progress` tracks
    /// the upload; the install that follows it starts from zero.
    Receiving,
    /// Installation in progress.
    Installing,
    /// Installation finished successfully.
    Done,
    /// Installation aborted with an error.
    Failed(String),
}

impl Phase {
    pub fn label(&self) -> String {
        match self {
            Phase::Discovering => "discovering…".to_string(),
            Phase::Searching => "looking for bundles…".to_string(),
            Phase::Ready => "ready".to_string(),
            Phase::Provisioning => "provisioning…".to_string(),
            Phase::Erasing => "erasing…".to_string(),
            Phase::Receiving => "receiving bundle…".to_string(),
            Phase::Installing => "installing…".to_string(),
            Phase::Done => "done".to_string(),
            Phase::Failed(e) => format!("failed: {e}"),
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Phase::Discovering
                | Phase::Searching
                | Phase::Provisioning
                | Phase::Erasing
                | Phase::Receiving
                | Phase::Installing
        )
    }

    /// Whether a bundle upload may start: whenever the installer is idle, and
    /// already while it is still looking for bundles of its own.
    pub fn accepts_upload(&self) -> bool {
        *self == Phase::Searching || !self.is_busy()
    }
}

/// A modal question the core needs answered before it can go on.
///
/// It lives in [`AppState`] rather than in a frontend because the core is what
/// raises it: the navigation stack is per-frontend and the core cannot push a
/// level onto it. Both frontends therefore show the same prompt at the same time,
/// and whichever one answers it clears it for the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    pub kind: PromptKind,
    pub title: String,
    /// The body, one paragraph per entry; the frontends wrap it themselves.
    pub lines: Vec<String>,
    /// Caption for the confirming action, e.g. `Reprovision`.
    pub confirm: String,
    pub cancel: String,
}

/// What confirming a [`Prompt`] sets in motion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptKind {
    /// Rewrite a UFS target's logical units to the Flipper scheme. Carries the
    /// target it described, so confirming cannot act on a different device than
    /// the operator was shown.
    ReprovisionUfs {
        target: crate::core::provision::Target,
        /// Raised by Install, so the install follows once the device is
        /// rewritten.
        then_install: bool,
    },
    /// Erase one whole storage device. Carries the exact device node the
    /// operator was asked about, so confirming cannot act on another disk.
    EraseDisk { disk: String },
}

/// The full application state. A clone of this is the "snapshot" broadcast to
/// every subscribed frontend whenever anything changes.
#[derive(Clone, Debug, Default)]
pub struct AppState {
    pub board: BoardInfo,
    /// The board's MCU, when the running kernel can update its firmware.
    pub mcu: Option<McuInfo>,
    pub devices: Vec<StorageDevice>,
    /// Available U-Boot builds, newest first.
    pub uboot_builds: Vec<UbootBuild>,
    /// Available Falcon boot menu builds, newest first.
    pub boot_menu_builds: Vec<ImageBuild>,
    /// Available Falcon recovery builds, newest first.
    pub recovery_builds: Vec<ImageBuild>,
    /// Available MCU firmware builds for the MCU's build target, newest first.
    /// Empty without an MCU the kernel can update.
    pub mcu_builds: Vec<ImageBuild>,
    /// Available snapshot builds, newest first.
    pub snapshot_builds: Vec<SnapshotBuild>,
    /// Whether the custom flow's build lists above have been read. Only read
    /// once that flow is opened (or started on), since a bundle install needs
    /// none of them.
    pub custom_catalog: LoadState,
    pub selection: Selection,
    pub phase: Phase,
    /// Installation progress in the range `0.0..=1.0`.
    pub progress: f32,
    /// Rolling activity log shared by both frontends.
    pub log: Vec<String>,
    /// How many lines have ever been logged, including those since dropped from
    /// the front of [`Self::log`]. The last line of `log` is line `log_seq`, so a
    /// reader that remembers this number can tell exactly which lines are new
    /// even after the buffer has wrapped; see [`Self::log_since`].
    pub log_seq: u64,
    /// [`Self::log_seq`] when the current (or last) install or upload began, so
    /// a view of its log can start there.
    pub run_log_start: u64,
    /// Device types we can install onto: in bundle mode the boards the selected
    /// bundle ships U-Boot for, otherwise those from the image server's latest
    /// U-Boot build manifest. Empty until a catalog has been fetched.
    pub supported_device_types: Vec<String>,
    /// The lazily listed bundle hierarchy.
    pub catalog: Arc<CatalogCache>,
    /// The selected bundle with its manifest read; `None` until it resolves.
    pub bundle: Option<SelectedBundle>,
    /// Why the selected bundle could not be resolved, if it could not be.
    pub bundle_error: Option<String>,
    /// Whether this run only logs destructive steps (`--dry-run`). Copied from
    /// the config at construction and never changed; it lives here rather than
    /// being read from the config because the frontends render from a snapshot
    /// alone, and they use it to hide affordances that would be a lie in a dry
    /// run.
    pub dry_run: bool,
    /// How the selected UFS target's logical units compare to the Flipper
    /// provisioning scheme. `None` for a non-UFS target, or before the probe has
    /// finished.
    pub ufs: Option<crate::core::provision::Status>,
    /// The modal question waiting for an answer, if any.
    pub prompt: Option<Prompt>,
    /// The ways to an update source the installer can see: network links,
    /// the clock, removable media.
    pub connectivity: crate::core::connectivity::Connectivity,
    /// The operator chose to go on to the menus with no update source in
    /// sight, which closes the status window for good.
    pub source_gate_dismissed: bool,
}

impl AppState {
    /// The log lines after line `seq`, and how many lines past `seq` are no
    /// longer in the buffer to be returned.
    ///
    /// `seq` is a value of [`Self::log_seq`] seen earlier; `0` asks for
    /// everything still held. A `seq` from the future (another run's numbering)
    /// is treated as up to date.
    pub fn log_since(&self, seq: u64) -> (u64, &[String]) {
        let new = self.log_seq.saturating_sub(seq);
        let held = self.log.len() as u64;
        let dropped = new.saturating_sub(held);
        let start = (held - new.min(held)) as usize;
        (dropped, &self.log[start..])
    }

    /// The log of the current (or last) install, upload included, as far as
    /// the buffer still holds it.
    pub fn run_log(&self) -> &[String] {
        self.log_since(self.run_log_start).1
    }

    /// Whether the current selection is complete enough to start flashing.
    /// The base profile is always deployed, so no extra profile selection is
    /// required.
    pub fn can_install(&self) -> bool {
        !self.phase.is_busy() && self.selection_complete()
    }

    /// Whether the selection names everything an install needs, whatever the
    /// installer happens to be doing.
    pub fn selection_complete(&self) -> bool {
        self.selection.target_device.is_some()
            && self.selected_uboot().is_some()
            && self.selected_build().and_then(|b| b.base()).is_some()
    }

    /// Whether the machine can be rebooted from the UI.
    ///
    /// Only after a completed install: by then the target has been flushed and
    /// unmounted ([`crate::core::install`] does that on every exit path), so
    /// going down is safe. Never in a dry run — nothing was written, so offering
    /// it would imply the machine is ready to boot the new system.
    pub fn can_reboot(&self) -> bool {
        matches!(self.phase, Phase::Done) && !self.dry_run
    }

    /// Short label for the "Install" summary row shared by both frontends:
    /// "in progress" during a healthy run, "reprovision" when a run can be
    /// started but its UFS target has to be rewritten first (Install offers
    /// that), "ready" when a run can simply be started, else "incomplete" (a
    /// selection is still missing).
    pub fn install_status_label(&self) -> &'static str {
        match self.phase {
            Phase::Installing => "in progress",
            _ if self.can_install() && self.ufs_needs_reprovision() => "reprovision",
            _ if self.can_install() => "ready",
            _ => "incomplete",
        }
    }

    /// Whether there is anything to install from: in the bundle flow, a build
    /// listed by the update index or a bundle on removable media; in the
    /// custom flow, a U-Boot build to pick.
    pub fn has_source(&self) -> bool {
        match self.selection.mode {
            InstallMode::Bundle => {
                self.bundle.is_some()
                    || !self.catalog.local.items.is_empty()
                    || self.catalog.builds.values().any(|l| !l.items.is_empty())
            }
            InstallMode::Custom => !self.uboot_builds.is_empty(),
        }
    }

    /// Whether the frontends should show the status window: the installer is
    /// starting up, or looking for an update source, and has none yet.
    ///
    /// It is the first thing on screen, and it stays up through every search
    /// that runs while there is no source, including the one that selects a
    /// bundle: the menus come up once there is something in them to install,
    /// never with an empty selection that fills in a moment later. It gives way
    /// to an upload or an install, and stays closed once the operator has
    /// skipped it.
    pub fn awaiting_source(&self) -> bool {
        let waiting = match self.phase {
            Phase::Discovering | Phase::Searching => true,
            Phase::Ready => !self.has_source(),
            _ => false,
        };
        waiting && !self.source_gate_dismissed
    }

    /// Whether the selected target is a UFS device that the last probe found
    /// not matching the Flipper scheme.
    pub fn ufs_needs_reprovision(&self) -> bool {
        self.target()
            .filter(|d| d.kind == StorageKind::Ufs)
            .is_some_and(|d| self.ufs_unprovisioned(&d.path))
    }

    /// Whether the last UFS probe describes `disk` and found it not matching the
    /// Flipper scheme. `false` when nothing about `disk` is known.
    pub fn ufs_unprovisioned(&self, disk: &str) -> bool {
        self.ufs
            .as_ref()
            .is_some_and(|st| st.target.disk.as_deref() == Some(disk) && !st.is_provisioned())
    }

    /// The currently selected target device, if any.
    pub fn target(&self) -> Option<&StorageDevice> {
        let path = self.selection.target_device.as_deref()?;
        self.devices.iter().find(|d| d.path == path)
    }

    /// The currently selected U-Boot build: the one a bundle pins, or the one
    /// hand-picked from the image server.
    pub fn selected_uboot(&self) -> Option<&UbootBuild> {
        match self.selection.mode {
            InstallMode::Bundle => self.bundle.as_ref().map(|b| &b.uboot),
            InstallMode::Custom => {
                let id = self.selection.uboot.as_deref()?;
                self.uboot_builds.iter().find(|b| b.id == id)
            }
        }
    }

    /// The Falcon boot menu image this run would write: the one a bundle pins, or
    /// the one hand-picked from the image server.
    ///
    /// Falls back to the menu the selected U-Boot build carries in its own
    /// directory, which is how an origin publishing no `falcon-bootmenu/` listing
    /// — an older removable-media mirror, or a U-Boot build from before the split
    /// — still yields a menu.
    pub fn selected_boot_menu(&self) -> Option<ImageFile> {
        match self.selection.mode {
            InstallMode::Bundle => self.bundle.as_ref()?.boot_menu.clone(),
            InstallMode::Custom => match self.selection.boot_menu.as_deref() {
                Some(_) => self.selected_boot_menu_build()?.image(),
                None => self.selected_uboot()?.boot_menu.clone(),
            },
        }
    }

    /// The hand-picked Falcon boot menu build. [`InstallMode::Custom`] only: a
    /// bundle pins an image, not a build.
    pub fn selected_boot_menu_build(&self) -> Option<&ImageBuild> {
        if self.selection.mode != InstallMode::Custom {
            return None;
        }
        let id = self.selection.boot_menu.as_deref()?;
        self.boot_menu_builds.iter().find(|b| b.id == id)
    }

    /// Value for the boot menu status line: the hand-picked build if there is
    /// one, else what the image a bundle or a U-Boot build supplied says about
    /// itself — there being no build to name in that case.
    pub fn boot_menu_summary(&self) -> Option<String> {
        if self.selection.mode == InstallMode::Custom && self.selection.boot_menu.is_some() {
            return self.selected_boot_menu_build().map(|b| b.summary());
        }
        let image = self.selected_boot_menu()?;
        Some(format!(
            "{} ({})",
            human_bytes(image.size_bytes),
            image.source.label()
        ))
    }

    /// The Falcon recovery image this run would write: the one a bundle pins, or
    /// the one hand-picked from the image server.
    ///
    /// No fallback to the U-Boot build, unlike [`Self::selected_boot_menu`]: the
    /// builds that carry a recovery image of their own were never installed from,
    /// so there is no behaviour to preserve.
    pub fn selected_recovery(&self) -> Option<ImageFile> {
        match self.selection.mode {
            InstallMode::Bundle => self.bundle.as_ref()?.recovery.clone(),
            InstallMode::Custom => self.selected_recovery_build()?.image(),
        }
    }

    /// The hand-picked Falcon recovery build, the counterpart of
    /// [`Self::selected_boot_menu_build`].
    pub fn selected_recovery_build(&self) -> Option<&ImageBuild> {
        if self.selection.mode != InstallMode::Custom {
            return None;
        }
        let id = self.selection.recovery.as_deref()?;
        self.recovery_builds.iter().find(|b| b.id == id)
    }

    /// Value for the recovery status line, the counterpart of
    /// [`Self::boot_menu_summary`].
    pub fn recovery_summary(&self) -> Option<String> {
        if self.selection.mode == InstallMode::Custom && self.selection.recovery.is_some() {
            return self.selected_recovery_build().map(|b| b.summary());
        }
        let image = self.selected_recovery()?;
        Some(format!(
            "{} ({})",
            human_bytes(image.size_bytes),
            image.source.label()
        ))
    }

    /// The MCU firmware this run would upload: the image a bundle ships for the
    /// board's MCU build target, or the one hand-picked from the image server.
    ///
    /// `None` without an MCU the kernel can update, or without a target to pick
    /// an image by. Unlike the Falcon images this does not depend on the target
    /// device: the MCU is on the board, whatever the system is installed onto.
    pub fn selected_mcu_firmware(&self) -> Option<ImageFile> {
        self.mcu.as_ref()?.target.as_ref()?;
        match self.selection.mode {
            InstallMode::Bundle => self.bundle.as_ref()?.mcu_firmware.clone(),
            InstallMode::Custom => self.selected_mcu_build()?.image(),
        }
    }

    /// The hand-picked MCU firmware build, the counterpart of
    /// [`Self::selected_recovery_build`].
    pub fn selected_mcu_build(&self) -> Option<&ImageBuild> {
        if self.selection.mode != InstallMode::Custom {
            return None;
        }
        let id = self.selection.mcu.as_deref()?;
        self.mcu_builds.iter().find(|b| b.id == id)
    }

    /// Value for the MCU status line: the firmware the MCU runs now, and what
    /// this run would upload to it.
    pub fn mcu_summary(&self) -> Option<String> {
        let mcu = self.mcu.as_ref()?;
        let Some(target) = mcu.target.as_deref() else {
            return Some(format!("{}, unknown target: not updated", mcu.version));
        };
        let update = match (self.selected_mcu_build(), self.selected_mcu_firmware()) {
            (Some(build), _) => build.summary(),
            (None, Some(image)) => format!(
                "{} ({})",
                human_bytes(image.size_bytes),
                image.source.label()
            ),
            (None, None) => "not updated".to_string(),
        };
        Some(format!("{} ({target}) \u{2192} {update}", mcu.version))
    }

    /// The currently selected snapshot build: the one a bundle pins, or the one
    /// hand-picked from the image server.
    pub fn selected_build(&self) -> Option<&SnapshotBuild> {
        match self.selection.mode {
            InstallMode::Bundle => self.bundle.as_ref().map(|b| &b.build),
            InstallMode::Custom => {
                let id = self.selection.snapshot_build.as_deref()?;
                self.snapshot_builds.iter().find(|b| b.id == id)
            }
        }
    }

    /// Select every extra profile of the selected build, the default for a
    /// freshly picked one. Leaves the selection empty while its profiles are
    /// still unknown.
    pub fn select_all_profiles(&mut self) {
        self.selection.profiles = self
            .selected_build()
            .map(|b| b.extra_profiles().map(|p| p.name.clone()).collect())
            .unwrap_or_default();
    }

    /// The selected bundle's [`BundleRef`], if the selection names one.
    pub fn selected_bundle_ref(&self) -> Option<&BundleRef> {
        self.bundle_ref_by_id(self.selection.bundle.as_deref()?)
    }

    /// Find a listed bundle by id, across every level that has been listed
    /// (including the local ones).
    pub fn bundle_ref_by_id(&self, id: &str) -> Option<&BundleRef> {
        self.catalog
            .builds
            .values()
            .chain(std::iter::once(&self.catalog.local))
            .flat_map(|l| l.items.iter())
            .find(|b| b.id == id)
    }

    /// Value for the "Source" summary row.
    pub fn source_label(&self) -> String {
        match self.selection.mode {
            InstallMode::Custom => "custom".to_string(),
            InstallMode::Bundle => match (&self.bundle, &self.bundle_error) {
                (Some(b), _) => b.label(),
                (None, Some(_)) => "unavailable".to_string(),
                (None, None) => match self.selected_bundle_ref() {
                    Some(r) => format!("{}\u{2026}", r.dir),
                    None => "(select)".to_string(),
                },
            },
        }
    }
}

/// Format an ISO-8601 mtime (`2026-07-16T08:43:24.511000+00:00`) as a short
/// local-ish `YYYY-MM-DD HH:MM`. Falls back to the raw string on anything odd.
pub fn human_time(mtime: &str) -> String {
    match mtime.split_once('T') {
        Some((date, rest)) => match rest.get(0..5) {
            Some(hm) if hm.len() == 5 => format!("{date} {hm}"),
            _ => date.to_string(),
        },
        None => mtime.to_string(),
    }
}

/// Format a build's `build` + `sourcestamps` sections for the details popup.
/// `None` means the manifest hasn't been fetched yet.
pub fn format_details(details: Option<&BuildDetails>) -> String {
    let d = match details {
        None => return "Loading\u{2026}".to_string(),
        Some(d) => d,
    };

    let b = &d.build;
    let mut out = match (b.number, b.builder.is_empty()) {
        (Some(n), false) => format!("Build #{n} ({})", b.builder),
        (Some(n), true) => format!("Build #{n}"),
        (None, false) => format!("Build ({})", b.builder),
        (None, true) => "Build".to_string(),
    };
    if !b.timestamp.is_empty() {
        out.push_str(&format!("\n  {}", human_time(&b.timestamp)));
    }
    if !b.url.is_empty() {
        out.push_str(&format!("\n  {}", b.url));
    }
    for s in &d.sourcestamps {
        out.push_str(&format!(
            "\n\n{}\n  branch: {}\n  rev: {}\n  {}",
            s.codebase, s.branch, s.revision, s.repository
        ));
    }
    out
}

/// Format a byte count using binary (GiB/MiB) units.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reboot_is_offered_only_after_a_real_install_completed() {
        let done = AppState {
            phase: Phase::Done,
            ..AppState::default()
        };
        assert!(done.can_reboot());

        // A dry run wrote nothing, so there is nothing to boot into.
        assert!(!AppState {
            dry_run: true,
            ..done.clone()
        }
        .can_reboot());

        for phase in [
            Phase::Discovering,
            Phase::Ready,
            Phase::Installing,
            Phase::Failed("boom".to_string()),
        ] {
            let state = AppState {
                phase,
                ..AppState::default()
            };
            assert!(!state.can_reboot(), "{}", state.phase.label());
        }
    }

    fn falcon_image(location: &str, size: u64) -> ImageFile {
        ImageFile {
            location: location.to_string(),
            source: Source::Server,
            size_bytes: size,
            sha256: None,
        }
    }

    fn uboot_carrying(menu: Option<ImageFile>) -> UbootBuild {
        UbootBuild {
            id: "u".into(),
            label: "u".into(),
            mtime: String::new(),
            image_location: "https://i.invalid/u/flipper-one/u-boot-rockchip.bin".into(),
            manifest_location: "https://i.invalid/u/manifest.json".into(),
            source: Source::Server,
            size_bytes: 10,
            sha256: None,
            details: None,
            boot_menu: menu,
            loaded: true,
        }
    }

    #[test]
    fn the_boot_menu_listing_wins_over_the_one_inside_a_uboot_build() {
        let in_tree = falcon_image("https://i.invalid/u/flipper-one/bootmenu-falcon.itb", 40);
        let listed = ImageBuild {
            id: "m".into(),
            label: "m".into(),
            mtime: String::new(),
            image_location: "https://i.invalid/falcon-bootmenu/m/flipper-one/bootmenu-falcon.itb"
                .into(),
            manifest_location: "https://i.invalid/falcon-bootmenu/m/manifest.json".into(),
            source: Source::Server,
            size_bytes: 19,
            sha256: None,
            details: None,
            loaded: true,
        };
        let mut state = AppState {
            uboot_builds: vec![uboot_carrying(Some(in_tree))],
            boot_menu_builds: vec![listed.clone()],
            selection: Selection {
                mode: InstallMode::Custom,
                uboot: Some("u".to_string()),
                boot_menu: Some("m".to_string()),
                ..Selection::default()
            },
            ..AppState::default()
        };
        let picked = state.selected_boot_menu().expect("a menu");
        assert_eq!(picked.location, listed.image_location);
        assert_eq!(picked.size_bytes, 19);
        assert_eq!(
            state.selected_boot_menu_build().map(|b| b.id.as_str()),
            Some("m")
        );

        // With no listing to pick from, the menu the U-Boot build carries is what
        // an origin publishing none still yields — with no build behind it.
        state.boot_menu_builds.clear();
        state.selection.boot_menu = None;
        assert_eq!(state.selected_boot_menu().expect("a menu").size_bytes, 40);
        assert!(state.selected_boot_menu_build().is_none());

        // A U-Boot build carrying none either leaves the loader partition empty.
        state.uboot_builds = vec![uboot_carrying(None)];
        assert!(state.selected_boot_menu().is_none());
    }

    #[test]
    fn the_recovery_image_comes_only_from_its_own_listing() {
        // No fallback to the U-Boot build, unlike the boot menu: a build carrying
        // `recovery-falcon.itb` of its own was never installed from, so picking it
        // up now would start writing an image this installer has never written.
        let listed = ImageBuild {
            id: "r".into(),
            label: "r".into(),
            mtime: String::new(),
            image_location: "https://i.invalid/falcon-recovery/r/flipper-one/recovery-falcon.itb"
                .into(),
            manifest_location: "https://i.invalid/falcon-recovery/r/manifest.json".into(),
            source: Source::Server,
            size_bytes: 45,
            sha256: None,
            details: None,
            loaded: true,
        };
        let mut state = AppState {
            uboot_builds: vec![uboot_carrying(Some(falcon_image("u/menu.itb", 40)))],
            recovery_builds: vec![listed.clone()],
            selection: Selection {
                mode: InstallMode::Custom,
                uboot: Some("u".to_string()),
                recovery: Some("r".to_string()),
                ..Selection::default()
            },
            ..AppState::default()
        };
        let picked = state.selected_recovery().expect("a recovery image");
        assert_eq!(picked.location, listed.image_location);
        assert_eq!(picked.size_bytes, 45);
        assert_eq!(
            state.selected_recovery_build().map(|b| b.id.as_str()),
            Some("r")
        );

        // A bundle pins images, never builds.
        state.selection.mode = InstallMode::Bundle;
        assert!(state.selected_recovery_build().is_none());
        state.selection.mode = InstallMode::Custom;

        state.recovery_builds.clear();
        state.selection.recovery = None;
        assert!(state.selected_recovery().is_none());
    }

    #[test]
    fn the_mcu_firmware_needs_a_target_to_be_picked_by() {
        let listed = ImageBuild {
            id: "mcu=504fac3/".into(),
            label: "mcu 504fac3".into(),
            mtime: String::new(),
            image_location: "https://i.invalid/mcu-firmware/mcu=504fac3/f1/\
                             flipperone-mcu-firmware.uf2"
                .into(),
            manifest_location: "https://i.invalid/mcu-firmware/mcu=504fac3/manifest.json".into(),
            source: Source::Server,
            size_bytes: 964096,
            sha256: None,
            details: None,
            loaded: true,
        };
        let mut state = AppState {
            mcu: Some(McuInfo {
                target: Some("f1".into()),
                version: "0.1.0".into(),
            }),
            mcu_builds: vec![listed.clone()],
            selection: Selection {
                mode: InstallMode::Custom,
                mcu: Some(listed.id.clone()),
                ..Selection::default()
            },
            ..AppState::default()
        };
        let picked = state.selected_mcu_firmware().expect("an MCU image");
        assert_eq!(picked.location, listed.image_location);
        // The status line names the picked build, after what the MCU runs now.
        let summary = state.mcu_summary().expect("a summary");
        assert!(
            summary.starts_with("0.1.0 (f1) \u{2192} mcu 504fac3 ("),
            "{summary}"
        );

        // A revision the kernel does not know leaves nothing to pick by, even with
        // a build selected.
        state.mcu.as_mut().unwrap().target = None;
        assert!(state.selected_mcu_firmware().is_none());
        assert_eq!(
            state.mcu_summary().as_deref(),
            Some("0.1.0, unknown target: not updated")
        );
        // And without the update interface there is no MCU to speak of.
        state.mcu = None;
        assert!(state.selected_mcu_firmware().is_none());
        assert!(state.mcu_summary().is_none());
    }

    #[test]
    fn a_boot_menu_build_offers_nothing_until_its_manifest_is_read() {
        // The size and digest the install verifies against arrive with the
        // manifest, so an unloaded build must not be installed from.
        let build = ImageBuild {
            id: "m".into(),
            label: "m".into(),
            mtime: String::new(),
            image_location: "https://i.invalid/m/flipper-one/bootmenu-falcon.itb".into(),
            manifest_location: "https://i.invalid/m/manifest.json".into(),
            source: Source::Server,
            size_bytes: 0,
            sha256: None,
            details: None,
            loaded: false,
        };
        assert!(build.image().is_none());
        assert!(ImageBuild {
            loaded: true,
            ..build
        }
        .image()
        .is_some());
    }

    #[test]
    fn removable_media_is_what_an_operator_can_pull_out() {
        // An SD card is removable *and* a legal target — it just should not be
        // the one picked automatically.
        assert!(StorageKind::SdCard.is_removable());
        assert!(StorageKind::SdCard.boot_rom_capable());
        assert!(StorageKind::Usb.is_removable());

        for kind in [StorageKind::Emmc, StorageKind::Ufs, StorageKind::Other] {
            assert!(!kind.is_removable(), "{}", kind.as_str());
        }
    }
}
