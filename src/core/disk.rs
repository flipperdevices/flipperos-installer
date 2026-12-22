//! Disk information and whole-disk erasure.
//!
//! [`crate::core::storage`] enumerates the whole disks the RK3576 boot ROM can
//! boot from. This module reads the rest of what the system knows about one of
//! them: model, size, partitions, and the filesystem on each partition. sysfs
//! and `/proc/mounts` are the primary sources; when udev has not run (a BusyBox
//! initramfs) a filesystem that is neither mounted nor in the udev database is
//! still recognised from its on-disk signature.
//!
//! Erasing is deliberately narrow. Only a whole disk that discovery found and
//! that the boot ROM can boot from (UFS, eMMC, SD) can be erased, and only by
//! its exact device node. The operator confirms first; see
//! [`Controller::request_erase`](crate::core::Controller::request_erase) and
//! [`Controller::erase_disk`](crate::core::Controller::erase_disk). [`erase`]
//! then discards the whole device with `blkdiscard`, the same step an
//! installation starts with, after checking the disk is still the one discovery
//! saw and that nothing else is using it.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::core::controller::{Config, Controller};
use crate::core::install;
use crate::core::model::{human_bytes, StorageDevice, StorageKind};
use crate::core::{removable, storage};

/// Linux reports sizes and offsets in 512-byte sectors in sysfs.
const SECTOR_SIZE: u64 = 512;

/// Bytes read from a device node when probing for a filesystem signature: the
/// btrfs superblock magic sits at 0x10040, the highest offset checked.
const PROBE_LEN: usize = 0x10060;

/// Where [`inspect`] reads from. Defaults to the running system; tests point it
/// at a scratch directory.
#[derive(Clone, Debug)]
pub struct Env {
    /// `/sys/block`.
    pub sys_block: PathBuf,
    /// `/proc/mounts`.
    pub mounts: PathBuf,
    /// `/run/udev/data`.
    pub udev_data: PathBuf,
    /// Whether block device nodes may be opened (read-only) to look for a
    /// filesystem signature.
    pub probe_nodes: bool,
}

impl Default for Env {
    fn default() -> Self {
        Self {
            sys_block: PathBuf::from("/sys/block"),
            mounts: PathBuf::from("/proc/mounts"),
            udev_data: PathBuf::from("/run/udev/data"),
            probe_nodes: true,
        }
    }
}

/// One partition of a whole disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionInfo {
    /// Device node, e.g. `/dev/sda1`.
    pub path: String,
    /// Partition number as the kernel numbers it.
    pub number: u64,
    /// First byte on the disk.
    pub start_bytes: u64,
    pub size_bytes: u64,
    /// Filesystem type, e.g. `ext4` or `btrfs`, when one was recognised.
    pub filesystem: Option<String>,
    /// Filesystem label, when one is known.
    pub label: Option<String>,
    /// Where it is mounted, when it is.
    pub mountpoint: Option<String>,
}

/// What is known about one whole disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskInfo {
    pub path: String,
    pub kind: StorageKind,
    pub model: String,
    pub vendor: Option<String>,
    pub size_bytes: u64,
    pub logical_block_size: u64,
    /// Whether the media is removable, derived from the class like
    /// [`StorageDevice::removable`].
    pub removable: bool,
    pub read_only: bool,
    /// Filesystem on the whole disk, for media formatted without a partition
    /// table (a "superfloppy").
    pub filesystem: Option<String>,
    pub label: Option<String>,
    pub mountpoint: Option<String>,
    pub partitions: Vec<PartitionInfo>,
}

