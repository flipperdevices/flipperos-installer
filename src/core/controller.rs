//! The [`Controller`] owns the single source of truth ([`AppState`]) and
//! broadcasts immutable snapshots to every subscribed frontend.
//!
//! Both the TUI and the GUI register a subscriber that marshals the snapshot
//! into their own event loop, so a change made in one frontend (e.g. selecting a
//! device via the serial console) is immediately reflected in the other (the
//! on-device screen). All mutation goes through methods on `Controller`, which
//! lock the state, apply the change and then notify subscribers.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::core::menu::LoadRequest;
use crate::core::model::*;
use crate::core::{
    board, bundle, catalog, connectivity, disk, install, mcu, provision, removable, ufs,
};

/// Runtime configuration for the installer.
#[derive(Clone, Debug)]
pub struct Config {
    /// Base URL of the image server holding the two-level U-Boot / rootfs
    /// catalog. Only used for *custom development build* installs.
    pub server_url: String,
    /// The update indexer's `directory.json`, which lists every published bundle
    /// and where its files are served from.
    pub bundle_index_url: String,
    /// Explicit local bundles: an unpacked directory or a `*.tar.zst`.
    pub bundle_paths: Vec<String>,
    /// Scratch directory for verified artifacts and unpacked archives.
    pub cache_dir: String,
    /// Keep the scratch files after the run instead of deleting them.
    pub keep_cache: bool,
    /// Mount removable media read-only during discovery and scan it for bundles.
    pub automount: bool,
    /// Which kind of source the installer starts on.
    pub mode: InstallMode,
    /// How many of the newest builds of each component the custom flow lists.
    /// Each one listed may cost a manifest fetch, which adds up on a slow link.
    pub custom_builds: usize,
    /// Whether artifacts are verified before the target is touched.
    pub fetch: FetchMode,
    /// When true, destructive operations are logged but not executed.
    pub dry_run: bool,
    /// Check a UFS target's logical units against the Flipper provisioning
    /// scheme when it is selected, and offer to reprovision on a mismatch.
    pub ufs_check: bool,
    /// Read the provisioning scheme from this file instead of the compiled-in
    /// one. Only useful for trying a scheme out without a rebuild.
    pub ufs_scheme: Option<String>,
    /// Reprovision a mismatched UFS target without asking. For unattended and
    /// factory runs, where there is nobody to answer the prompt.
    pub ufs_reprovision: bool,
    /// DRM/KMS device node for the on-device screen. Empty means auto-detect,
    /// which matches on the panel's driver name and so survives the card
    /// renumbering a kernel rebuild can cause.
    pub kms_device: String,
    /// When true, the GUI logs each keypress to stderr (input debugging). Off by
    /// default so nothing garbles the TUI on a shared serial/kernel console.
    pub debug_keys: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_url: "https://dl-linux-images.flipp.dev".to_string(),
            bundle_index_url: "https://cdn-update.flipper.net.flipp.dev/flipper-one/directory.json"
                .to_string(),
            bundle_paths: Vec::new(),
            cache_dir: "/run/flipperos-cache".to_string(),
            keep_cache: false,
            automount: true,
            mode: InstallMode::default(),
            // One screenful of the device's list popup.
            custom_builds: 8,
            fetch: FetchMode::default(),
            dry_run: true,
            ufs_check: true,
            ufs_scheme: None,
            ufs_reprovision: false,
            kms_device: String::new(),
            debug_keys: false,
        }
    }
}

/// Whether a UFS provisioning check may raise the destructive reprovisioning
/// prompt, or should only report what it found.
///
/// The distinction is who chose the device. A target the installer picked for the
/// operator at startup gets reported; one the operator picked gets the offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offer {
    Prompt,
    ReportOnly,
}

/// A callback invoked with a fresh snapshot every time the state changes.
type Subscriber = Box<dyn Fn(AppState) + Send + 'static>;

/// A callback that quits one frontend's event loop. Registered by each frontend
/// so the core can shut the whole app down without knowing what a frontend is.
type ExitHook = Box<dyn Fn() + Send + 'static>;

/// How the provisioning of the UFS device behind a whole-disk node is read:
/// `(disk, scheme, scheme origin)` in, the comparison against the scheme out, or
/// why it could not be read.
type UfsProbe =
    Box<dyn Fn(&str, &provision::Scheme, &str) -> Result<provision::Status, String> + Send + Sync>;

/// Erases one whole storage device, confirmed by the operator or by an explicit
/// API request. The real [`DiskWiper`] is [`disk::erase`]; tests that have no
/// device to wipe substitute a stand-in.
type DiskWiper =
    Box<dyn Fn(&Config, &Controller, &StorageDevice) -> Result<(), String> + Send + Sync>;

/// The real [`UfsProbe`]: the device's descriptors over its BSG endpoint.
fn probe_disk(
    disk: &str,
    scheme: &provision::Scheme,
    origin: &str,
) -> Result<provision::Status, String> {
    let target = provision::Target::for_disk(disk).map_err(|e| probe_failure(disk, &e))?;
    provision::probe(&target, scheme, origin).map_err(|e| probe_failure(disk, &e))
}

pub struct Controller {
    state: Mutex<AppState>,
    subscribers: Mutex<Vec<Subscriber>>,
    config: Config,
    /// Lazy fetches already dispatched, so scrolling a list or opening a level
    /// twice does not spawn the same request again. Shared by both frontends,
    /// which is why it lives here rather than in each of them.
    inflight: Mutex<HashSet<LoadRequest>>,
    /// One teardown hook per frontend, see [`Controller::on_exit`].
    exit_hooks: Mutex<Vec<ExitHook>>,
    /// Whether the operator asked to reboot. Read once the frontends are gone,
    /// so it is not part of [`AppState`]: no view renders it.
    reboot_requested: AtomicBool,
    /// Bundle directories registered while running (an uploaded bundle), listed
    /// alongside [`Config::bundle_paths`] so a Refresh does not lose them.
    extra_bundles: Mutex<Vec<String>>,
    /// Whether the startup search for bundles is still running, so an upload
    /// that took the installer from [`Phase::Searching`] and failed hands it
    /// back to that rather than to [`Phase::Ready`]. Changed and read only
    /// under the state lock, together with the phase.
    searching: AtomicBool,
    /// The SHA-256 of files written into the scratch directory, taken as they
    /// were written, by absolute path. See [`Controller::note_unpacked`].
    unpacked: Mutex<HashMap<PathBuf, Unpacked>>,
    /// Reads a UFS target's provisioning when Install is pressed. Always
    /// [`probe_disk`] outside tests, which have no device to read and drive the
    /// install's UFS gate through a stand-in instead.
    ufs_probe: UfsProbe,
    /// Erases a storage device once its erase was confirmed. Always
    /// [`disk::erase`] outside tests.
    disk_wiper: DiskWiper,
    /// Whether [`Self::refresh_sources`] is running, so the watcher retrying
    /// the update index and an operator's Refresh never run it twice at once.
    refreshing: AtomicBool,
    /// Network interfaces that are no way to an update source: the USB link
    /// to a host, which has an address but no route anywhere.
    excluded_links: Mutex<Vec<String>>,
}

/// A file's digest as it was written, and how the file looked then.
struct Unpacked {
    sha256: String,
    len: u64,
    modified: SystemTime,
}

/// An installation asked for in one go, by a frontend that cannot walk the
/// menus: everything the operator would otherwise pick, then Install.
#[derive(Clone, Debug, Default)]
pub struct InstallRequest {
    /// Directory of an unpacked bundle to install from.
    pub bundle_root: String,
    /// Target whole-disk device; `None` keeps the current selection.
    pub target: Option<String>,
    /// Extra profiles to deploy on top of the base, as the bundle spells them.
    pub profiles: Vec<String>,
    /// Bring a UFS target to the Flipper scheme first if it does not match it,
    /// or provision a blank one. Destructive, so never implied.
    pub reprovision_ufs: bool,
}

/// Holds the installer in [`Phase::Receiving`] while a bundle is uploaded.
///
/// Dropping it hands the installer back — to [`Phase::Ready`], or to
/// [`Phase::Searching`] if the startup search is not done yet — unless the
/// upload went on to start an install, which then owns the phase.
pub struct Receiving<'a> {
    ctrl: &'a Controller,
}

impl Receiving<'_> {
    /// Report how much of the upload has arrived, `0.0..=1.0`.
    pub fn set_progress(&self, progress: f32) {
        self.ctrl.update(|s| {
            if s.phase == Phase::Receiving {
                s.progress = progress.clamp(0.0, 1.0);
            }
        });
    }
}

impl Drop for Receiving<'_> {
    fn drop(&mut self) {
        let searching = &self.ctrl.searching;
        self.ctrl.update(|s| {
            if s.phase == Phase::Receiving {
                s.phase = if searching.load(Ordering::Relaxed) {
                    Phase::Searching
                } else {
                    Phase::Ready
                };
                s.progress = 0.0;
            }
        });
    }
}

impl Controller {
    pub fn new(config: Config) -> Arc<Self> {
        let state = AppState {
            selection: Selection {
                mode: config.mode,
                fetch: config.fetch,
                ..Selection::default()
            },
            dry_run: config.dry_run,
            ..AppState::default()
        };
        Arc::new(Self {
            state: Mutex::new(state),
            subscribers: Mutex::new(Vec::new()),
            config,
            inflight: Mutex::new(HashSet::new()),
            exit_hooks: Mutex::new(Vec::new()),
            reboot_requested: AtomicBool::new(false),
            extra_bundles: Mutex::new(Vec::new()),
            searching: AtomicBool::new(false),
            unpacked: Mutex::new(HashMap::new()),
            ufs_probe: Box::new(probe_disk),
            disk_wiper: Box::new(disk::erase),
            refreshing: AtomicBool::new(false),
            excluded_links: Mutex::new(Vec::new()),
        })
    }

    /// Record that the USB link to a host is up on `ifname`, with the install
    /// page served at `url`. The link is left out of the network status: it
    /// reaches the host and nothing beyond.
    pub fn note_usb_link(&self, ifname: &str, url: String) {
        self.excluded_links.lock().unwrap().push(ifname.to_string());
        self.update(|s| s.connectivity.usb_url = Some(url));
    }

    /// A controller whose UFS provisioning reads come from `probe` instead of a
    /// device.
    #[cfg(test)]
    fn with_ufs_probe(
        config: Config,
        probe: impl Fn(&str, &provision::Scheme, &str) -> Result<provision::Status, String>
            + Send
            + Sync
            + 'static,
    ) -> Arc<Self> {
        let mut ctrl = Arc::into_inner(Self::new(config)).expect("not shared yet");
        ctrl.ufs_probe = Box::new(probe);
        Arc::new(ctrl)
    }

    /// A controller whose disk erasure runs `wiper` instead of `blkdiscard`.
    #[cfg(test)]
    pub(crate) fn with_disk_wiper(
        config: Config,
        wiper: impl Fn(&Config, &Controller, &StorageDevice) -> Result<(), String>
            + Send
            + Sync
            + 'static,
    ) -> Arc<Self> {
        let mut ctrl = Arc::into_inner(Self::new(config)).expect("not shared yet");
        ctrl.disk_wiper = Box::new(wiper);
        Arc::new(ctrl)
    }

    /// Remember the SHA-256 of every file just unpacked into `dest`, by path
    /// relative to it, replacing whatever was noted there before.
    ///
    /// Staging verifies a file it finds noted from the digest, rather than
    /// reading it back: the bytes were hashed on their way in, and reading a
    /// gigabyte of tmpfs again would only hash them twice.
    pub fn note_unpacked(&self, dest: &Path, sha256: HashMap<PathBuf, String>) {
        let mut noted = self.unpacked.lock().unwrap();
        noted.retain(|path, _| !path.starts_with(dest));
        for (rel, sha256) in sha256 {
            let path = dest.join(rel);
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            noted.insert(
                path,
                Unpacked {
                    sha256,
                    len: meta.len(),
                    modified,
                },
            );
        }
    }