impl DiskInfo {
    /// `(text, detail)` rows for a menu level showing this disk: one per fact,
    /// then one per partition.
    pub fn rows(&self) -> Vec<(String, String)> {
        let mut rows = vec![
            (
                "Kind".to_string(),
                format!(
                    "{} {}",
                    self.kind.as_str(),
                    if self.removable {
                        "(removable)"
                    } else {
                        "(fixed)"
                    }
                ),
            ),
            ("Model".to_string(), self.full_model()),
            ("Size".to_string(), human_bytes(self.size_bytes)),
            (
                "Sector size".to_string(),
                format!("{} B", self.logical_block_size),
            ),
        ];
        if self.read_only {
            rows.push(("Read-only".to_string(), "yes".to_string()));
        }
        if let Some(fs) = &self.filesystem {
            rows.push((
                "Filesystem".to_string(),
                describe_fs(fs, self.label.as_deref(), self.mountpoint.as_deref()),
            ));
        }
        rows.push(("Partitions".to_string(), self.partitions.len().to_string()));
        for p in &self.partitions {
            let detail = match &p.filesystem {
                Some(fs) => describe_fs(fs, p.label.as_deref(), p.mountpoint.as_deref()),
                None => "no filesystem".to_string(),
            };
            rows.push((format!("{}  {}", p.path, human_bytes(p.size_bytes)), detail));
        }
        rows
    }

    /// Vendor and model, without repeating the vendor when the model already
    /// starts with it.
    pub fn full_model(&self) -> String {
        match &self.vendor {
            Some(v) if !v.is_empty() && !self.model.starts_with(v.as_str()) => {
                format!("{v} {}", self.model)
            }
            _ => self.model.clone(),
        }
    }
}

fn describe_fs(fs: &str, label: Option<&str>, mountpoint: Option<&str>) -> String {
    let mut out = fs.to_string();
    if let Some(label) = label.filter(|l| !l.is_empty()) {
        out.push_str(&format!(", label \"{label}\""));
    }
    if let Some(mountpoint) = mountpoint {
        out.push_str(&format!(", mounted at {mountpoint}"));
    }
    out
}

/// Read the layout of `device` (a whole disk discovery found).
///
/// Fails when the device is not in sysfs or its size cannot be read, so a
/// caller never shows an empty partition list as if the disk had none.
pub fn inspect(device: &StorageDevice, env: &Env) -> Result<DiskInfo, String> {
    let name = block_name(&device.path)?;
    let sysdir = env.sys_block.join(name);
    if !sysdir.is_dir() {
        return Err(format!(
            "{} is not in sysfs ({}), so its layout cannot be read",
            device.path,
            sysdir.display()
        ));
    }
    let sectors = read_u64(&sysdir.join("size"))
        .ok_or_else(|| format!("cannot read the size of {} from sysfs", device.path))?;
    let size_bytes = sectors * SECTOR_SIZE;
    let logical_block_size =
        read_u64(&sysdir.join("queue/logical_block_size")).unwrap_or(device.logical_block_size);
    let read_only = read_u64(&sysdir.join("ro")).unwrap_or(0) == 1;
    let model = read_trimmed(&sysdir.join("device/model"))
        .or_else(|| read_trimmed(&sysdir.join("device/name")))
        .unwrap_or_else(|| device.model.clone());
    let vendor = read_trimmed(&sysdir.join("device/vendor"));

    let mounts = fs::read_to_string(&env.mounts)
        .map(|text| parse_mounts(&text))
        .unwrap_or_default();

    let whole = fs_details(env, &sysdir, &device.path, &mounts);

    let mut found: Vec<(u64, PartitionInfo)> = Vec::new();
    if let Ok(entries) = fs::read_dir(&sysdir) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.join("partition").is_file() {
                continue;
            }
            let child = entry.file_name().to_string_lossy().into_owned();
            let number = read_u64(&dir.join("partition")).unwrap_or(0);
            let start_bytes = read_u64(&dir.join("start")).unwrap_or(0) * SECTOR_SIZE;
            let size_bytes = read_u64(&dir.join("size")).unwrap_or(0) * SECTOR_SIZE;
            let path = format!("/dev/{child}");
            let fs = fs_details(env, &dir, &path, &mounts);
            found.push((
                number,
                PartitionInfo {
                    path,
                    number,
                    start_bytes,
                    size_bytes,
                    filesystem: fs.filesystem,
                    label: fs.label,
                    mountpoint: fs.mountpoint,
                },
            ));
        }
    }
    found.sort_by_key(|(number, _)| *number);

    Ok(DiskInfo {
        path: device.path.clone(),
        kind: device.kind,
        model,
        vendor,
        size_bytes,
        logical_block_size,
        removable: device.removable,
        read_only,
        filesystem: whole.filesystem,
        label: whole.label,
        mountpoint: whole.mountpoint,
        partitions: found.into_iter().map(|(_, p)| p).collect(),
    })
}

/// The sysfs directory name of a whole-disk node (`/dev/sda` -> `sda`).
///
/// Rejects anything that is not a plain name directly under `/dev`, so a path
/// can never step out of `/sys/block`.
fn block_name(disk: &str) -> Result<&str, String> {
    let name = disk
        .strip_prefix("/dev/")
        .ok_or_else(|| format!("{disk} is not a /dev node"))?;
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("{disk} is not a valid device node"));
    }
    Ok(name)
}

struct FsDetails {
    filesystem: Option<String>,
    label: Option<String>,
    mountpoint: Option<String>,
}

/// Identify the filesystem on `node`: from the mount table if it is mounted,
/// else from its on-disk signature, else from the udev database.
fn fs_details(env: &Env, sysdir: &Path, node: &str, mounts: &[MountEntry]) -> FsDetails {
    let mounted = mounts.iter().find(|m| m.device == node);
    let (udev_fs, udev_label) = read_udev_db(env, sysdir);
    let probed = if env.probe_nodes {
        probe_node(node)
    } else {
        None
    };
    let filesystem = mounted.map(|m| m.fstype.clone()).or(probed).or(udev_fs);
    FsDetails {
        filesystem,
        label: udev_label,
        mountpoint: mounted.map(|m| m.mountpoint.clone()),
    }
}

/// One block-device-backed entry of `/proc/mounts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountEntry {
    pub device: String,
    pub mountpoint: String,
    pub fstype: String,
}

/// Parse `/proc/mounts`, keeping only block devices under `/dev`.
pub fn parse_mounts(text: &str) -> Vec<MountEntry> {
    text.lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let device = cols.next()?;
            let mountpoint = cols.next()?;
            let fstype = cols.next()?;
            if !device.starts_with("/dev/") {
                return None;
            }
            Some(MountEntry {
                device: device.to_string(),
                mountpoint: unescape_mount(mountpoint),
                fstype: fstype.to_string(),
            })
        })
        .collect()
}

/// Decode the octal escapes `/proc/mounts` writes for spaces and control
/// characters.
fn unescape_mount(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

/// Read `ID_FS_TYPE` and the label from a udev database entry.
///
/// The format is one `KEY=VALUE` per line (`/run/udev/data/b8:1`). A missing or
/// empty value means udev does not know that fact.
pub fn parse_udev_data(text: &str) -> (Option<String>, Option<String>) {
    let mut fs_type = None;
    let mut label = None;
    let mut label_enc = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        // Property lines carry an `E:` prefix (`E:ID_FS_TYPE=ext4`).
        let key = key.strip_prefix("E:").unwrap_or(key);
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key {
            "ID_FS_TYPE" => fs_type = Some(value.to_string()),
            "ID_FS_LABEL" => label = Some(value.to_string()),
            "ID_FS_LABEL_ENC" => label_enc = Some(value.to_string()),
            _ => {}
        }
    }
    (fs_type, label.or(label_enc))
}

fn read_udev_db(env: &Env, sysdir: &Path) -> (Option<String>, Option<String>) {
    let Some(dev) = read_trimmed(&sysdir.join("dev")) else {
        return (None, None);
    };
    let Ok(text) = fs::read_to_string(env.udev_data.join(format!("b{dev}"))) else {
        return (None, None);
    };
    parse_udev_data(&text)
}

/// Read the start of a block device (read-only) and identify its filesystem
/// from the signature, if it has a known one.
fn probe_node(node: &str) -> Option<String> {
    let mut file = File::open(node).ok()?;
    let mut buf = vec![0u8; PROBE_LEN];
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => break,
        }
    }
    buf.truncate(filled);
    filesystem_from_signature(&buf).map(str::to_string)
}