    /// The SHA-256 noted for `path` by [`Self::note_unpacked`], unless the file
    /// has changed since, by its size or modification time.
    pub fn unpacked_sha256(&self, path: &Path) -> Option<String> {
        let noted = self.unpacked.lock().unwrap();
        let entry = noted.get(path)?;
        let meta = std::fs::metadata(path).ok()?;
        (meta.len() == entry.len && meta.modified().ok()? == entry.modified)
            .then(|| entry.sha256.clone())
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Register a frontend subscriber. It is immediately called once with the
    /// current snapshot so the frontend can render its initial state.
    pub fn subscribe<F>(&self, f: F)
    where
        F: Fn(AppState) + Send + 'static,
    {
        let snapshot = self.snapshot();
        f(snapshot);
        self.subscribers.lock().unwrap().push(Box::new(f));
    }

    // --- Shutdown --------------------------------------------------------

    /// Register a frontend teardown hook: a callback that makes that frontend's
    /// event loop return. Callable from any thread, because whoever asks for a
    /// shutdown is rarely the frontend that has to act on it.
    pub fn on_exit<F>(&self, f: F)
    where
        F: Fn() + Send + 'static,
    {
        self.exit_hooks.lock().unwrap().push(Box::new(f));
    }

    /// Ask the installer to close and reboot the machine.
    ///
    /// This only *records* the request and closes every frontend; the reboot
    /// itself happens in `main`, once the event loops have returned. That
    /// ordering is the whole point: the TUI restores the terminal (leaves the
    /// alternate screen, disables raw mode) while its event loop unwinds, and
    /// rebooting from inside a UI callback would skip that and leave the
    /// operator's serial console unusable.
    ///
    /// Idempotent, so a second press — or one press per frontend — is harmless.
    pub fn request_reboot(&self) {
        if self.reboot_requested.swap(true, Ordering::SeqCst) {
            return;
        }
        self.log("reboot requested — closing the installer");
        for hook in self.exit_hooks.lock().unwrap().iter() {
            hook();
        }
    }

    /// Whether a reboot was requested. Checked after the frontends have exited.
    pub fn reboot_requested(&self) -> bool {
        self.reboot_requested.load(Ordering::SeqCst)
    }

    /// Cheap immutable copy of the current state.
    pub fn snapshot(&self) -> AppState {
        self.state.lock().unwrap().clone()
    }

    /// Broadcast the current state to every subscriber.
    fn notify(&self) {
        let snapshot = self.state.lock().unwrap().clone();
        for sub in self.subscribers.lock().unwrap().iter() {
            sub(snapshot.clone());
        }
    }

    /// Apply a mutation under the lock, then notify subscribers.
    fn update<F: FnOnce(&mut AppState)>(&self, f: F) {
        {
            let mut state = self.state.lock().unwrap();
            f(&mut state);
        }
        self.notify();
    }

    /// Change the state directly, for tests elsewhere in the crate that need a
    /// board the host running them does not have.
    #[cfg(test)]
    pub(crate) fn update_for_test<F: FnOnce(&mut AppState)>(&self, f: F) {
        self.update(f);
    }

    /// Append a line to the shared activity log.
    pub fn log(&self, line: impl Into<String>) {
        let line = line.into();
        log::info!("{line}");
        self.update(|s| {
            s.log.push(line);
            s.log_seq += 1;
            const MAX: usize = 500;
            if s.log.len() > MAX {
                let drop = s.log.len() - MAX;
                s.log.drain(0..drop);
            }
        });
    }

    pub fn set_progress(&self, progress: f32) {
        self.update(|s| s.progress = progress.clamp(0.0, 1.0));
    }

    pub fn set_phase(&self, phase: Phase) {
        self.update(|s| s.phase = phase);
    }

    // --- Discovery -------------------------------------------------------

    /// Probe the board and enumerate local storage. Safe to run on a worker
    /// thread; it only reads sysfs / device-tree, and the UFS provisioning check
    /// it kicks off for the auto-selected target runs on a thread of its own.
    pub fn discover(self: &Arc<Self>) {
        self.set_phase(Phase::Discovering);
        self.log("discovering board identity…");
        let board = board::detect();
        self.log(format!(
            "board: {} ({}, id={})",
            board.model, board.soc, board.board_id
        ));
        let mcu = mcu::detect();
        match &mcu {
            Some(McuInfo {
                target: Some(target),
                version,
            }) => self.log(format!("mcu: firmware {version}, target {target}")),
            Some(McuInfo {
                target: None,
                version,
            }) => self.log(format!(
                "warning: mcu: firmware {version}, but the kernel knows no firmware target for \
                 this board revision, so the MCU firmware will not be updated"
            )),
            // Every Flipper One has the MCU, so its absence there means a kernel
            // built without the update driver. Anywhere else it is expected.
            None if board.board_id == "flipper-one" => self.log(
                "warning: mcu: the kernel offers no MCU firmware update interface, so the MCU \
                 firmware will not be updated",
            ),
            None => {}
        }
        self.update(|s| {
            s.board = board;
            s.mcu = mcu;
        });

        self.log("enumerating boot-ROM capable storage…");
        let devices = storage_list();
        for d in &devices {
            self.log(format!(
                "  found {} — boot-capable: {}",
                d.summary(),
                d.boot_rom_capable()
            ));
        }
        self.update(|s| {
            s.devices = devices;
            // Auto-select a single obvious target (first boot-capable, non-removable).
            if s.selection.target_device.is_none() {
                if let Some(dev) = s
                    .devices
                    .iter()
                    .find(|d| d.boot_rom_capable() && !d.removable)
                {
                    s.selection.target_device = Some(dev.path.clone());
                }
            }
        });

        // Report the auto-selected target's provisioning, but do not offer to wipe
        // it: nobody has chosen this device yet, and an operator who is about to
        // insert an SD card should not have to answer for the one soldered on.
        if let Some(path) = self.snapshot().selection.target_device {
            self.check_ufs_provisioning(&path, Offer::ReportOnly);
        }
        self.discover_blank_ufs();

        self.begin_search();
    }

    /// Move on from discovery to [`Phase::Searching`]: everything an upload
    /// is checked against is known now, and the search for bundles that
    /// follows is for the menus.
    ///
    /// Also entered from [`Phase::Ready`] by any later search that starts with
    /// nothing to install from — a retry once the network is up, a drive just
    /// plugged in — so that the status window stays up until that search has
    /// selected a bundle, rather than closing on a listing whose bundle is
    /// still being resolved.
    fn begin_search(&self) {
        self.update(|s| {
            if s.phase == Phase::Discovering || (s.phase == Phase::Ready && !s.has_source()) {
                self.searching.store(true, Ordering::Relaxed);
                s.phase = Phase::Searching;
            }
        });
    }

    /// End the search for bundles, and with it the startup, unless an upload
    /// has taken the installer meanwhile.
    fn end_search(&self) {
        self.update(|s| {
            self.searching.store(false, Ordering::Relaxed);
            if matches!(s.phase, Phase::Discovering | Phase::Searching) {
                s.phase = Phase::Ready;
            }
        });
    }

    /// Look for a UFS controller whose device has no logical units at all.
    ///
    /// Such a device presents no block device, so [`storage::enumerate`] cannot see
    /// it and none of the target-selection machinery can reach it — it would be a
    /// dead end: unprovisioned, so no target; no target, so nothing to provision.
    /// The controller itself is always there, so it is discovered from the SCSI
    /// host instead, and offered straight away. Offering it unprompted is safe
    /// precisely because it is blank: there is no data to lose.
    fn discover_blank_ufs(self: &Arc<Self>) {
        if !self.config.ufs_check {
            return;
        }
        for endpoint in ufs::endpoints() {
            let target = provision::Target::for_endpoint(&endpoint);
            if target.disk.is_some() {
                // It has logical units; whichever one is the target was handled
                // above, and offering to rewrite an unselected device is not ours
                // to do.
                continue;
            }
            self.log(format!(
                "{} has no logical units — it must be provisioned before it can hold an \
                 installation",
                target.label()
            ));
            self.check_ufs_target(target, Offer::Prompt);
        }
    }

    /// Re-scan every source: mount removable media read-only, list the bundle
    /// channels and any local bundles, and (for the custom flow) query the image
    /// server's two-level catalog.
    ///
    /// Called once at startup, by the Refresh action, which also drops the
    /// dedupe set so a level that failed can be retried, and by [`Self::watch`]
    /// when the network comes up. Returns whether it ran: one already running
    /// makes another pointless, so it is skipped.
    pub fn refresh_sources(self: &Arc<Self>) -> bool {
        if self.refreshing.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.rescan_sources();
        self.refreshing.store(false, Ordering::SeqCst);
        true
    }

    fn rescan_sources(self: &Arc<Self>) {
        self.begin_search();
        self.clear_inflight();

        if self.config.automount {
            let mounted = removable::automount_ro();
            for (device, mountpoint) in &mounted {
                self.log(format!("mounted {device} read-only at {mountpoint}"));
            }
        }

        // The drives first: they answer at once, whatever the network does.
        self.load_local();
        if self.reachable(&self.config.bundle_index_url) {
            self.load_index();
        } else {
            self.log("no network yet; the update index is read once there is");
        }
        // The custom flow's catalog is a dozen requests or more, none of which
        // a bundle install needs, so it waits until that flow is wanted: started
        // on, or opened at least once (after which a Refresh re-reads it too).
        let custom_wanted = {
            let s = self.state.lock().unwrap();
            s.selection.mode == InstallMode::Custom || s.custom_catalog != LoadState::Idle
        };
        if custom_wanted && self.reachable(&self.config.server_url) {
            self.refresh_catalog();
        }

        self.auto_select_bundle();
        self.end_search();
    }

    /// Whether a fetch from `location` can get anywhere now. A path on this
    /// machine always can. A URL needs a network that is up: before there is
    /// one, the name lookup has no resolver configured, and the shipped (musl)
    /// build was seen to sit out a 5 s timeout on it — holding up the
    /// first search, and everything on screen that waits for it.
    fn reachable(&self, location: &str) -> bool {
        if !location.starts_with("http://") && !location.starts_with("https://") {
            return true;
        }
        let excluded = self.excluded_links.lock().unwrap().clone();
        connectivity::poll(&excluded).online()
    }

    /// Resolve a bundle while the operator has picked none, so a plain run has
    /// a complete selection without any drilling: the newest build of the first
    /// channel, or failing that — no network — the first bundle found on
    /// removable media. Nothing is marked as picked, so the next refresh moves
    /// on to whatever is newest then.
    fn auto_select_bundle(&self) {
        let s = self.snapshot();
        if s.selection.mode != InstallMode::Bundle || s.selection.bundle.is_some() {
            return;
        }
        // The index has already filled every channel's builds.
        let newest = s
            .catalog
            .channels
            .items
            .iter()
            .find(|c| c.as_str() != bundle::DEV_CHANNEL)
            .and_then(|channel| s.catalog.builds.get(channel))
            .and_then(|l| l.items.first());
        // A drive is only a fallback: it does not displace a published build.
        let local = || s.catalog.local.items.first().filter(|_| s.bundle.is_none());
        if let Some(r) = newest.or_else(local) {
            self.load_bundle(&r.id.clone());
        }
    }

    // --- Watching for a way to an update source ---------------------------

    /// Follow the network and the removable media for as long as the
    /// installer runs, on the calling thread, and fetch what they make
    /// available as soon as they do.
    ///
    /// The network comes up in the background, a while after boot or whenever
    /// a cable is plugged in, and the clock is set from NTP only once it has.
    /// So while the update index has not been read, every time the network
    /// looks usable it is tried again: at once, then after 2 s, doubling up to
    /// a minute — and at once again whenever a link, an address, the route or
    /// the name server changes, which is what usually ends a failure. A drive
    /// plugged in or pulled out is rescanned for bundles. Looking costs a few
    /// sysfs and procfs reads, so it is done four times a second.
    pub fn watch(self: &Arc<Self>) {
        const TICK: Duration = Duration::from_millis(250);
        const FIRST_RETRY: Duration = Duration::from_secs(2);
        const MAX_RETRY: Duration = Duration::from_secs(60);

        let mut media = removable::present();
        let mut backoff = FIRST_RETRY;
        let mut next_try: Option<Instant> = None;
        // Since when each link has been seen without a carrier.
        let mut no_carrier_since: HashMap<String, Instant> = HashMap::new();
        let mut last = connectivity::Connectivity::default();
        while !self.reboot_requested() {
            let excluded = self.excluded_links.lock().unwrap().clone();
            let mut now = connectivity::poll(&excluded);
            if now.network_differs(&last) {
                backoff = FIRST_RETRY;
                next_try = None;
            }
            last = now.clone();
            for link in &mut now.links {
                if link.carrier {
                    no_carrier_since.remove(&link.name);
                } else {
                    let since = *no_carrier_since
                        .entry(link.name.clone())
                        .or_insert_with(Instant::now);
                    link.connecting = since.elapsed() < connectivity::NEGOTIATION_GRACE;
                }
            }
            // Nothing that reads from a source may run under an install, which
            // has unmounted the media and fixed its selection.
            let quiet = !matches!(
                self.snapshot().phase,
                Phase::Installing | Phase::Provisioning | Phase::Erasing | Phase::Receiving
            );

            let online = now.online();
            let media_changed = now.media != media;
            let new_media = now.media.clone();
            // Published before anything below, which can take a while.
            now.retry_in = next_try.map(|t| t.saturating_duration_since(Instant::now()).as_secs());
            self.update_connectivity(now);

            if media_changed && quiet && self.media_changed(&media, &new_media) {
                media = new_media;
            }

            let index_read = self.snapshot().catalog.channels.state == LoadState::Loaded;
            if index_read || !online {
                backoff = FIRST_RETRY;
                next_try = None;
            } else if quiet
                // The first search, or an operator's Refresh, is already at it.
                && !self.refreshing.load(Ordering::SeqCst)
                && next_try.is_none_or(|t| Instant::now() >= t)
            {
                if next_try.is_none() {
                    self.log("network is up; reading the update index");
                }
                if self.refresh_sources()
                    && self.snapshot().catalog.channels.state != LoadState::Loaded
                {
                    next_try = Some(Instant::now() + backoff);
                    backoff = (backoff * 2).min(MAX_RETRY);
                }
            }

            std::thread::sleep(TICK);
        }
    }

    /// Publish a fresh look at the connectivity, if anything in it changed.
    fn update_connectivity(&self, mut now: connectivity::Connectivity) {
        let changed = {
            let mut s = self.state.lock().unwrap();
            now.usb_url = s.connectivity.usb_url.clone();
            let changed = s.connectivity != now;
            s.connectivity = now;
            changed
        };
        if changed {
            self.notify();
        }
    }

    /// React to removable disks coming and going: drop our mounts of the ones
    /// gone, mount the new ones, and list the bundles there are now.
    ///
    /// A search like a refresh, so it takes the same guard: returns false,
    /// having done nothing, while a refresh runs, to be tried again.
    fn media_changed(&self, before: &[String], after: &[String]) -> bool {
        if self.refreshing.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.begin_search();
        for gone in before.iter().filter(|d| !after.contains(d)) {
            self.log(format!("removable media: {gone} removed"));
            removable::unmount_ours(Some(gone));
        }
        for new in after.iter().filter(|d| !before.contains(d)) {
            self.log(format!("removable media: {new} inserted"));
        }
        if self.config.automount {
            for (device, mountpoint) in removable::automount_ro() {
                self.log(format!("mounted {device} read-only at {mountpoint}"));
            }
        }
        self.load_local();
        self.auto_select_bundle();
        self.end_search();
        self.refreshing.store(false, Ordering::SeqCst);
        true
    }

    /// Query the image server and any removable-media mirror for U-Boot and
    /// snapshot builds, newest first. Feeds the *custom development build* flow.
    ///
    /// Only the newest [`Config::custom_builds`] of each are listed: every build
    /// listed is a manifest to read once it is on screen, and choosing a build
    /// from further back is rare enough to be a job for `--custom-builds`.
    fn refresh_catalog(&self) {
        self.update(|s| s.custom_catalog = LoadState::Loading);
        let board_id = self.snapshot().board.board_id;
        let limit = self.config.custom_builds;

        let server = catalog::Origin::Server {
            base: self.config.server_url.clone(),
        };

        // Pull the list of device types the server can install from the latest
        // U-Boot manifest, and choose the per-board U-Boot directory that matches
        // our detected device type (falling back to the generic build otherwise).
        let supported = catalog::supported_device_types(&server);
        let board_dir = catalog::listing_board_dir(&board_id, &supported);
        if supported.is_empty() {
            self.log(format!(
                "could not read the device types the server offers; \
                 listing builds for '{board_dir}'"
            ));
        } else {
            self.log(format!(
                "server supports device type(s): {}",
                supported.join(", ")
            ));
            if board_dir != board_id {
                self.log(format!(
                    "device type '{board_id}' not offered by server; using the {board_dir} U-Boot"
                ));
            }
        }
        // In bundle mode the installable device types come from the bundle's own
        // manifest, so don't let the legacy catalog overwrite them.
        if self.snapshot().selection.mode == InstallMode::Custom {
            self.update(|s| s.supported_device_types = supported.clone());
        }

        let mut origins: Vec<catalog::Origin> = vec![server];
        for (device, root) in removable::media_roots() {
            origins.push(catalog::Origin::Media { device, root });
        }

        // The MCU images are published per MCU build target, so without one
        // there is no listing to read at all.
        let mcu_target = self.snapshot().mcu.and_then(|m| m.target);

        self.log("querying image catalog…");
        let mut uboot_builds: Vec<UbootBuild> = Vec::new();
        let mut boot_menu_builds: Vec<ImageBuild> = Vec::new();
        let mut recovery_builds: Vec<ImageBuild> = Vec::new();
        let mut mcu_builds: Vec<ImageBuild> = Vec::new();
        let mut snapshot_builds: Vec<SnapshotBuild> = Vec::new();
        for origin in &origins {
            uboot_builds.extend(catalog::uboot_builds(origin, &board_dir, limit));
            boot_menu_builds.extend(catalog::boot_menu_builds(origin, &board_dir, limit));
            recovery_builds.extend(catalog::recovery_builds(origin, &board_dir, limit));
            if let Some(target) = &mcu_target {
                mcu_builds.extend(catalog::mcu_builds(origin, target, limit));
            }
            snapshot_builds.extend(catalog::snapshot_builds(origin, limit));
        }
        // Newest first across all origins, then cap.
        uboot_builds.sort_by(|a, b| b.mtime.cmp(&a.mtime));
        boot_menu_builds.sort_by(|a, b| b.mtime.cmp(&a.mtime));
        recovery_builds.sort_by(|a, b| b.mtime.cmp(&a.mtime));
        mcu_builds.sort_by(|a, b| b.mtime.cmp(&a.mtime));
        snapshot_builds.sort_by(|a, b| b.mtime.cmp(&a.mtime));
        uboot_builds.truncate(limit);
        boot_menu_builds.truncate(limit);
        recovery_builds.truncate(limit);
        mcu_builds.truncate(limit);
        snapshot_builds.truncate(limit);
        // The listings say nothing about why they came back empty, so an empty
        // catalog from an unreachable server is told apart by the device types
        // it would have offered too.
        let outcome = if supported.is_empty() && uboot_builds.is_empty() {
            LoadState::Failed("the image catalog could not be read".to_string())
        } else {
            LoadState::Loaded
        };

        self.log(format!(
            "catalog: {} u-boot, {} boot menu, {} recovery, {} mcu, {} snapshot build(s)",
            uboot_builds.len(),
            boot_menu_builds.len(),
            recovery_builds.len(),
            mcu_builds.len(),
            snapshot_builds.len()
        ));

        self.update(|s| {
            s.custom_catalog = outcome;
            s.uboot_builds = uboot_builds;
            s.boot_menu_builds = boot_menu_builds;
            s.recovery_builds = recovery_builds;
            s.mcu_builds = mcu_builds;
            s.snapshot_builds = snapshot_builds;
            if s.selection.uboot.is_none() {
                if let Some(b) = s.uboot_builds.first() {
                    s.selection.uboot = Some(b.id.clone());
                }
            }
            // Left unset when no origin publishes a boot menu listing, which is
            // what lets `selected_boot_menu` fall back to the U-Boot build's own.
            if s.selection.boot_menu.is_none() {
                if let Some(b) = s.boot_menu_builds.first() {
                    s.selection.boot_menu = Some(b.id.clone());
                }
            }
            if s.selection.recovery.is_none() {
                if let Some(b) = s.recovery_builds.first() {
                    s.selection.recovery = Some(b.id.clone());
                }
            }
            // The MCU firmware pick is defaulted by `default_mcu_build` below,
            // which has to read manifests to do it.
            if s.selection.snapshot_build.is_none() {
                if let Some(b) = s.snapshot_builds.first() {
                    s.selection.snapshot_build = Some(b.id.clone());
                }
            }
        });

        // Load the contents of the auto-selected builds so the UI can populate
        // and, in custom mode, so the digests are available to verify against.
        let selection = self.snapshot().selection;
        if let Some(id) = selection.snapshot_build {
            self.load_profiles(&id);
        }
        if let Some(id) = selection.uboot {
            self.load_uboot_contents(&id);
        }
        if let Some(id) = selection.boot_menu {
            self.load_boot_menu_contents(&id);
        }
        if let Some(id) = selection.recovery {
            self.load_recovery_contents(&id);
        }
        match selection.mcu {
            Some(id) => self.load_mcu_contents(&id),
            None => self.default_mcu_build(),
        }
    }

    /// Pick the newest MCU firmware build from [`catalog::MCU_DEFAULT_BRANCH`].
    ///
    /// The branch is only in each build's own manifest, so the builds are read
    /// newest first until one matches; the ones read on the way are loaded for
    /// the picker anyway. When no listed build matches, nothing is picked and
    /// the MCU keeps its firmware unless the operator picks a build by hand.
    fn default_mcu_build(&self) {
        let ids: Vec<String> = self
            .snapshot()
            .mcu_builds
            .iter()
            .map(|b| b.id.clone())
            .collect();
        if ids.is_empty() {
            return;
        }
        for id in &ids {
            self.load_mcu_contents(id);
            let mut s = self.state.lock().unwrap();
            // The operator got there first.
            if s.selection.mcu.is_some() {
                return;
            }
            let Some(build) = s.mcu_builds.iter().find(|b| &b.id == id) else {
                continue;
            };
            let branch = build.details.as_ref().and_then(catalog::mcu_branch);
            if branch == Some(catalog::MCU_DEFAULT_BRANCH) {
                let name = build.display_name();
                s.selection.mcu = Some(id.clone());
                drop(s);
                self.notify();
                self.log(format!(
                    "mcu: defaulting to {name}, the newest {} build",
                    catalog::MCU_DEFAULT_BRANCH
                ));
                return;
            }
        }
        self.log(format!(
            "warning: mcu: none of the {} newest MCU firmware builds is from {}, so \
             none is picked and the MCU keeps its firmware unless one is picked by hand",
            ids.len(),
            catalog::MCU_DEFAULT_BRANCH
        ));
    }

    // --- update bundles --------------------------------------------------

    /// Dispatch a lazy fetch on a worker thread, unless the same one is already
    /// in flight. Results arrive through the normal snapshot broadcast.
    pub fn ensure_loaded(self: &Arc<Self>, req: LoadRequest) {
        {
            let mut inflight = self.inflight.lock().unwrap();
            if !inflight.insert(req.clone()) {
                return;
            }
        }
        let this = Arc::clone(self);
        std::thread::spawn(move || {
            match &req {
                LoadRequest::Index => this.load_index(),
                LoadRequest::Local => this.load_local(),
                // Opening the custom flow again re-reads nothing it already
                // has: that is what Refresh is for.
                LoadRequest::Catalog => {
                    if matches!(
                        this.snapshot().custom_catalog,
                        LoadState::Idle | LoadState::Failed(_)
                    ) {
                        this.refresh_catalog();
                    }
                }
                LoadRequest::Bundle(id) => this.load_bundle(id),
                LoadRequest::UbootContents(id) => this.load_uboot_contents(id),
                LoadRequest::BootMenuContents(id) => this.load_boot_menu_contents(id),
                LoadRequest::RecoveryContents(id) => this.load_recovery_contents(id),
                LoadRequest::McuContents(id) => this.load_mcu_contents(id),
                LoadRequest::SnapshotProfiles(id) => {
                    // One request reads everything the rootfs manifest offers:
                    // the packs to install and the metadata the popup shows.
                    this.load_profiles(id);
                    this.load_snapshot_details(id);
                }
            }
            // A fetch that produced data stays deduped until the next Refresh.
            // One of the listings that failed does not: it is usually the
            // network not being up yet, and opening the level again is the
            // obvious thing to try once it is.
            if this.listing_failed(&req) {
                this.inflight.lock().unwrap().remove(&req);
            }
        });
    }

    /// Whether `req` is a listing whose last fetch failed.
    fn listing_failed(&self, req: &LoadRequest) -> bool {
        let s = self.state.lock().unwrap();
        let state = match req {
            LoadRequest::Index => &s.catalog.channels.state,
            LoadRequest::Local => &s.catalog.local.state,
            LoadRequest::Catalog => &s.custom_catalog,
            _ => return false,
        };
        matches!(state, LoadState::Failed(_))
    }

    /// Forget which fetches have been dispatched, so Refresh really re-fetches
    /// (in particular, retries a level that failed).
    pub fn clear_inflight(&self) {
        self.inflight.lock().unwrap().clear();
    }

    /// Mark a listing as being fetched, and note whether it already holds data.
    fn begin_listing<F>(&self, pick: F)
    where
        F: FnOnce(&mut CatalogCache) -> &mut LoadState,
    {
        self.update(|s| {
            let cache = Arc::make_mut(&mut s.catalog);
            *pick(cache) = LoadState::Loading;
        });
    }

    /// Fetch the bundle index and list every channel and its builds from it.
    fn load_index(&self) {
        self.update(|s| {
            let cache = Arc::make_mut(&mut s.catalog);
            cache.channels.state = LoadState::Loading;
            for listing in cache.builds.values_mut() {
                listing.state = LoadState::Loading;
            }
        });
        let index = match bundle::index(&self.config.bundle_index_url) {
            Ok(index) => index,
            Err(e) => {
                self.log(format!("reading the bundle index: {e}"));
                self.update(|s| {
                    let cache = Arc::make_mut(&mut s.catalog);
                    cache.channels.state = LoadState::Failed(e.clone());
                    for listing in cache.builds.values_mut() {
                        listing.state = LoadState::Failed(e.clone());
                    }
                });
                return;
            }
        };

        let names = index.channels();
        let builds: Vec<(String, Vec<BundleRef>)> = names
            .iter()
            .map(|name| (name.clone(), index.builds(name)))
            .collect();
        self.log(format!(
            "update bundles: {}",
            builds
                .iter()
                .map(|(name, items)| format!("{name} {}", items.len()))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        for name in &names {
            let unplaced = index.unplaced(name);
            if unplaced > 0 {
                self.log(format!(
                    "{name}: left out {unplaced} version(s) listing neither a manifest nor an archive"
                ));
            }
        }
        self.update(|s| {
            let cache = Arc::make_mut(&mut s.catalog);
            // A channel the index no longer has empties rather than vanishing, so
            // a level open on it shows that instead of loading forever.
            for listing in cache.builds.values_mut() {
                *listing = Listing {
                    items: Vec::new(),
                    state: LoadState::Loaded,
                };
            }
            for (name, items) in builds {
                cache.builds.insert(
                    name,
                    Listing {
                        items,
                        state: LoadState::Loaded,
                    },
                );
            }
            cache.channels = Listing {
                items: names,
                state: LoadState::Loaded,
            };
        });
    }

    /// Close the status window that waits for an update source, and go on to
    /// the menus without one. Once is enough: it stays closed.
    pub fn dismiss_source_gate(&self) {
        self.update(|s| s.source_gate_dismissed = true);
    }

    /// Scan removable media and the `--bundle` paths for local bundles.
    fn load_local(&self) {
        // Held until the listing is published: a Refresh scanning alongside an
        // upload must not publish a listing from before the upload was added
        // over the one that has it.
        let extra = self.extra_bundles.lock().unwrap();
        self.begin_listing(|c| &mut c.local.state);
        let media = removable::media_roots();
        let paths: Vec<String> = self
            .config
            .bundle_paths
            .iter()
            .chain(extra.iter())
            .cloned()
            .collect();
        let items = bundle::discover_local(&paths, &media, &self.config.cache_dir);
        if !items.is_empty() {
            self.log(format!("{} local bundle(s) found", items.len()));
        }
        self.update(|s| {
            let cache = Arc::make_mut(&mut s.catalog);
            cache.local = Listing {
                items,
                state: LoadState::Loaded,
            };
        });
        drop(extra);
    }

    /// Read a bundle's manifest and resolve it into the pinned pair the install
    /// pipeline consumes.
    ///
    /// Reading a remote manifest takes a while, so by the time it is in, another
    /// bundle may have been selected and resolved — by the operator, or by an
    /// upload taking over from the startup default. The result then describes a
    /// bundle nobody wants any more and is dropped, rather than replacing the
    /// one that is selected.
    fn load_bundle(&self, id: &str) {
        let wanted = |s: &AppState| s.selection.bundle.as_deref().is_none_or(|sel| sel == id);
        let (reference, board_id, mcu_target) = {
            let s = self.state.lock().unwrap();
            match s.bundle_ref_by_id(id) {
                Some(r) => (
                    r.clone(),
                    s.board.board_id.clone(),
                    s.mcu.as_ref().and_then(|m| m.target.clone()),
                ),
                None => return,
            }
        };
        self.log(format!("reading bundle {}…", reference.dir));
        match bundle::load(&reference, &board_id, mcu_target.as_deref()) {
            Ok(bundle) => {
                self.log(format!(
                    "bundle {} {}: {} profile(s), u-boot for {}",
                    bundle.channel,
                    bundle.version,
                    bundle.build.profiles.len(),
                    bundle.board_dir,
                ));
                if bundle.board_dir != board_id {
                    self.log(format!(
                        "device type '{board_id}' not shipped by this bundle; \
                         using the {} U-Boot",
                        bundle.board_dir
                    ));
                }
                if let (Some(target), None) = (&mcu_target, &bundle.mcu_firmware) {
                    self.log(format!(
                        "warning: this bundle ships no MCU firmware for target {target}; \
                         the MCU will keep the firmware it has"
                    ));
                }
                self.update(|s| {
                    if !wanted(s) {
                        return;
                    }
                    s.supported_device_types = bundle.device_types.clone();
                    s.bundle = Some(bundle);
                    s.bundle_error = None;
                    s.select_all_profiles();
                });
            }
            Err(e) => {
                self.log(format!("bundle {}: {e}", reference.dir));
                self.update(|s| {
                    if !wanted(s) {
                        return;
                    }
                    s.bundle = None;
                    s.bundle_error = Some(e);
                });
            }
        }
    }

    /// Select a bundle and resolve it in the background.
    pub fn select_bundle(self: &Arc<Self>, id: &str) {
        self.update(|s| {
            s.selection.mode = InstallMode::Bundle;
            s.selection.bundle = Some(id.to_string());
            s.selection.profiles.clear();
            s.bundle = None;
            s.bundle_error = None;
        });
        let this = Arc::clone(self);
        let id = id.to_string();
        std::thread::spawn(move || this.load_bundle(&id));
    }

    pub fn set_fetch_mode(&self, mode: FetchMode) {
        self.update(|s| s.selection.fetch = mode);
        self.log(format!("fetch mode: {}", mode.label()));
    }

    /// Fetch and store the per-profile packs for a snapshot build.
    fn load_profiles(&self, id: &str) {
        let build = match self
            .snapshot()
            .snapshot_builds
            .iter()
            .find(|b| b.id == id)
            .cloned()
        {
            Some(b) => b,
            None => return,
        };
        if build.loaded {
            return;
        }
        self.log(format!("loading profiles for {}…", build.label));
        match catalog::load_profiles(&build) {
            Ok((number, profiles, home_pack)) => {
                self.log(format!("{} profile(s) available", profiles.len()));
                self.update(|s| {
                    if let Some(b) = s.snapshot_builds.iter_mut().find(|b| b.id == id) {
                        b.profiles = profiles;
                        b.build_number = number;
                        b.home_pack = home_pack;
                        b.loaded = true;
                        // The build number now surfaces via `display_name()`; no
                        // need to splice it into the label.
                    }
                    if s.selection.mode == InstallMode::Custom
                        && s.selection.snapshot_build.as_deref() == Some(id)
                    {
                        s.select_all_profiles();
                    }
                });
            }
            Err(e) => self.log(format!("failed to load profiles: {e}")),
        }
    }

    /// Fetch a U-Boot build's manifest: the image's size and digest, plus the
    /// build metadata for the details popup. Blocking, so call it from a worker
    /// thread; a no-op if already loaded or unknown.
    ///
    /// The counterpart of [`Self::load_profiles`]. Both kinds of build carry a
    /// manifest and are read exactly once through this pair, so the details
    /// popup, the verification pass and the install path all see the same fields.
    fn load_uboot_contents(&self, id: &str) {
        let build = {
            let s = self.state.lock().unwrap();
            match s.uboot_builds.iter().find(|b| b.id == id) {
                Some(b) if !b.loaded => b.clone(),
                _ => return,
            }
        };
        match catalog::load_uboot_contents(&build) {
            Ok(c) => self.update(|s| {
                if let Some(b) = s.uboot_builds.iter_mut().find(|b| b.id == id) {
                    b.size_bytes = c.size;
                    b.sha256 = c.sha256;
                    if !c.mtime.is_empty() {
                        b.mtime = c.mtime;
                    }
                    b.details = Some(c.details);
                    b.boot_menu = c.boot_menu;
                    b.loaded = true;
                }
            }),
            Err(e) => self.log(format!("u-boot manifest: {e}")),
        }
    }

    /// Fetch a Falcon boot menu build's manifest: the image's size and digest,
    /// plus the build metadata for the details popup. Blocking, so call it from a
    /// worker thread; a no-op if already loaded or unknown.
    fn load_boot_menu_contents(&self, id: &str) {
        let build = {
            let s = self.state.lock().unwrap();
            match s.boot_menu_builds.iter().find(|b| b.id == id) {
                Some(b) if !b.loaded => b.clone(),
                _ => return,
            }
        };
        match catalog::load_boot_menu_contents(&build) {
            Ok(c) => self.update(|s| {
                if let Some(b) = s.boot_menu_builds.iter_mut().find(|b| b.id == id) {
                    b.size_bytes = c.size;
                    b.sha256 = c.sha256;
                    if !c.mtime.is_empty() {
                        b.mtime = c.mtime;
                    }
                    b.details = Some(c.details);
                    b.loaded = true;
                }
            }),
            Err(e) => self.log(format!("boot menu manifest: {e}")),
        }
    }

    /// Fetch a Falcon recovery build's manifest, the counterpart of
    /// [`Self::load_boot_menu_contents`].
    fn load_recovery_contents(&self, id: &str) {
        let build = {
            let s = self.state.lock().unwrap();
            match s.recovery_builds.iter().find(|b| b.id == id) {
                Some(b) if !b.loaded => b.clone(),
                _ => return,
            }
        };
        match catalog::load_recovery_contents(&build) {
            Ok(c) => self.update(|s| {
                if let Some(b) = s.recovery_builds.iter_mut().find(|b| b.id == id) {
                    b.size_bytes = c.size;
                    b.sha256 = c.sha256;
                    if !c.mtime.is_empty() {
                        b.mtime = c.mtime;
                    }
                    b.details = Some(c.details);
                    b.loaded = true;
                }
            }),
            Err(e) => self.log(format!("recovery manifest: {e}")),
        }
    }

    /// Fetch an MCU firmware build's manifest, the counterpart of
    /// [`Self::load_recovery_contents`].
    fn load_mcu_contents(&self, id: &str) {
        let build = {
            let s = self.state.lock().unwrap();
            match s.mcu_builds.iter().find(|b| b.id == id) {
                Some(b) if !b.loaded => b.clone(),
                _ => return,
            }
        };
        match catalog::load_mcu_contents(&build) {
            Ok(c) => self.update(|s| {
                if let Some(b) = s.mcu_builds.iter_mut().find(|b| b.id == id) {
                    b.size_bytes = c.size;
                    b.sha256 = c.sha256;
                    if !c.mtime.is_empty() {
                        b.mtime = c.mtime;
                    }
                    b.details = Some(c.details);
                    b.loaded = true;
                }
            }),
            Err(e) => self.log(format!("mcu firmware manifest: {e}")),
        }
    }

    /// Fetch the snapshot build's manifest details for the popup. Blocking, so
    /// call it from a worker thread; a no-op if already loaded or unknown.
    fn load_snapshot_details(&self, id: &str) {
        let loc = {
            let s = self.state.lock().unwrap();
            match s.snapshot_builds.iter().find(|b| b.id == id) {
                Some(b) if b.details.is_none() => {
                    format!("{}manifest.json", b.base_location)
                }
                _ => return,
            }
        };
        match catalog::load_details(&loc) {
            Ok(d) => self.update(|s| {
                if let Some(b) = s.snapshot_builds.iter_mut().find(|b| b.id == id) {
                    b.details = Some(d);
                }
            }),
            Err(e) => self.log(format!("rootfs details: {e}")),
        }
    }

    // --- Selection actions (shared by both frontends) --------------------

    pub fn select_device(self: &Arc<Self>, path: &str) {
        self.update(|s| {
            s.selection.target_device = Some(path.to_string());
            // The old probe describes a different device.
            s.ufs = None;
        });
        // Picking a device by hand is a decision about that device, so this is
        // where an offer to reprovision it belongs.
        self.check_ufs_provisioning(path, Offer::Prompt);
    }

    // --- UFS provisioning -------------------------------------------------

    /// Probe a UFS block device against the Flipper provisioning scheme, on a
    /// worker thread since it talks to the device. Non-UFS targets are left alone.
    ///
    /// `offer` decides whether a layout that does not match raises the
    /// reprovisioning prompt or is only reported. `--reprovision-ufs` skips the
    /// asking either way.
    pub fn check_ufs_provisioning(self: &Arc<Self>, path: &str, offer: Offer) {
        if !self.config.ufs_check {
            return;
        }
        let is_ufs = self
            .snapshot()
            .devices
            .iter()
            .any(|d| d.path == path && d.kind == StorageKind::Ufs);
        if !is_ufs {
            return;
        }
        let target = match provision::Target::for_disk(path) {
            Ok(target) => target,
            Err(e) => {
                self.log(probe_failure(path, &e));
                return;
            }
        };
        self.check_ufs_target(target, offer);
    }

    /// Probe a UFS controller, whatever logical units it does or does not have.
    pub fn check_ufs_target(self: &Arc<Self>, target: provision::Target, offer: Offer) {
        if !self.config.ufs_check {
            return;
        }
        let this = Arc::clone(self);
        std::thread::spawn(move || this.probe_ufs(&target, offer));
    }

    /// Read the target's provisioning and publish it. Runs on a worker thread.
    fn probe_ufs(self: &Arc<Self>, target: &provision::Target, offer: Offer) {
        let (scheme, origin) = provision::Scheme::resolve(&self.config);
        let status = match provision::probe(target, &scheme, &origin) {
            Ok(status) => status,
            Err(e) => {
                self.log(probe_failure(&target.label(), &e));
                return;
            }
        };
        for line in status.report() {
            self.log(line);
        }
        let provisioned = status.is_provisioned();
        let device = status.target.label();
        let prompt = match (provisioned, offer) {
            (false, Offer::Prompt) => Some(reprovision_prompt(&status, false)),
            _ => None,
        };
        let disk = target.disk.clone();
        self.update(|s| {
            // A device with logical units is only published while it is still the
            // selected target; a blank one has no block node to be selected, and is
            // the only way the operator can reach it at all.
            if let Some(disk) = &disk {
                if s.selection.target_device.as_deref() != Some(disk.as_str()) {
                    return;
                }
            }
            s.ufs = Some(status);
            if prompt.is_some() {
                s.prompt = prompt.clone();
            }
        });
        if provisioned {
            return;
        }
        if self.config.ufs_reprovision {
            self.log(format!(
                "{device}: --reprovision-ufs given, reprovisioning without asking"
            ));
            self.dismiss_prompt();
            self.start_reprovision(target.clone(), false);
        } else if offer == Offer::ReportOnly {
            // Say where the offer lives, since it is not being made here.
            self.log(format!(
                "{device} is not provisioned for FlipperOS; Install will offer to \
                 reprovision it, or pick another target"
            ));
        }
    }

    /// Raise the reprovisioning prompt again for `target`, e.g. after it was
    /// dismissed. Re-probes first, so it never offers to fix something already
    /// fixed.
    pub fn request_reprovision(self: &Arc<Self>, target: provision::Target) {
        let this = Arc::clone(self);
        std::thread::spawn(move || {
            let label = target.label();
            let (scheme, origin) = provision::Scheme::resolve(&this.config);
            match provision::probe(&target, &scheme, &origin) {
                Err(e) => this.log(probe_failure(&label, &e)),
                Ok(status) if status.is_provisioned() => {
                    for line in status.report() {
                        this.log(line);
                    }
                    this.log(format!("{label}: already matches the Flipper scheme"));
                    this.update(|s| s.ufs = Some(status));
                }
                Ok(status) => {
                    let prompt = reprovision_prompt(&status, false);
                    this.update(|s| {
                        s.ufs = Some(status);
                        s.prompt = Some(prompt);
                    });
                }
            }
        });
    }

    /// Answer the pending prompt affirmatively.
    ///
    /// Taking the prompt is what makes this safe to call from both frontends at
    /// once: whichever gets there first clears it under the lock, and the other
    /// finds nothing to act on. Two simultaneous confirmations must not start two
    /// destructive operations.
    pub fn confirm_prompt(self: &Arc<Self>) {
        let Some(prompt) = self.take_prompt() else {
            return;
        };
        match prompt.kind {
            PromptKind::ReprovisionUfs {
                target,
                then_install,
            } => self.start_reprovision(target, then_install),
            PromptKind::EraseDisk { disk } => self.start_erase(disk),
        }
    }

    /// Dismiss the pending prompt without acting on it.
    pub fn dismiss_prompt(&self) {
        self.take_prompt();
    }

    /// Remove the pending prompt and hand it back, if there was one.
    fn take_prompt(&self) -> Option<Prompt> {
        let taken = self.state.lock().unwrap().prompt.take();
        if taken.is_some() {
            // Both frontends take the popup down off this snapshot.
            self.notify();
        }
        taken
    }

    /// Rewrite a UFS target's logical units on a worker thread, and with
    /// `then_install` go straight on to the install the operator asked for.
    /// Destructive on a device that holds data, so it only ever runs from a
    /// confirmed prompt or `--reprovision-ufs`.
    ///
    /// The installer is claimed before the thread starts, under the same lock
    /// that checks it is free, so two confirmations cannot both start one.
    fn start_reprovision(self: &Arc<Self>, target: provision::Target, then_install: bool) {
        {
            let mut state = self.state.lock().unwrap();
            if state.phase.is_busy() {
                drop(state);
                self.log("cannot reprovision while another operation is running");
                return;
            }
            // An install that follows on begins here, and so does its log.
            if then_install {
                state.run_log_start = state.log_seq;
            }
            state.phase = Phase::Provisioning;
        }
        self.notify();
        let this = Arc::clone(self);
        std::thread::spawn(move || {
            if this.reprovision(&target).is_err() {
                return;
            }
            if !then_install {
                this.end_provisioning();
                return;
            }
            // Straight from Provisioning to Installing, so nothing else can
            // start in between.
            if let Err(e) = this.start_install_from(Some(Phase::Provisioning)) {
                this.log(format!("cannot start install: {e}"));
                this.end_provisioning();
            }
        });
    }

    /// Hand the installer back once a reprovision is over, unless something
    /// else has taken it since.
    fn end_provisioning(&self) {
        self.update(|s| {
            if s.phase == Phase::Provisioning {
                s.phase = Phase::Ready;
            }
        });
    }

    /// Rewrite a UFS target's logical units on the calling thread, and
    /// re-enumerate storage afterwards. The caller has checked the installer is
    /// free, and decides what it does next: on success it is left in
    /// [`Phase::Provisioning`].
    fn reprovision(self: &Arc<Self>, target: &provision::Target) -> Result<(), String> {
        self.set_phase(Phase::Provisioning);
        let (scheme, origin) = provision::Scheme::resolve(&self.config);
        match provision::apply(&self.config, self, target, &scheme, &origin) {
            Ok(()) => {
                // The logical units may have changed size, been renamed by the
                // rescan, or — on a device that had none — appeared for the first
                // time, so the device list has to be rebuilt.
                self.rediscover_storage(target);
                Ok(())
            }
            Err(e) => {
                self.log(format!("reprovisioning failed: {e}"));
                self.set_phase(Phase::Failed(e.clone()));
                Err(e)
            }
        }
    }

    /// Re-enumerate storage after a device was reprovisioned, keeping the previous
    /// selection when it is still there and falling back to the same rule
    /// [`Self::discover`] uses when it is not — which is what picks up the brand
    /// new main logical unit of a device that had none.
    fn rediscover_storage(self: &Arc<Self>, target: &provision::Target) {
        let devices = storage_list();
        for d in &devices {
            self.log(format!("  found {}", d.summary()));
        }
        let preferred = self.snapshot().selection.target_device;
        let still_there = preferred
            .as_deref()
            .map(|p| devices.iter().any(|d| d.path == p))
            .unwrap_or(false);
        self.update(|s| {
            s.devices = devices;
            if !still_there {
                s.selection.target_device = s
                    .devices
                    .iter()
                    .find(|d| d.boot_rom_capable() && !d.removable)
                    .map(|d| d.path.clone());
            }
        });
        if let Some(path) = self.snapshot().selection.target_device {
            self.log(format!("target device: {path}"));
        }
        // Straight after a reprovision, so report the outcome rather than offering
        // to do it again. Re-resolve first: the device may have gained the logical
        // unit this target did not have.
        self.probe_ufs(&target.rediscovered(), Offer::ReportOnly);
    }

    // --- Disk tools ------------------------------------------------------

    /// Raise the confirmation prompt for erasing `disk`. Nothing is erased
    /// until the prompt is confirmed; an unknown or non-erasable disk, or a
    /// busy installer, is logged and raises nothing.
    pub fn request_erase(self: &Arc<Self>, disk: &str) {
        let mut refusal = None;
        self.update(|s| {
            if s.phase.is_busy() {
                refusal = Some(format!("the installer is busy ({})", s.phase.label()));
                return;
            }
            match disk::erasable_device(&s.devices, disk) {
                Ok(device) => {
                    let prompt = erase_prompt(&device.clone());
                    s.prompt = Some(prompt);
                }
                Err(e) => refusal = Some(e),
            }
        });
        if let Some(e) = refusal {
            self.log(format!("cannot erase {disk}: {e}"));
        }
    }

    /// Run the erase a confirmed prompt asked for, on a worker thread. The
    /// installer is claimed before the thread starts, so a second confirmation
    /// or an install cannot slip in between.
    fn start_erase(self: &Arc<Self>, disk: String) {
        let device = match self.claim_erase(&disk) {
            Ok(device) => device,
            Err(_) => return,
        };
        let this = Arc::clone(self);
        std::thread::spawn(move || {
            let _ = this.run_erase(device);
        });
    }

    /// Erase one of the discovered storage devices (`blkdiscard -f`, or only
    /// the log in dry-run), on the calling thread.
    ///
    /// The device must be one discovery found and the boot ROM can boot from,
    /// and only its exact node is accepted. The installer is claimed under the
    /// lock that checks it is free, so two erases cannot run at once. Errors
    /// are logged and returned; the caller decides how to report them.
    pub fn erase_disk(self: &Arc<Self>, disk: &str) -> Result<(), String> {
        let device = self.claim_erase(disk)?;
        self.run_erase(device)
    }

    /// Validate `disk` against the discovered devices and take the installer
    /// for an erase, under one lock.
    fn claim_erase(self: &Arc<Self>, disk: &str) -> Result<StorageDevice, String> {
        let device = {
            let mut state = self.state.lock().unwrap();
            if state.phase.is_busy() {
                let e = format!("the installer is busy ({})", state.phase.label());
                drop(state);
                self.log(format!("cannot erase {disk}: {e}"));
                return Err(e);
            }
            let device = match disk::erasable_device(&state.devices, disk) {
                Ok(device) => device.clone(),
                Err(e) => {
                    drop(state);
                    self.log(format!("cannot erase {disk}: {e}"));
                    return Err(e);
                }
            };
            state.run_log_start = state.log_seq;
            state.phase = Phase::Erasing;
            device
        };
        self.notify();
        self.log(format!(
            "erasing {} ({} {}, {})",
            device.path,
            device.kind.as_str(),
            device.model.trim(),
            human_bytes(device.size_bytes)
        ));
        Ok(device)
    }

    /// Run the wipe for a claimed erase and settle the phase afterwards.
    fn run_erase(self: &Arc<Self>, device: StorageDevice) -> Result<(), String> {
        match (self.disk_wiper)(&self.config, self, &device) {
            Ok(()) => {
                if self.config.dry_run {
                    self.log(format!("dry run: {} was not erased", device.path));
                } else {
                    self.log(format!("erased {}", device.path));
                }
                self.update(|s| {
                    if s.phase == Phase::Erasing {
                        s.phase = Phase::Ready;
                    }
                });
                Ok(())
            }
            Err(e) => {
                self.log(format!("erasing {} failed: {e}", device.path));
                self.update(|s| {
                    if s.phase == Phase::Erasing {
                        s.phase = Phase::Failed(e.clone());
                    }
                });
                Err(e)
            }
        }
    }

    /// Install from the custom flow's builds as they stand: those picked by
    /// hand, and for the rest the ones the catalog defaulted to. This is what
    /// leaving the component list with Done means — the operator has seen the
    /// set — so it switches out of bundle mode even when nothing was picked.
    /// A build whose profiles are not read yet gets them all selected once they
    /// are.
    pub fn use_custom_builds(&self) {
        self.update(|s| {
            if s.selection.mode != InstallMode::Custom {
                s.selection.mode = InstallMode::Custom;
                s.select_all_profiles();
            }
        });
    }

    /// Pick a U-Boot build by hand, which is only meaningful for the custom flow,
    /// so it switches out of bundle mode. Its manifest is read in the background
    /// for the image's size and digest.
    pub fn select_uboot(self: &Arc<Self>, id: &str) {
        self.update(|s| {
            s.selection.mode = InstallMode::Custom;
            s.selection.uboot = Some(id.to_string());
        });
        let this = Arc::clone(self);
        let id = id.to_string();
        std::thread::spawn(move || this.load_uboot_contents(&id));
    }

    /// Pick a Falcon boot menu build by hand. Like [`Self::select_uboot`], this
    /// is the custom flow, and the manifest is read in the background.
    pub fn select_boot_menu(self: &Arc<Self>, id: &str) {
        self.update(|s| {
            s.selection.mode = InstallMode::Custom;
            s.selection.boot_menu = Some(id.to_string());
        });
        let this = Arc::clone(self);
        let id = id.to_string();
        std::thread::spawn(move || this.load_boot_menu_contents(&id));
    }

    /// Pick a Falcon recovery build by hand, the counterpart of
    /// [`Self::select_boot_menu`].
    pub fn select_recovery(self: &Arc<Self>, id: &str) {
        self.update(|s| {
            s.selection.mode = InstallMode::Custom;
            s.selection.recovery = Some(id.to_string());
        });
        let this = Arc::clone(self);
        let id = id.to_string();
        std::thread::spawn(move || this.load_recovery_contents(&id));
    }

    /// Pick an MCU firmware build by hand, the counterpart of
    /// [`Self::select_recovery`].
    pub fn select_mcu(self: &Arc<Self>, id: &str) {
        self.update(|s| {
            s.selection.mode = InstallMode::Custom;
            s.selection.mcu = Some(id.to_string());
        });
        let this = Arc::clone(self);
        let id = id.to_string();
        std::thread::spawn(move || this.load_mcu_contents(&id));
    }

    /// Pick a snapshot build by hand, selecting all its extra profiles, and load
    /// its profiles in the background if not already loaded. Like
    /// [`Self::select_uboot`], this is the custom flow.
    pub fn select_snapshot_build(self: &Arc<Self>, id: &str) {
        self.update(|s| {
            s.selection.mode = InstallMode::Custom;
            s.selection.snapshot_build = Some(id.to_string());
            s.select_all_profiles();
        });
        let loaded = self
            .snapshot()
            .snapshot_builds
            .iter()
            .find(|b| b.id == id)
            .map(|b| b.loaded)
            .unwrap_or(true);
        if loaded {
            return;
        }
        let this = Arc::clone(self);
        let id = id.to_string();
        std::thread::spawn(move || this.load_profiles(&id));
    }

    /// Toggle an extra profile on/off. The base is always deployed and cannot be
    /// toggled.
    pub fn toggle_profile(&self, name: &str, on: bool) {
        self.update(|s| {
            let base = s.selected_build().and_then(|b| b.base());
            if base.is_some_and(|b| b.name == name) {
                return;
            }
            s.selection.profiles.retain(|p| p != name);
            if on {
                s.selection.profiles.push(name.to_string());
            }
        });
    }

    /// Select all extra profiles of the current build, or none.
    pub fn select_all_profiles(&self, on: bool) {
        self.update(|s| {
            if on {
                s.select_all_profiles();
            } else {
                s.selection.profiles.clear();
            }
        });
    }

    // --- Installation ----------------------------------------------------

    /// Install what the operator selected in the menus, on a background thread.
    /// Progress and log updates are pushed to both frontends via the subscriber
    /// mechanism.
    ///
    /// A UFS target is checked against the provisioning scheme first, whoever
    /// chose it. One that does not match cannot hold an installation, and the
    /// install would only find that out at its first guard. So instead of
    /// starting, this raises the offer to reprovision it, and confirming that
    /// goes on to install. With `--reprovision-ufs` it reprovisions without
    /// asking. Reading the device takes a round trip to it, so all of this runs
    /// off the caller's thread.
    pub fn start_install(self: &Arc<Self>) {
        {
            let state = self.state.lock().unwrap();
            let refused = if state.phase.is_busy() {
                Some(format!("the installer is busy ({})", state.phase.label()))
            } else if !state.selection_complete() {
                Some("incomplete selection".to_string())
            } else {
                None
            };
            drop(state);
            if let Some(e) = refused {
                self.log(format!("cannot start install: {e}"));
                return;
            }
        }
        let this = Arc::clone(self);
        std::thread::spawn(move || this.install_or_offer_reprovision());
    }

    /// The worker half of [`Self::start_install`].
    fn install_or_offer_reprovision(self: &Arc<Self>) {
        let status = match self.probe_selected_ufs() {
            Ok(status) => status,
            // Not fatal: the install's own boot-LU guard still refuses a device
            // the bootloader cannot be written to.
            Err(e) => {
                self.log(e);
                None
            }
        };
        if let Some(status) = status.filter(|s| !s.is_provisioned()) {
            let target = status.target.clone();
            if self.config.ufs_reprovision {
                self.log(format!(
                    "{}: --reprovision-ufs given, reprovisioning before installing",
                    target.label()
                ));
                self.start_reprovision(target, true);
            } else {
                let prompt = reprovision_prompt(&status, true);
                self.update(|s| s.prompt = Some(prompt));
            }
            return;
        }
        if let Err(e) = self.try_start_install() {
            self.log(format!("cannot start install: {e}"));
        }
    }

    /// Read how the selected target's UFS device compares to the scheme, and
    /// publish it. `None` for a target that is not UFS, or with the check off.
    fn probe_selected_ufs(&self) -> Result<Option<provision::Status>, String> {
        if !self.config.ufs_check {
            return Ok(None);
        }
        let Some(path) = self
            .snapshot()
            .target()
            .filter(|d| d.kind == StorageKind::Ufs)
            .map(|d| d.path.clone())
        else {
            return Ok(None);
        };
        let (scheme, origin) = provision::Scheme::resolve(&self.config);
        let status = (self.ufs_probe)(&path, &scheme, &origin)?;
        self.update(|s| {
            if s.selection.target_device.as_deref() == Some(path.as_str()) {
                s.ufs = Some(status.clone());
            }
        });
        Ok(Some(status))
    }

    /// Start the installation, or say why it cannot start.
    ///
    /// The check and the move to [`Phase::Installing`] happen under one lock, so
    /// of two requests racing each other — a double submit, or two frontends
    /// pressing Install at once — exactly one starts a run. Unlike
    /// [`Self::start_install`] this does not look at the target's provisioning.
    pub fn try_start_install(self: &Arc<Self>) -> Result<(), String> {
        self.start_install_from(None)
    }

    /// [`Self::try_start_install`], optionally taking the installer over from
    /// `handover` — an upload in [`Phase::Receiving`] or a reprovision in
    /// [`Phase::Provisioning`] — which only the operation holding it may do.
    fn start_install_from(self: &Arc<Self>, handover: Option<Phase>) -> Result<(), String> {
        {
            let mut state = self.state.lock().unwrap();
            let handover = handover.as_ref() == Some(&state.phase);
            if state.phase.is_busy() && !handover {
                return Err(format!("the installer is busy ({})", state.phase.label()));
            }
            if !state.selection_complete() {
                return Err("incomplete selection".to_string());
            }
            // Taken over from an upload or a reprovision, the run began with
            // that, and its log with it.
            if !handover {
                state.run_log_start = state.log_seq;
            }
            state.phase = Phase::Installing;
            state.progress = 0.0;
        }
        self.notify();
        let this = Arc::clone(self);
        // The outcome is logged before the phase announces it, so whoever stops
        // reading the log when the phase changes has read all of it.
        std::thread::spawn(move || match install::run(&this) {
            Ok(()) => {
                this.set_progress(1.0);
                this.log("installation complete");
                this.set_phase(Phase::Done);
            }
            Err(e) => {
                this.log(format!("installation failed: {e}"));
                this.set_phase(Phase::Failed(e.to_string()));
            }
        });
        Ok(())
    }

    // --- Headless installs ----------------------------------------------

    /// Claim the installer for a bundle upload: [`Phase::Receiving`] until the
    /// returned guard is dropped, or until [`Self::install_request`] turns it
    /// into an install. Refused while anything else is running, including
    /// another upload, but not while the installer is still looking for
    /// bundles of its own: an upload needs none of them.
    pub fn begin_receiving(&self) -> Result<Receiving<'_>, String> {
        {
            let mut state = self.state.lock().unwrap();
            if !state.phase.accepts_upload() {
                return Err(format!("the installer is busy ({})", state.phase.label()));
            }
            state.run_log_start = state.log_seq;
            state.phase = Phase::Receiving;
            state.progress = 0.0;
        }
        self.notify();
        Ok(Receiving { ctrl: self })
    }

    /// Select everything `req` names and start the install, on the calling
    /// thread, the way an operator would through the menus — or say why not.
    ///
    /// Unlike the menu actions, nothing here is left to a background thread: the
    /// bundle is resolved and the UFS target checked before this returns, so the
    /// caller learns about a bad request rather than finding an incomplete
    /// selection later. Called while holding [`Receiving`], whose phase it takes
    /// over; otherwise the installer must be idle.
    pub fn install_request(self: &Arc<Self>, req: &InstallRequest) -> Result<(), String> {
        {
            let state = self.state.lock().unwrap();
            if state.phase.is_busy() && state.phase != Phase::Receiving {
                return Err(format!("the installer is busy ({})", state.phase.label()));
            }
        }

        // The bundle: list it among the local ones, so it survives a Refresh and
        // both frontends show what is being installed, then resolve it here.
        let root = req.bundle_root.trim_end_matches('/').to_string();
        {
            let mut extra = self.extra_bundles.lock().unwrap();
            if !extra.contains(&root) {
                extra.push(root.clone());
            }
        }
        self.load_local();
        if self.snapshot().bundle_ref_by_id(&root).is_none() {
            return Err(format!("{root} does not hold a bundle"));
        }
        self.update(|s| {
            s.selection.mode = InstallMode::Bundle;
            s.selection.bundle = Some(root.clone());
            s.bundle = None;
            s.bundle_error = None;
        });
        self.load_bundle(&root);
        if let Some(e) = self.snapshot().bundle_error {
            return Err(e);
        }
        self.update(|s| s.selection.profiles = req.profiles.clone());

        // The target.
        if let Some(path) = &req.target {
            let state = self.snapshot();
            let Some(device) = state.devices.iter().find(|d| &d.path == path) else {
                return Err(format!("{path} is not an installable device"));
            };
            // The install would refuse it too, but only after the request had
            // been taken; say so while the caller can still pick another.
            if !device.boot_rom_capable() {
                return Err(format!(
                    "{} is not a device the boot ROM can boot from",
                    device.summary()
                ));
            }
            self.update(|s| {
                s.selection.target_device = Some(path.clone());
                s.ufs = None;
            });
            self.log(format!("target device: {path}"));
        }
        self.ensure_ufs_ready(req.reprovision_ufs)?;

        self.start_install_from(Some(Phase::Receiving))
    }

    /// Bring the target's UFS device in line before a headless install, which
    /// has nobody to answer the prompt the menus would raise.
    ///
    /// With `reprovision` a mismatched target is rewritten, and with no target
    /// at all a blank UFS device is provisioned (which is what creates one).
    /// Without it a mismatch refuses the request: the install would only fail
    /// at its first guard, and the caller can still resend it asking for the
    /// reprovision.
    fn ensure_ufs_ready(self: &Arc<Self>, reprovision: bool) -> Result<(), String> {
        if !self.config.ufs_check {
            return Ok(());
        }
        let state = self.snapshot();
        let (scheme, origin) = provision::Scheme::resolve(&self.config);
        let status = match &state.selection.target_device {
            Some(path) => {
                let is_ufs = state
                    .devices
                    .iter()
                    .any(|d| &d.path == path && d.kind == StorageKind::Ufs);
                if !is_ufs {
                    return Ok(());
                }
                (self.ufs_probe)(path, &scheme, &origin)?
            }
            None if reprovision => match ufs::endpoints()
                .iter()
                .map(provision::Target::for_endpoint)
                .find(|t| t.disk.is_none())
            {
                Some(blank) => provision::probe(&blank, &scheme, &origin)
                    .map_err(|e| probe_failure(&blank.label(), &e))?,
                None => return Err("no target device".to_string()),
            },
            None => return Err("no target device".to_string()),
        };
        let target = status.target.clone();
        for line in status.report() {
            self.log(line);
        }
        let provisioned = status.is_provisioned();
        self.update(|s| s.ufs = Some(status));
        if provisioned {
            return Ok(());
        }
        if !reprovision {
            return Err(format!(
                "{} is not provisioned for FlipperOS; send ufs=reprovision to rewrite it \
                 (everything on it is lost)",
                target.label()
            ));
        }
        self.log(format!(
            "{}: reprovisioning, as the request asked",
            target.label()
        ));
        let done = self.reprovision(&target);
        // The upload still holds the installer, and its own request is what
        // takes it on to the install.
        self.update(|s| {
            if s.phase == Phase::Provisioning {
                s.phase = Phase::Receiving;
            }
        });
        done?;
        if self.snapshot().selection.target_device.is_none() {
            return Err("no target device after provisioning".to_string());
        }
        Ok(())
    }
}

/// The prompt offering to bring a UFS target to the Flipper scheme. Built in one
/// place so the wording cannot drift between the paths that raise it.
///
/// With `then_install` it is the Install action that raised it, and confirming
/// goes on to install once the device is rewritten, so the title says both.
fn reprovision_prompt(status: &provision::Status, then_install: bool) -> Prompt {
    let verb = if status.is_blank() {
        "Provision"
    } else {
        "Reprovision"
    };
    Prompt {
        kind: PromptKind::ReprovisionUfs {
            target: status.target.clone(),
            then_install,
        },
        // A device with no logical units is being set up, not rewritten, and the
        // title should not imply there is something there to lose.
        title: if then_install {
            format!("{verb} UFS and install?")
        } else {
            format!("{verb} UFS?")
        },
        lines: status.prompt_lines(),
        // Both captions have to fit a 48 px soft-button slot on the device's
        // screen, which "Reprovision" overflows. The title and the body say what
        // confirming does; the button only has to say that it does it.
        confirm: "Confirm".to_string(),
        cancel: "Cancel".to_string(),
    }
}

/// The question asked before a whole disk is erased. Carries the exact device
/// node in its [`PromptKind`], so confirming cannot act on another disk.
fn erase_prompt(device: &StorageDevice) -> Prompt {
    let model = device.model.trim();
    let what = if model.is_empty() {
        format!(
            "{} ({}, {})",
            device.path,
            device.kind.as_str(),
            human_bytes(device.size_bytes)
        )
    } else {
        format!(
            "{} ({}, {}, {})",
            device.path,
            device.kind.as_str(),
            model,
            human_bytes(device.size_bytes)
        )
    };
    Prompt {
        kind: PromptKind::EraseDisk {
            disk: device.path.clone(),
        },
        title: "Erase disk?".to_string(),
        lines: vec![
            format!("ALL DATA ON {what} WILL BE PERMANENTLY LOST."),
            "All partitions and filesystems on it are erased. This cannot be undone.".to_string(),
        ],
        // Both captions have to fit a 48 px soft-button slot on the device's
        // screen; the title and body say what confirming does.
        confirm: "Confirm".to_string(),
        cancel: "Cancel".to_string(),
    }
}

/// Why a UFS provisioning probe came back empty. Never fatal: the check is
/// advisory, and [`crate::core::install`]'s own boot-LU guard is what refuses a
/// device the bootloader cannot be written to.
fn probe_failure(path: &str, e: &str) -> String {
    format!("warning: cannot read {path}'s UFS provisioning: {e}")
}

/// Enumerate local storage; kept as a free function so tests and the
/// [`Controller`] share one implementation.
fn storage_list() -> Vec<StorageDevice> {
    crate::core::storage::enumerate(crate::core::storage::MIN_TARGET_SIZE_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn dry_run_reaches_the_frontends_through_the_snapshot() {
        let ctrl = Controller::new(Config {
            dry_run: true,
            ..Config::default()
        });
        assert!(ctrl.snapshot().dry_run);

        let ctrl = Controller::new(Config {
            dry_run: false,
            ..Config::default()
        });
        assert!(!ctrl.snapshot().dry_run);
    }

    #[test]
    fn only_one_frontend_can_answer_a_prompt() {
        // Both frontends show the same prompt, so both can be pressed at once. A
        // destructive action must run for the first answer only.
        let ctrl = Controller::new(Config::default());
        let seen = Arc::new(AtomicUsize::new(0));
        {
            let seen = Arc::clone(&seen);
            ctrl.subscribe(move |s| {
                if s.prompt.is_none() {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
        ctrl.update(|s| {
            s.prompt = Some(Prompt {
                kind: PromptKind::ReprovisionUfs {
                    target: provision::Target::for_test("/dev/sda"),
                    then_install: true,
                },
                title: "Reprovision UFS?".to_string(),
                lines: vec!["ALL DATA WILL BE LOST.".to_string()],
                confirm: "Confirm".to_string(),
                cancel: "Cancel".to_string(),
            });
        });
        assert!(ctrl.snapshot().prompt.is_some());
        let before = seen.load(Ordering::SeqCst);

        assert!(ctrl.take_prompt().is_some(), "the first answer wins");
        assert!(ctrl.take_prompt().is_none(), "the second finds it gone");
        assert!(ctrl.snapshot().prompt.is_none());
        // Clearing it is broadcast, so the other frontend's popup comes down;
        // taking nothing broadcasts nothing.
        assert_eq!(seen.load(Ordering::SeqCst), before + 1);
    }

    /// A media mirror of `mcu-firmware/` with one f1 build per `(sha, mtime,
    /// branch)`, listed through the catalog as `refresh_catalog` lists it.
    fn mcu_mirror(name: &str, builds: &[(&str, &str, &str)]) -> Vec<ImageBuild> {
        let root = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&root);
        let top = root.join("mcu-firmware");
        let mut dirs = Vec::new();
        for (sha, mtime, branch) in builds {
            let dir = format!("mcu={sha}/");
            std::fs::create_dir_all(top.join(&dir)).unwrap();
            std::fs::write(
                top.join(&dir).join("manifest.json"),
                format!(
                    r#"{{ "sourcestamps": [ {{ "codebase": "mcu-firmware", "branch": "{branch}" }} ],
                         "files": [ {{ "path": "f1/flipperone-mcu-firmware.uf2", "size": 1 }} ] }}"#
                ),
            )
            .unwrap();
            dirs.push(format!(r#"{{ "name": "{dir}", "mtime": "{mtime}" }}"#));
        }
        std::fs::write(
            top.join("manifest.json"),
            format!(r#"{{ "directories": [ {} ] }}"#, dirs.join(", ")),
        )
        .unwrap();
        let origin = catalog::Origin::Media {
            device: "/dev/sdz1".to_string(),
            root: root.to_string_lossy().into_owned(),
        };
        catalog::mcu_builds(&origin, "f1", 100)
    }

    #[test]
    fn a_listing_that_failed_is_fetched_again_when_asked_again() {
        // Opening a level before the network is up must not leave it failed
        // until somebody thinks of Refresh.
        let ctrl = Controller::new(Config {
            bundle_index_url: std::env::temp_dir()
                .join("flipperos-controller-no-index.json")
                .to_string_lossy()
                .into_owned(),
            ..fixture_config("flipperos-controller-retry", false)
        });
        ctrl.ensure_loaded(LoadRequest::Index);
        for _ in 0..200 {
            if matches!(ctrl.snapshot().catalog.channels.state, LoadState::Failed(_))
                && ctrl.inflight.lock().unwrap().is_empty()
            {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the failed index fetch is still deduped");
    }

    #[test]
    fn a_refresh_already_running_is_not_started_twice() {
        let ctrl = Controller::new(fixture_config("flipperos-controller-refreshing", false));
        ctrl.refreshing.store(true, Ordering::SeqCst);
        assert!(!ctrl.refresh_sources(), "skipped while another runs");
        ctrl.refreshing.store(false, Ordering::SeqCst);
    }

    #[test]
    fn the_custom_catalog_waits_for_its_flow_and_lists_a_handful() {
        // An image server, as a directory, publishing a dozen U-Boot builds.
        let root = std::env::temp_dir().join("flipperos-controller-catalog");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("u-boot")).unwrap();
        let dirs: Vec<String> = (10..22)
            .map(|day| {
                format!(r#"{{ "name": "u={day:04x}/", "mtime": "2026-11-{day}T00:00:00Z" }}"#)
            })
            .collect();
        std::fs::write(
            root.join("u-boot/manifest.json"),
            format!(r#"{{ "directories": [ {} ] }}"#, dirs.join(", ")),
        )
        .unwrap();
        let config = Config {
            server_url: root.to_string_lossy().into_owned(),
            bundle_index_url: root.join("no-index.json").to_string_lossy().into_owned(),
            ..fixture_config("flipperos-controller-catalog", false)
        };

        // A bundle install reads none of it, however often it refreshes.
        let ctrl = Controller::new(config.clone());
        ctrl.refresh_sources();
        assert_eq!(ctrl.snapshot().custom_catalog, LoadState::Idle);
        assert!(ctrl.snapshot().uboot_builds.is_empty());

        // Opening the flow reads it: the newest few, not the whole history.
        ctrl.refresh_catalog();
        let s = ctrl.snapshot();
        assert_eq!(s.custom_catalog, LoadState::Loaded);
        assert_eq!(s.uboot_builds.len(), config.custom_builds);
        assert_eq!(s.uboot_builds[0].mtime, "2026-11-21T00:00:00Z");
        // From then on a Refresh keeps it current.
        ctrl.update(|s| s.uboot_builds.clear());
        ctrl.refresh_sources();
        assert_eq!(ctrl.snapshot().uboot_builds.len(), config.custom_builds);

        // Starting on the custom flow reads it straight away.
        let ctrl = Controller::new(Config {
            mode: InstallMode::Custom,
            custom_builds: 3,
            ..config
        });
        ctrl.refresh_sources();
        assert_eq!(ctrl.snapshot().custom_catalog, LoadState::Loaded);
        assert_eq!(ctrl.snapshot().uboot_builds.len(), 3);
    }

    #[test]
    fn the_mcu_firmware_defaults_to_the_newest_dev_build() {
        let ctrl = Controller::new(Config::default());
        ctrl.update(|s| {
            s.mcu_builds = mcu_mirror(
                "flipperos-controller-mcu-dev",
                &[
                    ("cccc", "2026-11-11T00:00:00Z", "hedger/updater"),
                    ("bbbb", "2026-11-10T00:00:00Z", "dev"),
                    ("aaaa", "2026-11-09T00:00:00Z", "dev"),
                ],
            );
        });
        ctrl.default_mcu_build();
        let s = ctrl.snapshot();
        assert_eq!(s.selection.mcu.as_deref(), Some("mcu=bbbb/"));
        // Reading stops at the pick, so the older builds stay unread.
        let loaded: Vec<bool> = s.mcu_builds.iter().map(|b| b.loaded).collect();
        assert_eq!(loaded, [true, true, false]);

        // A pick the operator already made is kept.
        let ctrl = Controller::new(Config::default());
        ctrl.update(|s| {
            s.mcu_builds = mcu_mirror(
                "flipperos-controller-mcu-kept",
                &[("bbbb", "2026-11-10T00:00:00Z", "dev")],
            );
            s.selection.mcu = Some("mcu=elsewhere/".to_string());
        });
        ctrl.default_mcu_build();
        assert_eq!(
            ctrl.snapshot().selection.mcu.as_deref(),
            Some("mcu=elsewhere/")
        );
    }

    #[test]
    fn no_dev_mcu_build_means_no_default() {
        let ctrl = Controller::new(Config::default());
        ctrl.update(|s| {
            s.mcu_builds = mcu_mirror(
                "flipperos-controller-mcu-nodev",
                &[
                    ("cccc", "2026-11-11T00:00:00Z", "hedger/updater"),
                    ("bbbb", "2026-11-10T00:00:00Z", "refs/pull/240/head"),
                ],
            );
        });
        ctrl.default_mcu_build();
        let s = ctrl.snapshot();
        assert_eq!(s.selection.mcu, None);
        assert!(s.log.iter().any(|l| l.contains("none of the 2 newest")));
    }

    #[test]
    fn log_lines_are_numbered_across_the_buffer_cap() {
        let ctrl = Controller::new(Config::default());
        ctrl.log("one");
        ctrl.log("two");
        let s = ctrl.snapshot();
        assert_eq!(s.log_seq, 2);
        assert_eq!(
            s.log_since(0),
            (0, &["one".to_string(), "two".to_string()][..])
        );
        assert_eq!(s.log_since(1), (0, &["two".to_string()][..]));
        assert_eq!(s.log_since(2).1.len(), 0);
        // A cursor from some other numbering is simply up to date.
        assert_eq!(s.log_since(99), (0, &[][..]));

        // Past the cap the front of the buffer is gone, and a reader whose
        // cursor points into it learns how many lines it missed.
        for i in 0..600 {
            ctrl.log(format!("line {i}"));
        }
        let s = ctrl.snapshot();
        assert_eq!(s.log_seq, 602);
        assert_eq!(s.log.len(), 500);
        let (dropped, lines) = s.log_since(2);
        assert_eq!(dropped, 100);
        assert_eq!(lines.len(), 500);
        assert_eq!(lines[0], "line 100");
        let (dropped, lines) = s.log_since(600);
        assert_eq!(dropped, 0);
        assert_eq!(lines, ["line 598".to_string(), "line 599".to_string()]);
    }

    #[test]
    fn an_install_is_refused_while_another_runs() {
        let ctrl = Controller::new(Config::default());
        ctrl.update(|s| s.phase = Phase::Ready);
        assert_eq!(
            ctrl.try_start_install(),
            Err("incomplete selection".to_string())
        );
        ctrl.update(|s| s.phase = Phase::Installing);
        let err = ctrl.try_start_install().unwrap_err();
        assert!(err.contains("busy"), "{err}");
        // Refused requests leave the running install's phase alone.
        assert_eq!(ctrl.snapshot().phase, Phase::Installing);
    }

    /// An unpacked bundle with a generic U-Boot and two profiles.
    fn bundle_fixture(name: &str) -> String {
        let root = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("manifest.json"),
            r#"{ "schema": 1, "bundle": { "name": "t", "version": "1" }, "files": [
                 { "path": "u-boot/generic/u-boot-rockchip.bin", "size": 5 },
                 { "path": "profile-packs/Minimal_9_stock_pack.zst", "size": 4 },
                 { "path": "profile-packs/Desktop_9_stock_inc_pack.zst", "size": 3 },
                 { "path": "profile-packs/Router_9_stock_inc_pack.zst", "size": 3 } ] }"#,
        )
        .unwrap();
        root.to_string_lossy().into_owned()
    }

    fn fixture_config(name: &str, ufs_check: bool) -> Config {
        Config {
            automount: false,
            ufs_check,
            cache_dir: std::env::temp_dir()
                .join(format!("{name}-cache"))
                .to_string_lossy()
                .into_owned(),
            ..Config::default()
        }
    }

    fn fake_device(path: &str, kind: StorageKind) -> StorageDevice {
        StorageDevice {
            path: path.into(),
            kind,
            model: "fake".into(),
            size_bytes: 32 << 30,
            removable: false,
            logical_block_size: 512,
        }
    }

    /// An unpacked bundle with a generic U-Boot and two profiles, and a
    /// controller that sees one eMMC to install it onto.
    fn headless_fixture(name: &str) -> (Arc<Controller>, String) {
        let root = bundle_fixture(name);
        let ctrl = Controller::new(fixture_config(name, false));
        ctrl.update(|s| {
            s.phase = Phase::Ready;
            s.devices = vec![fake_device("/dev/fake-emmc", StorageKind::Emmc)];
        });
        (ctrl, root)
    }

    /// The hands-off flow up to Install: the installer found one target and
    /// selected it itself, and the bundle is picked, the way a plain run leaves
    /// things. The target's UFS provisioning reads as the Foresee's, as shipped
    /// or provisioned; `probes` counts the reads.
    fn hands_off_fixture(
        name: &str,
        kind: StorageKind,
        provisioned: bool,
        probes: &Arc<AtomicUsize>,
    ) -> Arc<Controller> {
        let root = bundle_fixture(name);
        let counter = Arc::clone(probes);
        let ctrl = Controller::with_ufs_probe(fixture_config(name, true), move |disk, _, _| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(provision::Status::foresee_for_test(disk, provisioned))
        });
        ctrl.update(|s| {
            s.phase = Phase::Ready;
            s.devices = vec![fake_device("/dev/fake-target", kind)];
            s.selection.target_device = Some("/dev/fake-target".into());
        });
        ctrl.extra_bundles.lock().unwrap().push(root.clone());
        ctrl.load_local();
        ctrl.update(|s| {
            s.selection.mode = InstallMode::Bundle;
            s.selection.bundle = Some(root.clone());
        });
        ctrl.load_bundle(&root);
        assert!(ctrl.snapshot().can_install(), "the fixture is installable");
        ctrl
    }

    /// Wait for Install's worker to either raise a prompt or start a run.
    fn wait_for_install_outcome(ctrl: &Controller) {
        for _ in 0..200 {
            let s = ctrl.snapshot();
            if s.prompt.is_some() || s.phase != Phase::Ready {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("Install neither prompted nor started");
    }

    #[test]
    fn install_offers_to_reprovision_an_auto_selected_ufs_target() {
        // Issue #3: the target was picked by the installer, never by the
        // operator, so its startup probe only reported. Install must still ask
        // before going anywhere near the device.
        let probes = Arc::new(AtomicUsize::new(0));
        let ctrl = hands_off_fixture(
            "flipperos-controller-hands-off-ufs",
            StorageKind::Ufs,
            false,
            &probes,
        );
        ctrl.start_install();
        wait_for_install_outcome(&ctrl);

        let s = ctrl.snapshot();
        assert_eq!(probes.load(Ordering::SeqCst), 1, "Install reads the device");
        assert_eq!(s.phase, Phase::Ready, "nothing starts before the answer");
        let prompt = s.prompt.clone().expect("the reprovisioning offer");
        assert_eq!(prompt.title, "Reprovision UFS and install?");
        assert!(
            prompt.lines[0].contains("WILL BE PERMANENTLY LOST"),
            "{prompt:?}"
        );
        assert!(matches!(
            prompt.kind,
            PromptKind::ReprovisionUfs {
                then_install: true,
                ..
            }
        ));
        // The summary says what Install is going to do, now that it is known.
        assert_eq!(s.install_status_label(), "reprovision");

        // Declining leaves the device alone and the installer idle.
        ctrl.dismiss_prompt();
        assert_eq!(ctrl.snapshot().phase, Phase::Ready);
    }

    #[test]
    fn install_goes_ahead_on_a_provisioned_ufs_target() {
        let probes = Arc::new(AtomicUsize::new(0));
        let ctrl = hands_off_fixture(
            "flipperos-controller-hands-off-provisioned",
            StorageKind::Ufs,
            true,
            &probes,
        );
        ctrl.start_install();
        wait_for_install_outcome(&ctrl);
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        assert!(ctrl.snapshot().prompt.is_none(), "nothing to ask");
        wait_until_idle(&ctrl);
        assert_ne!(ctrl.snapshot().phase, Phase::Ready, "the run happened");
    }

    #[test]
    fn install_never_probes_a_target_that_is_not_ufs() {
        let probes = Arc::new(AtomicUsize::new(0));
        let ctrl = hands_off_fixture(
            "flipperos-controller-hands-off-emmc",
            StorageKind::Emmc,
            false,
            &probes,
        );
        ctrl.start_install();
        wait_for_install_outcome(&ctrl);
        wait_until_idle(&ctrl);
        assert_eq!(probes.load(Ordering::SeqCst), 0);
        assert!(ctrl.snapshot().prompt.is_none());
    }

    fn wait_until_idle(ctrl: &Controller) {
        for _ in 0..200 {
            if !ctrl.snapshot().phase.is_busy() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("the install never finished");
    }

    #[test]
    fn a_headless_request_takes_over_from_its_upload() {
        let (ctrl, root) = headless_fixture("flipperos-controller-headless");
        let receiving = ctrl.begin_receiving().unwrap();
        assert_eq!(ctrl.snapshot().phase, Phase::Receiving);
        // Only one upload at a time, and nothing else while it runs.
        assert!(ctrl.begin_receiving().is_err());
        assert!(ctrl.try_start_install().is_err());

        ctrl.install_request(&InstallRequest {
            bundle_root: root.clone(),
            target: Some("/dev/fake-emmc".into()),
            profiles: vec!["Router".into()],
            reprovision_ufs: false,
        })
        .unwrap();
        let s = ctrl.snapshot();
        assert_ne!(s.phase, Phase::Receiving);
        assert_eq!(s.selection.bundle.as_deref(), Some(root.as_str()));
        assert_eq!(s.selection.target_device.as_deref(), Some("/dev/fake-emmc"));
        // The request's profiles, not the select-all a fresh bundle gets.
        assert_eq!(s.selection.profiles, ["Router"]);
        // The upload is listed among the local bundles, and stays there.
        assert!(s.catalog.local.items.iter().any(|b| b.id == root));

        // Letting go of the upload must not knock the install off its phase.
        drop(receiving);
        assert_ne!(ctrl.snapshot().phase, Phase::Ready);
        wait_until_idle(&ctrl);
        ctrl.load_local();
        assert!(ctrl
            .snapshot()
            .catalog
            .local
            .items
            .iter()
            .any(|b| b.id == root));
    }

    #[test]
    fn an_upload_need_not_wait_for_the_search_for_bundles() {
        let (ctrl, _) = headless_fixture("flipperos-controller-searching");
        // Discovery proper is another matter: the upload is checked against it.
        ctrl.update(|s| s.phase = Phase::Discovering);
        assert!(ctrl.begin_receiving().is_err());

        // Where discovery leaves it: the hardware known, the search under way.
        ctrl.begin_search();
        assert_eq!(ctrl.snapshot().phase, Phase::Searching);
        assert!(ctrl.try_start_install().is_err());

        // An upload that comes to nothing hands back the search still running.
        drop(ctrl.begin_receiving().unwrap());
        assert_eq!(ctrl.snapshot().phase, Phase::Searching);

        // The search ends under an upload: the upload hands back an idle one.
        let receiving = ctrl.begin_receiving().unwrap();
        ctrl.end_search();
        assert_eq!(ctrl.snapshot().phase, Phase::Receiving);
        drop(receiving);
        assert_eq!(ctrl.snapshot().phase, Phase::Ready);
    }

    #[test]
    fn a_bundle_resolved_after_another_was_picked_is_dropped() {
        let (ctrl, root) = headless_fixture("flipperos-controller-stale-bundle");
        ctrl.extra_bundles.lock().unwrap().push(root.clone());
        ctrl.load_local();

        // Picked while this one was still being read: the pick stands.
        ctrl.update(|s| s.selection.bundle = Some("nightly/elsewhere".into()));
        ctrl.load_bundle(&root);
        let s = ctrl.snapshot();
        assert!(s.bundle.is_none());
        assert_eq!(s.selection.bundle.as_deref(), Some("nightly/elsewhere"));

        // The startup default, with nothing picked, and a pick of its own.
        for selected in [None, Some(root.clone())] {
            ctrl.update(|s| {
                s.selection.bundle = selected.clone();
                s.bundle = None;
            });
            ctrl.load_bundle(&root);
            assert_eq!(ctrl.snapshot().bundle.map(|b| b.name), Some("t".into()));
        }
    }

    #[test]
    fn a_bad_headless_request_hands_the_installer_back() {
        let (ctrl, root) = headless_fixture("flipperos-controller-headless-bad");
        {
            let _receiving = ctrl.begin_receiving().unwrap();
            let err = ctrl
                .install_request(&InstallRequest {
                    bundle_root: root.clone(),
                    target: Some("/dev/nonexistent".into()),
                    profiles: Vec::new(),
                    reprovision_ufs: false,
                })
                .unwrap_err();
            assert!(err.contains("not an installable device"), "{err}");
        }
        assert_eq!(ctrl.snapshot().phase, Phase::Ready);

        let err = ctrl
            .install_request(&InstallRequest {
                bundle_root: "/nonexistent/bundle".into(),
                ..InstallRequest::default()
            })
            .unwrap_err();
        assert!(err.contains("does not hold a bundle"), "{err}");
    }

    #[test]
    fn requesting_a_reboot_closes_every_frontend_once() {
        let ctrl = Controller::new(Config::default());
        let calls = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let calls = Arc::clone(&calls);
            ctrl.on_exit(move || {
                calls.fetch_add(1, Ordering::SeqCst);
            });
        }
        assert!(!ctrl.reboot_requested());

        ctrl.request_reboot();
        assert!(ctrl.reboot_requested());
        assert_eq!(calls.load(Ordering::SeqCst), 2, "one call per frontend");

        // A second press (or one press per frontend) must not re-run teardown.
        ctrl.request_reboot();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn erasing_asks_first_and_only_the_confirmed_disk_runs() {
        let wiped = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&wiped);
        let ctrl = Controller::with_disk_wiper(Config::default(), move |_, _, d| {
            seen.lock().unwrap().push(d.path.clone());
            Ok(())
        });
        ctrl.update(|s| {
            s.phase = Phase::Ready;
            s.devices = vec![
                fake_device("/dev/fake-emmc", StorageKind::Emmc),
                fake_device("/dev/fake-sd", StorageKind::SdCard),
                fake_device("/dev/fake-usb", StorageKind::Usb),
            ];
        });

        // Asking raises the prompt and erases nothing.
        ctrl.request_erase("/dev/fake-sd");
        let prompt = ctrl.snapshot().prompt.expect("erase prompt");
        assert_eq!(prompt.title, "Erase disk?");
        assert_eq!(
            prompt.kind,
            PromptKind::EraseDisk {
                disk: "/dev/fake-sd".into()
            }
        );
        assert!(
            prompt.lines[0].contains("ALL DATA ON /dev/fake-sd"),
            "{prompt:?}"
        );
        assert!(prompt.lines[0].contains("32.0 GiB"), "{prompt:?}");
        assert!(wiped.lock().unwrap().is_empty());
        assert_eq!(ctrl.snapshot().phase, Phase::Ready);

        // Declining changes nothing.
        ctrl.dismiss_prompt();
        assert!(ctrl.snapshot().prompt.is_none());
        assert!(wiped.lock().unwrap().is_empty());

        // Confirming runs the erase for the disk the prompt named.
        ctrl.request_erase("/dev/fake-sd");
        ctrl.confirm_prompt();
        wait_until_idle(&ctrl);
        assert_eq!(*wiped.lock().unwrap(), ["/dev/fake-sd"]);
        assert_eq!(ctrl.snapshot().phase, Phase::Ready);
        assert!(ctrl.snapshot().prompt.is_none());
        let log = ctrl.snapshot().log;
        assert!(
            log.iter()
                .any(|l| l == "dry run: /dev/fake-sd was not erased"),
            "{log:#?}"
        );
        assert!(
            log.iter().all(|l| !l.contains("fake-emmc")),
            "nothing may touch another disk: {log:#?}"
        );
    }

    #[test]
    fn erasing_refuses_unknown_busy_and_non_target_disks() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let ctrl = Controller::with_disk_wiper(Config::default(), move |_, _, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        ctrl.update(|s| {
            s.phase = Phase::Ready;
            s.devices = vec![
                fake_device("/dev/fake-sd", StorageKind::SdCard),
                fake_device("/dev/fake-usb", StorageKind::Usb),
            ];
        });

        // A path discovery did not list, a partition, a USB stick and an empty
        // string: no prompt, no erase, and the log says why.
        for disk in ["/dev/sda", "/dev/fake-sd1", "/dev/fake-usb", ""] {
            ctrl.request_erase(disk);
            assert!(ctrl.snapshot().prompt.is_none(), "{disk}");
            let err = ctrl.erase_disk(disk).unwrap_err();
            assert!(!err.is_empty(), "{disk}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let log = ctrl.snapshot().log.join("\n");
        assert!(
            log.contains("is not a storage device this installer found"),
            "{log}"
        );
        assert!(log.contains("cannot be erased"), "{log}");
        assert_eq!(ctrl.snapshot().phase, Phase::Ready);

        // A busy installer refuses both the prompt and the erase itself.
        ctrl.update(|s| s.phase = Phase::Installing);
        ctrl.request_erase("/dev/fake-sd");
        assert!(ctrl.snapshot().prompt.is_none());
        let err = ctrl.erase_disk("/dev/fake-sd").unwrap_err();
        assert!(err.contains("busy"), "{err}");
        assert_eq!(ctrl.snapshot().phase, Phase::Installing);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_erase_failure_is_reported_and_leaves_the_installer_idle() {
        let ctrl = Controller::with_disk_wiper(Config::default(), |_, _, d| {
            Err(format!(
                "{} is in use: /dev/fake-sd1 is mounted at /media",
                d.path
            ))
        });
        ctrl.update(|s| {
            s.phase = Phase::Ready;
            s.devices = vec![fake_device("/dev/fake-sd", StorageKind::SdCard)];
        });
        let err = ctrl.erase_disk("/dev/fake-sd").unwrap_err();
        assert!(err.contains("is in use"), "{err}");
        let s = ctrl.snapshot();
        assert!(
            matches!(s.phase, Phase::Failed(ref e) if e.contains("is in use")),
            "{:?}",
            s.phase
        );
        assert!(
            s.log
                .iter()
                .any(|l| l.starts_with("erasing /dev/fake-sd failed:")),
            "{:?}",
            s.log
        );
        // Failed is not busy: the operator can try again or go on to install.
        assert!(!s.phase.is_busy());
    }

    #[test]
    fn a_confirmed_erase_prompt_cannot_act_on_a_disk_that_is_gone() {
        let ctrl = Controller::new(Config::default());
        ctrl.update(|s| {
            s.phase = Phase::Ready;
            s.prompt = Some(Prompt {
                kind: PromptKind::EraseDisk {
                    disk: "/dev/fake-sd".into(),
                },
                title: "Erase disk?".into(),
                lines: vec!["ALL DATA ON /dev/fake-sd WILL BE PERMANENTLY LOST.".into()],
                confirm: "Confirm".into(),
                cancel: "Cancel".into(),
            });
        });
        // No devices are known any more, so confirming fails closed.
        ctrl.confirm_prompt();
        wait_until_idle(&ctrl);
        assert!(ctrl.snapshot().prompt.is_none());
        assert_eq!(ctrl.snapshot().phase, Phase::Ready);
        assert!(ctrl
            .snapshot()
            .log
            .iter()
            .any(|l| l.contains("not a storage device this installer found")));
    }
}