/// Recognise a filesystem from the first [`PROBE_LEN`] bytes of a device.
///
/// Only signatures that are fixed and unambiguous at a known offset are
/// checked. Anything else returns `None`; an unknown filesystem is reported as
/// "no filesystem" rather than guessed at.
pub fn filesystem_from_signature(buf: &[u8]) -> Option<&'static str> {
    if buf.starts_with(b"LUKS\xba\xbe") {
        return Some("crypto_LUKS");
    }
    if buf.starts_with(b"XFSB") {
        return Some("xfs");
    }
    if at(buf, 3, 8) == Some(b"EXFAT   ") {
        return Some("exfat");
    }
    if at(buf, 3, 8) == Some(b"NTFS    ") {
        return Some("ntfs");
    }
    if at(buf, 0x36, 8) == Some(b"FAT12   ")
        || at(buf, 0x36, 8) == Some(b"FAT16   ")
        || at(buf, 0x52, 8) == Some(b"FAT32   ")
    {
        return Some("vfat");
    }
    // ext2/3/4 superblock at offset 1024: s_magic 0xEF53 at +0x38,
    // s_feature_compat at +0x5C, s_feature_incompat at +0x60,
    // s_feature_ro_compat at +0x64.
    if let Some(magic) = at(buf, 0x438, 2) {
        if u16::from_le_bytes([magic[0], magic[1]]) == 0xEF53 {
            let compat = le_u32(buf, 0x45C).unwrap_or(0);
            let incompat = le_u32(buf, 0x460).unwrap_or(0);
            let ro_compat = le_u32(buf, 0x464).unwrap_or(0);
            let ext4 = incompat & (0x40 | 0x80 | 0x200) != 0
                || ro_compat & (0x8 | 0x40 | 0x100 | 0x200 | 0x400) != 0;
            if ext4 {
                return Some("ext4");
            }
            if compat & 0x4 != 0 {
                return Some("ext3");
            }
            return Some("ext2");
        }
    }
    if at(buf, 0x10040, 8) == Some(b"_BHRfS_M") {
        return Some("btrfs");
    }
    if le_u32(buf, 0x400) == Some(0xF2F5_2010) {
        return Some("f2fs");
    }
    // Linux swap header: the last 10 bytes of the first page (4 KiB or 16 KiB
    // pages on the boards this runs on).
    for end in [4096usize, 16384] {
        if let Some(sig) = at(buf, end - 10, 10) {
            if sig == b"SWAPSPACE2" || sig == b"SWAP-SPACE" {
                return Some("swap");
            }
        }
    }
    None
}

fn at(buf: &[u8], offset: usize, len: usize) -> Option<&[u8]> {
    buf.get(offset..offset.checked_add(len)?)
}

fn le_u32(buf: &[u8], offset: usize) -> Option<u32> {
    let b = at(buf, offset, 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_u64(path: &Path) -> Option<u64> {
    read_trimmed(path)?.parse().ok()
}

fn read_trimmed(path: &Path) -> Option<String> {
    let s = fs::read_to_string(path).ok()?;
    let s = s.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

// --- erasing ----------------------------------------------------------------

/// Resolve `disk` to one of `devices` that may be erased: a whole disk
/// discovery found and the boot ROM can boot from.
///
/// Only the exact paths in `devices` are accepted. Anything else, including a
/// partition node or a path the caller made up, is refused rather than
/// resolved to some disk nearby.
pub fn erasable_device<'a>(
    devices: &'a [StorageDevice],
    disk: &str,
) -> Result<&'a StorageDevice, String> {
    let Some(device) = devices.iter().find(|d| d.path == disk) else {
        return Err(format!(
            "{disk} is not a storage device this installer found"
        ));
    };
    if !device.boot_rom_capable() {
        return Err(format!(
            "{disk} ({}) cannot be erased; only eMMC, SD and UFS devices can",
            device.kind.as_str()
        ));
    }
    Ok(device)
}

/// Check that `device` is still the whole disk discovery saw: present at the
/// same path with the same kind, model and size.
///
/// A device node can outlive the medium it named: a card pulled out and swapped
/// for another, or a UFS device replaced by one that took over `/dev/sda`.
/// Erasing by path alone would then wipe a disk nobody confirmed.
pub fn verify_unchanged(device: &StorageDevice, current: &[StorageDevice]) -> Result<(), String> {
    match current.iter().find(|d| d.path == device.path) {
        None => Err(format!(
            "{} is no longer present; scan storage again",
            device.path
        )),
        Some(now)
            if now.kind != device.kind
                || now.model != device.model
                || now.size_bytes != device.size_bytes =>
        {
            Err(format!(
                "{} changed since it was discovered (was {} {} {}, now {} {} {}); \
                 scan storage again",
                device.path,
                device.kind.as_str(),
                device.model.trim(),
                human_bytes(device.size_bytes),
                now.kind.as_str(),
                now.model.trim(),
                human_bytes(now.size_bytes),
            ))
        }
        Some(_) => Ok(()),
    }
}

/// Erase one whole storage device, the way an installation begins: discard all
/// of it with `blkdiscard -f`, then let the kernel drop the stale partition
/// table.
///
/// Only the installer's own read-only media mounts are unmounted; anything else
/// holding the disk makes this refuse. The disk must still be the one discovery
/// found (see [`verify_unchanged`]). In dry-run nothing is executed.
pub fn erase(cfg: &Config, ctrl: &Controller, device: &StorageDevice) -> Result<(), String> {
    if !device.boot_rom_capable() {
        return Err(format!(
            "{} ({}) cannot be erased",
            device.path,
            device.kind.as_str()
        ));
    }
    verify_unchanged(device, &storage::enumerate(0))?;
    // Our own read-only media mounts would otherwise make the target look busy,
    // and must be released before the kernel can claim the disk.
    removable::unmount_ours(Some(&device.path));
    let in_use = storage::device_in_use(&device.path);
    if !in_use.is_empty() {
        let detail = in_use.join("; ");
        // In dry-run nothing is written, so warn but let the flow proceed; a
        // real run refuses outright, as an install does.
        if cfg.dry_run {
            ctrl.log(format!(
                "[dry-run] warning: {} is in use ({detail}); a real run would refuse it",
                device.path
            ));
        } else {
            return Err(format!("{} is in use: {detail}", device.path));
        }
    }
    install::wait_for_exclusive_access(cfg, ctrl, &device.path);
    let result = install::exec(
        cfg,
        ctrl,
        Command::new("blkdiscard").arg("-f").arg(&device.path),
    );
    if result.is_ok() && !cfg.dry_run {
        // Best effort: the discarded table is gone, and this drops the stale
        // partition devices the kernel still lists.
        install::exec(cfg, ctrl, Command::new("partprobe").arg(&device.path)).ok();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(path: &str, kind: StorageKind) -> StorageDevice {
        StorageDevice {
            path: path.into(),
            kind,
            model: "TESTMODEL".into(),
            size_bytes: 64 << 30,
            removable: kind.is_removable(),
            logical_block_size: 512,
        }
    }

    /// A scratch directory that removes itself, with an [`Env`] pointing at it.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("flipperos-disk-{name}"));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("sys/block")).unwrap();
            fs::create_dir_all(dir.join("proc")).unwrap();
            fs::create_dir_all(dir.join("run/udev/data")).unwrap();
            Self(dir)
        }

        fn env(&self) -> Env {
            Env {
                sys_block: self.0.join("sys/block"),
                mounts: self.0.join("proc/mounts"),
                udev_data: self.0.join("run/udev/data"),
                probe_nodes: false,
            }
        }

        fn write(&self, rel: &str, content: &str) {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn only_plain_dev_nodes_are_accepted() {
        assert_eq!(block_name("/dev/sda").unwrap(), "sda");
        assert_eq!(block_name("/dev/mmcblk0").unwrap(), "mmcblk0");
        for bad in [
            "sda",
            "/dev/",
            "/dev/..",
            "/dev/../etc/passwd",
            "/dev/sda/1",
            "/dev/sda;rm",
            "/dev/sd a",
        ] {
            assert!(block_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_disk_is_read_from_sysfs_with_its_partitions_and_filesystems() {
        let dir = Scratch::new("inspect");
        // /dev/sda: 1 GiB, 4096-byte sectors, read-only, vendor and model.
        dir.write("sys/block/sda/size", "2097152\n");
        dir.write("sys/block/sda/queue/logical_block_size", "4096\n");
        dir.write("sys/block/sda/ro", "0\n");
        dir.write("sys/block/sda/device/vendor", "BIWIN   \n");
        dir.write("sys/block/sda/device/model", "BWU2A0526B128G\n");
        dir.write("sys/block/sda/dev", "8:0\n");
        // Partition 2 listed before partition 1 on disk; sysfs order is not
        // partition order.
        dir.write("sys/block/sda/sda2/partition", "2\n");
        dir.write("sys/block/sda/sda2/start", "2048\n");
        dir.write("sys/block/sda/sda2/size", "2097152\n");
        dir.write("sys/block/sda/sda2/dev", "8:2\n");
        dir.write("sys/block/sda/sda1/partition", "1\n");
        dir.write("sys/block/sda/sda1/start", "64\n");
        dir.write("sys/block/sda/sda1/size", "1984\n");
        dir.write("sys/block/sda/sda1/dev", "8:1\n");
        // sda1 is only in the udev database; sda2 is mounted.
        dir.write(
            "run/udev/data/b8:1",
            "E:ID_FS_TYPE=ext4\nE:ID_FS_LABEL=FLIPPER\n",
        );
        dir.write(
            "proc/mounts",
            "/dev/sda2 /run/flipperos-media/sda2 btrfs ro,noatime 0 0\n\
             tmpfs /run tmpfs rw 0 0\n",
        );

        let dev = device("/dev/sda", StorageKind::Ufs);
        let info = inspect(&dev, &dir.env()).unwrap();
        assert_eq!(info.path, "/dev/sda");
        assert_eq!(info.kind, StorageKind::Ufs);
        assert_eq!(info.vendor.as_deref(), Some("BIWIN"));
        assert_eq!(info.model, "BWU2A0526B128G");
        assert_eq!(info.full_model(), "BIWIN BWU2A0526B128G");
        assert_eq!(info.size_bytes, 1 << 30);
        assert_eq!(info.logical_block_size, 4096);
        assert!(!info.read_only);
        assert_eq!(info.partitions.len(), 2);

        let p1 = &info.partitions[0];
        assert_eq!(p1.path, "/dev/sda1");
        assert_eq!(p1.number, 1);
        assert_eq!(p1.start_bytes, 64 * 512);
        assert_eq!(p1.size_bytes, 1984 * 512);
        assert_eq!(p1.filesystem.as_deref(), Some("ext4"));
        assert_eq!(p1.label.as_deref(), Some("FLIPPER"));
        assert_eq!(p1.mountpoint, None);

        let p2 = &info.partitions[1];
        assert_eq!(p2.path, "/dev/sda2");
        assert_eq!(p2.size_bytes, 1 << 30);
        assert_eq!(p2.filesystem.as_deref(), Some("btrfs"));
        assert_eq!(p2.mountpoint.as_deref(), Some("/run/flipperos-media/sda2"));

        let rows = info.rows();
        let texts: Vec<&str> = rows.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(
            &texts[..4],
            &["Kind", "Model", "Size", "Sector size"],
            "{rows:?}"
        );
        assert_eq!(rows[1].1, "BIWIN BWU2A0526B128G");
        assert!(rows.iter().any(|(t, d)| t == "Partitions" && d == "2"));
        assert!(rows
            .iter()
            .any(|(t, d)| t.starts_with("/dev/sda1") && d.contains("ext4, label \"FLIPPER\"")));
        assert!(rows.iter().any(|(t, d)| t.starts_with("/dev/sda2")
            && d.contains("btrfs, mounted at /run/flipperos-media/sda2")));
    }

    #[test]
    fn a_disk_without_a_partition_table_shows_its_whole_disk_filesystem() {
        let dir = Scratch::new("superfloppy");
        dir.write("sys/block/mmcblk0/size", "2048\n");
        dir.write("sys/block/mmcblk0/ro", "1\n");
        dir.write("sys/block/mmcblk0/device/name", "SD32G\n");
        dir.write("sys/block/mmcblk0/dev", "179:0\n");
        dir.write(
            "run/udev/data/b179:0",
            "ID_FS_TYPE=vfat\nID_FS_LABEL=CARD\n",
        );
        let dev = device("/dev/mmcblk0", StorageKind::SdCard);
        let info = inspect(&dev, &dir.env()).unwrap();
        assert!(info.partitions.is_empty());
        assert_eq!(info.filesystem.as_deref(), Some("vfat"));
        assert_eq!(info.label.as_deref(), Some("CARD"));
        assert!(info.removable);
        assert!(info.read_only);
        let rows = info.rows();
        assert!(rows.iter().any(|(t, d)| t == "Read-only" && d == "yes"));
        assert!(rows
            .iter()
            .any(|(t, d)| t == "Filesystem" && d.contains("vfat, label \"CARD\"")));
        assert!(rows.iter().any(|(t, d)| t == "Partitions" && d == "0"));
    }

    #[test]
    fn an_unknown_or_missing_disk_is_an_error_not_an_empty_disk() {
        let dir = Scratch::new("missing");
        let dev = device("/dev/sdz", StorageKind::Ufs);
        let err = inspect(&dev, &dir.env()).unwrap_err();
        assert!(err.contains("is not in sysfs"), "{err}");

        // Present in sysfs but without a readable size: also an error.
        fs::create_dir_all(dir.0.join("sys/block/sdz")).unwrap();
        let err = inspect(&dev, &dir.env()).unwrap_err();
        assert!(err.contains("cannot read the size"), "{err}");

        let err = inspect(&device("/dev/../sda", StorageKind::Ufs), &dir.env()).unwrap_err();
        assert!(err.contains("not a valid device node"), "{err}");
    }

    #[test]
    fn mounts_keep_block_devices_and_decode_escapes() {
        let mounts = "\
/dev/sda1 /run/flipperos-media/sda1 exfat ro 0 0
proc /proc proc rw 0 0
/dev/mmcblk0p1 /media/My\\040Card vfat ro 0 0
";
        let parsed = parse_mounts(mounts);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].device, "/dev/sda1");
        assert_eq!(parsed[0].fstype, "exfat");
        assert_eq!(parsed[1].mountpoint, "/media/My Card");
        assert_eq!(parsed[1].fstype, "vfat");
    }

    #[test]
    fn udev_data_gives_the_type_and_label_only_when_set() {
        let (fs, label) = parse_udev_data("E:ID_FS_TYPE=ext4\nE:ID_FS_LABEL=ROOT\nE:ID_MODEL=x\n");
        assert_eq!(fs.as_deref(), Some("ext4"));
        assert_eq!(label.as_deref(), Some("ROOT"));
        let (fs, label) = parse_udev_data("ID_FS_TYPE=\nID_FS_LABEL_ENC=My\\x20Card\n");
        assert_eq!(fs, None);
        assert_eq!(label.as_deref(), Some("My\\x20Card"));
        assert_eq!(parse_udev_data("garbage"), (None, None));
    }

    #[test]
    fn filesystems_are_recognised_from_their_signatures() {
        let mut ext4 = vec![0u8; 0x1000];
        ext4[0x438..0x43A].copy_from_slice(&0xEF53u16.to_le_bytes());
        ext4[0x460..0x464].copy_from_slice(&0x40u32.to_le_bytes()); // extents
        assert_eq!(filesystem_from_signature(&ext4), Some("ext4"));

        let mut ext3 = vec![0u8; 0x1000];
        ext3[0x438..0x43A].copy_from_slice(&0xEF53u16.to_le_bytes());
        ext3[0x45C..0x460].copy_from_slice(&0x4u32.to_le_bytes()); // has journal
        assert_eq!(filesystem_from_signature(&ext3), Some("ext3"));

        let mut ext2 = vec![0u8; 0x1000];
        ext2[0x438..0x43A].copy_from_slice(&0xEF53u16.to_le_bytes());
        assert_eq!(filesystem_from_signature(&ext2), Some("ext2"));

        let mut btrfs = vec![0u8; PROBE_LEN];
        btrfs[0x10040..0x10048].copy_from_slice(b"_BHRfS_M");
        assert_eq!(filesystem_from_signature(&btrfs), Some("btrfs"));

        let mut f2fs = vec![0u8; 0x1000];
        f2fs[0x400..0x404].copy_from_slice(&0xF2F5_2010u32.to_le_bytes());
        assert_eq!(filesystem_from_signature(&f2fs), Some("f2fs"));

        let mut vfat = vec![0u8; 0x1000];
        vfat[0x52..0x5A].copy_from_slice(b"FAT32   ");
        assert_eq!(filesystem_from_signature(&vfat), Some("vfat"));

        let mut exfat = vec![0u8; 0x1000];
        exfat[3..11].copy_from_slice(b"EXFAT   ");
        assert_eq!(filesystem_from_signature(&exfat), Some("exfat"));

        let mut ntfs = vec![0u8; 0x1000];
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        assert_eq!(filesystem_from_signature(&ntfs), Some("ntfs"));

        let mut xfs = vec![0u8; 0x1000];
        xfs[..4].copy_from_slice(b"XFSB");
        assert_eq!(filesystem_from_signature(&xfs), Some("xfs"));

        let mut luks = vec![0u8; 0x1000];
        luks[..6].copy_from_slice(b"LUKS\xba\xbe");
        assert_eq!(filesystem_from_signature(&luks), Some("crypto_LUKS"));

        let mut swap = vec![0u8; 0x1000];
        swap[4096 - 10..4096].copy_from_slice(b"SWAPSPACE2");
        assert_eq!(filesystem_from_signature(&swap), Some("swap"));

        assert_eq!(filesystem_from_signature(&[0u8; 512]), None);
        assert_eq!(filesystem_from_signature(&[]), None);
    }

    #[test]
    fn only_discovered_boot_capable_whole_disks_may_be_erased() {
        let devices = vec![
            device("/dev/sda", StorageKind::Ufs),
            device("/dev/mmcblk0", StorageKind::SdCard),
            device("/dev/mmcblk1", StorageKind::Emmc),
            device("/dev/sdb", StorageKind::Usb),
            device("/dev/nvme0n1", StorageKind::Other),
        ];
        for path in ["/dev/sda", "/dev/mmcblk0", "/dev/mmcblk1"] {
            assert_eq!(erasable_device(&devices, path).unwrap().path, path);
        }
        // A USB stick is storage, but not one of the targets this tool erases.
        let err = erasable_device(&devices, "/dev/sdb").unwrap_err();
        assert!(err.contains("cannot be erased"), "{err}");
        assert!(erasable_device(&devices, "/dev/nvme0n1").is_err());
        // A partition, a path that is not a device, and the host's own disk
        // are not targets: no fallback to a nearby whole disk.
        for path in ["/dev/sda1", "/dev/../dev/sda", "sda", "", "/dev/sdaa"] {
            let err = erasable_device(&devices, path).unwrap_err();
            assert!(
                err.contains("not a storage device this installer found"),
                "{path}: {err}"
            );
        }
    }

    #[test]
    fn a_disk_that_changed_since_discovery_is_not_erased() {
        let seen = device("/dev/sda", StorageKind::Ufs);
        assert!(verify_unchanged(&seen, std::slice::from_ref(&seen)).is_ok());

        let err = verify_unchanged(&seen, &[]).unwrap_err();
        assert!(err.contains("no longer present"), "{err}");

        for changed in [
            StorageDevice {
                model: "OTHER".into(),
                ..seen.clone()
            },
            StorageDevice {
                kind: StorageKind::SdCard,
                ..seen.clone()
            },
            StorageDevice {
                size_bytes: 1 << 30,
                ..seen.clone()
            },
        ] {
            let err = verify_unchanged(&seen, std::slice::from_ref(&changed)).unwrap_err();
            assert!(err.contains("changed since it was discovered"), "{err}");
            assert!(err.contains("/dev/sda"), "{err}");
        }
        // Another disk taking the same path is the case this guards against.
        let other = device("/dev/sdb", StorageKind::Ufs);
        assert!(verify_unchanged(&other, &[seen]).is_err());
    }
}
