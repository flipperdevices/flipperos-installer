//! The menu tree, built once here and rendered by both frontends.
//!
//! [`level`] maps a navigation position plus the current [`AppState`] to a
//! renderable [`Level`]: a title, a breadcrumb and a list of [`MenuItem`]s.
//! [`activate`] maps a row to the controller calls it implies plus a [`Move`] for
//! the frontend to apply to its own stack. Everything in between — labels,
//! selection markers, placeholder rows, which lazy fetch a row needs — lives
//! here rather than in the TUI and the GUI separately.
//!
//! The *position* ([`Nav`]) stays per-frontend, deliberately: the two frontends
//! run concurrently and share only [`Selection`], the TUI can show a level beside
//! the summary while the GUI cannot, and cursor movement must not take the state
//! lock or force a full snapshot broadcast on every keypress.

use std::sync::Arc;

use crate::core::model::*;
use crate::core::{bundle, provision, Controller};

/// Channels shown first, in this order, when the index lists them. Anything
/// else the index publishes follows, alphabetically.
const CHANNEL_ORDER: [&str; 4] = [
    "release",
    "release-candidate",
    "nightly",
    bundle::DEV_CHANNEL,
];

/// Identifies one level of the menu tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuKey {
    /// The summary screen. Always the bottom of the stack.
    Root,
    /// Where to install from: channels, local bundles, or the custom flow.
    Source,
    /// Bundle builds in a channel (`nightly`).
    Builds(String),
    /// Bundles found on removable media or given on the command line.
    Local,
    /// The legacy free-form flow: pick a U-Boot build, a boot menu build, a
    /// recovery build, a rootfs build and an MCU firmware build.
    Custom,
    Uboot,
    BootMenu,
    Recovery,
    Snapshot,
    Mcu,
    Device,
    /// Every disk discovery found, for info and erase.
    Disks,
    /// One disk's model, size, partitions and filesystems, and its erase action.
    Disk(String),
    Profiles,
    Fetch,
}

/// What a row does when activated. Data rather than a closure, so a [`MenuItem`]
/// stays `Clone + Debug` and both frontends resolve a row identically.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Open(MenuKey),
    PickDevice(String),
    PickUboot(String),
    PickBootMenu(String),
    PickRecovery(String),
    PickSnapshot(String),
    PickMcu(String),
    PickBundle(String),
    PickFetch(FetchMode),
    ToggleProfile {
        name: String,
        on: bool,
    },
    ToggleAllProfiles(bool),
    StartInstall,
    /// Install from the custom flow's builds as they stand, picked or not.
    UseCustomBuilds,
    /// Offer to rewrite a UFS target's logical units to the Flipper scheme.
    ReprovisionUfs(provision::Target),
    /// Ask to confirm erasing one whole disk.
    RequestErase(String),
    /// Placeholder rows: `(loading…)`, `(none found)`, `(failed: …)`.
    Inert,
}

/// A blocking fetch a level needs before it can show anything real.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum LoadRequest {
    /// The bundle index, which lists every channel and its builds at once.
    Index,
    Local,
    /// The custom flow's build listings, from the image server and any media
    /// mirror of it.
    Catalog,
    /// Resolve the selected bundle's manifest.
    Bundle(String),
    /// A legacy U-Boot build's manifest (size, digest, details).
    UbootContents(String),
    /// A legacy boot menu build's manifest (size, digest, details).
    BootMenuContents(String),
    /// A legacy recovery build's manifest (size, digest, details).
    RecoveryContents(String),
    /// A legacy MCU firmware build's manifest (size, digest, details).
    McuContents(String),
    /// A legacy rootfs build's profile packs.
    SnapshotProfiles(String),
}

/// What the details popup is showing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DetailsTarget {
    Uboot(String),
    BootMenu(String),
    Recovery(String),
    Snapshot(String),
    Mcu(String),
    /// The selected bundle, whose manifest is already loaded.
    Bundle(String),
    /// A UFS target's logical units and how they compare to the scheme.
    Ufs(String),
}

/// Left-hand state marker for a row.
///
/// Only multi-choice levels carry one. A single choice is shown by parking the
/// cursor on it when the level opens ([`Level::preferred_cursor`]) rather than by
/// decorating the row, which is how the rest of the UI has always done it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marker {
    None,
    Unchecked,
    Checked,
}

impl Marker {
    /// Encoding handed to the GUI, whose row widget takes an int.
    pub fn as_int(&self) -> i32 {
        match self {
            Marker::None => 0,
            Marker::Unchecked => 1,
            Marker::Checked => 2,
        }
    }
}

/// Which glyph the GUI shows for a row's origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    None,
    Network,
    SdCard,
}

impl Icon {
    pub fn as_int(&self) -> i32 {
        match self {
            Icon::None => 0,
            Icon::Network => 1,
            Icon::SdCard => 2,
        }
    }

    pub fn for_source(source: &Source) -> Self {
        match source {
            Source::Server => Icon::Network,
            Source::Removable { .. } | Source::Local { .. } => Icon::SdCard,
        }
    }
}

/// How a level behaves, which decides a frontend's confirm caption and whether
/// confirming leaves the level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LevelKind {
    /// Rows open other levels or run an action.
    Menu,
    /// Rows are mutually exclusive choices; picking one returns.
    SinglePick,
    /// Rows are toggles; the level stays open.
    MultiPick,
}

#[derive(Clone, Debug)]
pub struct MenuItem {
    /// Left-hand label.
    pub text: String,
    /// Right-justified secondary text (a size, a timestamp, a value).
    pub detail: String,
    pub icon: Icon,
    pub marker: Marker,
    /// This level's committed choice. Not drawn: it is where the cursor is put
    /// when the level opens.
    pub selected: bool,
    /// Whether the row opens another level (drawn with a `›`).
    pub drill: bool,
    pub dim: bool,
    pub action: Action,
    /// A fetch to start while this row is on screen.
    pub on_focus: Option<LoadRequest>,
    /// Set when the row has a details popup.
    pub details: Option<DetailsTarget>,
}

impl MenuItem {
    fn plain(text: impl Into<String>, action: Action) -> Self {
        Self {
            text: text.into(),
            detail: String::new(),
            icon: Icon::None,
            marker: Marker::None,
            selected: false,
            drill: matches!(action, Action::Open(_)),
            dim: false,
            action,
            on_focus: None,
            details: None,
        }
    }

    /// An unselectable placeholder row.
    fn inert(text: impl Into<String>) -> Self {
        let mut item = Self::plain(text, Action::Inert);
        item.dim = true;
        item
    }

    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    fn with_marker(mut self, marker: Marker) -> Self {
        self.marker = marker;
        self
    }

    /// Mark this row as the level's committed choice, so the cursor opens on it.
    fn selected_if(mut self, yes: bool) -> Self {
        self.selected = yes;
        self
    }

    fn with_icon(mut self, icon: Icon) -> Self {
        self.icon = icon;
        self
    }
}

/// One renderable level.
#[derive(Clone, Debug)]
pub struct Level {
    pub key: MenuKey,
    /// Short caption for the GUI's heading tab and the TUI's panel title.
    pub title: String,
    /// Full path for the TUI, e.g. `Source › Development › alchark`.
    pub crumb: String,
    pub kind: LevelKind,
    pub items: Vec<MenuItem>,
    /// True while the level's contents are still being fetched.
    pub loading: bool,
    /// Contents this level needs; started by [`on_open`].
    pub load: Option<LoadRequest>,
    /// Row to put the cursor on when the level first materialises.
    pub preferred_cursor: Option<usize>,
    pub can_refresh: bool,
    /// The level's way back to the summary, for a level whose rows each open a
    /// choice of their own and so never close it: the operator says when they
    /// are done. See [`proceed`].
    pub proceed: Option<Proceed>,
}

/// A level's own action, on a soft button rather than a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proceed {
    pub caption: String,
    /// What pressing it does, as if it were a row's.
    pub action: Action,
}

impl Level {
    /// Whether any row on this level has a details popup.
    pub fn can_details(&self) -> bool {
        self.items.iter().any(|i| i.details.is_some())
    }

    /// The details target of one row, if it has one.
    pub fn details_at(&self, index: usize) -> Option<DetailsTarget> {
        self.items.get(index).and_then(|i| i.details.clone())
    }
}

/// One frame of a frontend's navigation stack.
#[derive(Clone, Debug)]
pub struct Frame {
    pub key: MenuKey,
    /// Where the cursor was when this level was left.
    pub cursor: usize,
}

/// A frontend's navigation position. Never stored in [`AppState`].
#[derive(Clone, Debug)]
pub struct Nav {
    stack: Vec<Frame>,
}

impl Default for Nav {
    fn default() -> Self {
        Self::new()
    }
}

impl Nav {
    pub fn new() -> Self {
        Self {
            stack: vec![Frame {
                key: MenuKey::Root,
                cursor: 0,
            }],
        }
    }

    /// 0 while on the summary; greater once a level is open.
    pub fn depth(&self) -> usize {
        self.stack.len() - 1
    }

    /// The level currently being shown.
    pub fn key(&self) -> &MenuKey {
        // The stack always holds at least the root frame.
        &self.stack.last().expect("nav stack is never empty").key
    }

    pub fn cursor(&self) -> usize {
        self.stack.last().map(|f| f.cursor).unwrap_or(0)
    }

    pub fn set_cursor(&mut self, cursor: usize) {
        if let Some(frame) = self.stack.last_mut() {
            frame.cursor = cursor;
        }
    }

    /// Open a level below the current one, remembering where the cursor was.
    pub fn push(&mut self, key: MenuKey) {
        self.stack.push(Frame { key, cursor: 0 });
    }

    /// Leave the current level. False when already on the summary.
    pub fn pop(&mut self) -> bool {
        if self.stack.len() <= 1 {
            return false;
        }
        self.stack.pop();
        true
    }

    /// Return to the summary, e.g. when an install starts.
    pub fn reset(&mut self) {
        self.stack.truncate(1);
    }

    /// Keep the cursor inside a level whose contents just changed.
    pub fn clamp(&mut self, len: usize) {
        let max = len.saturating_sub(1);
        if self.cursor() > max {
            self.set_cursor(max);
        }
    }

    /// Apply the outcome of [`activate`].
    pub fn apply(&mut self, mv: Move) {
        match mv {
            Move::Stay => {}
            Move::Push(key) => self.push(key),
            Move::Pop => {
                self.pop();
            }
            Move::ToRoot => self.reset(),
        }
    }
}

/// What a frontend should do to its own [`Nav`] after activating a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Move {
    Stay,
    Push(MenuKey),
    Pop,
    ToRoot,
}

// --- level construction ----------------------------------------------------

/// Build the level a navigation position points at.
pub fn level(nav: &Nav, state: &AppState) -> Level {
    build(nav.key(), state)
}

/// The five summary rows. Exposed separately because the GUI draws them behind
/// an open level.
pub fn root_level(state: &AppState) -> Level {
    build(&MenuKey::Root, state)
}

fn build(key: &MenuKey, state: &AppState) -> Level {
    match key {
        MenuKey::Root => root(state),
        MenuKey::Source => source(state),
        MenuKey::Builds(channel) => builds(state, channel),
        MenuKey::Local => local(state),
        MenuKey::Custom => custom(state),
        MenuKey::Uboot => uboot(state),
        MenuKey::BootMenu => boot_menu(state),
        MenuKey::Recovery => recovery(state),
        MenuKey::Mcu => mcu(state),
        MenuKey::Snapshot => snapshot(state),
        MenuKey::Device => device(state),
        MenuKey::Disks => disks(state),
        MenuKey::Disk(path) => disk(state, path),
        MenuKey::Profiles => profiles(state),
        MenuKey::Fetch => fetch(state),
    }
}

fn level_of(key: MenuKey, title: &str, kind: LevelKind, items: Vec<MenuItem>) -> Level {
    let preferred_cursor = items.iter().position(|i| i.selected);
    Level {
        key,
        title: title.to_string(),
        crumb: title.to_string(),
        kind,
        items,
        loading: false,
        load: None,
        preferred_cursor,
        can_refresh: false,
        proceed: None,
    }
}

/// The summary screen.
///
/// Exactly five rows: the GUI's summary is already vertically full at five
/// 16 px rows plus its header and status lines, so a sixth would not fit. New
/// choices belong in a level, not here.
fn root(state: &AppState) -> Level {
    let device = state
        .target()
        .map(|d| format!("{} {}", d.path, d.human_size()));
    let base = state
        .selected_build()
        .and_then(|b| b.base())
        .map_or("Base", |p| p.name.as_str());
    let profiles_value = match state.selection.profiles.len() {
        0 => base.to_string(),
        n => format!("{base} +{n}"),
    };

    let mut items = vec![
        MenuItem::plain("Source", Action::Open(MenuKey::Source)).with_detail(state.source_label()),
        MenuItem::plain("Device", Action::Open(MenuKey::Device))
            .with_detail(device.clone().unwrap_or_else(|| "(select)".to_string())),
        MenuItem::plain("Profiles", Action::Open(MenuKey::Profiles)).with_detail(profiles_value),
        MenuItem::plain("Fetch", Action::Open(MenuKey::Fetch))
            .with_detail(state.selection.fetch.label()),
        MenuItem::plain("Install", Action::StartInstall).with_detail(state.install_status_label()),
    ];
    // Dim a value that is still a placeholder, and the Install row until it can
    // actually run (but not while a run is in progress).
    items[0].dim = state.selected_build().is_none();
    items[1].dim = device.is_none();
    items[4].dim = !state.can_install() && !matches!(state.phase, Phase::Installing);

    debug_assert_eq!(items.len(), 5, "the summary screen fits exactly five rows");
    let mut level = level_of(
        MenuKey::Root,
        "FlipperOS Installation",
        LevelKind::Menu,
        items,
    );
    level.can_refresh = true;
    level
}

/// Where to install from.
fn source(state: &AppState) -> Level {
    let mut items: Vec<MenuItem> = Vec::new();
    let selected_channel = state
        .bundle
        .as_ref()
        .map(|b| b.reference.channel.clone())
        .or_else(|| state.selected_bundle_ref().map(|r| r.channel.clone()));

    for name in ordered_channels(&state.catalog.channels.items) {
        let is_current = selected_channel.as_deref() == Some(name.as_str());
        items.push(
            MenuItem::plain(channel_label(&name), Action::Open(MenuKey::Builds(name)))
                .selected_if(is_current)
                .with_icon(Icon::Network),
        );
    }

    let local_selected = state
        .selected_bundle_ref()
        .map(|r| r.channel.starts_with("local") || r.channel.starts_with("media "))
        .unwrap_or(false);
    items.push(
        MenuItem::plain("Local bundle", Action::Open(MenuKey::Local))
            .selected_if(local_selected)
            .with_icon(Icon::SdCard)
            .with_detail(match state.catalog.local.items.len() {
                0 => String::new(),
                n => n.to_string(),
            }),
    );
    items.push(
        MenuItem::plain("Custom development build", Action::Open(MenuKey::Custom))
            .selected_if(state.selection.mode == InstallMode::Custom),
    );

    let mut level = level_of(MenuKey::Source, "Source", LevelKind::Menu, items);
    level.load = Some(LoadRequest::Index);
    level.can_refresh = true;
    // Channels come from the index, so this level can be empty while loading.
    if state.catalog.channels.items.is_empty() {
        if let Some(rows) = placeholder(&state.catalog.channels.state, "channels") {
            level.loading = state.catalog.channels.is_pending();
            // Keep the local and custom entries reachable even with no network.
            let tail: Vec<MenuItem> = level.items.drain(level.items.len() - 2..).collect();
            level.items = rows.into_iter().chain(tail).collect();
        }
    }
    level
}

/// Bundle builds in a channel.
fn builds(state: &AppState, channel: &str) -> Level {
    let listing = state.catalog.builds.get(channel);
    let items = listing
        .map(|l| bundle_items(state, &l.items))
        .unwrap_or_default();
    let title = channel_label(channel);
    let mut level = level_of(
        MenuKey::Builds(channel.to_string()),
        &title,
        LevelKind::SinglePick,
        items,
    );
    level.crumb = format!("Source \u{203a} {title}");
    level.load = Some(LoadRequest::Index);
    level.can_refresh = true;
    let state_of = listing.map(|l| l.state.clone()).unwrap_or_default();
    if level.items.is_empty() {
        if let Some(rows) = placeholder(&state_of, "builds") {
            level.items = rows;
        }
        level.loading = listing.map(|l| l.is_pending()).unwrap_or(true);
    }
    level
}

/// Bundles found locally.
fn local(state: &AppState) -> Level {
    let items = bundle_items(state, &state.catalog.local.items);
    let mut level = level_of(MenuKey::Local, "Local bundle", LevelKind::SinglePick, items);
    level.crumb = "Source \u{203a} Local bundle".to_string();
    level.load = Some(LoadRequest::Local);
    level.can_refresh = true;
    if level.items.is_empty() {
        if let Some(rows) = placeholder(&state.catalog.local.state, "local bundles") {
            level.items = rows;
        }
        level.loading = state.catalog.local.is_pending();
    }
    level
}

fn bundle_items(state: &AppState, refs: &[BundleRef]) -> Vec<MenuItem> {
    let selected = state.selection.bundle.as_deref();
    refs.iter()
        .map(|r| {
            let is_selected = selected == Some(r.id.as_str());
            let mut item = MenuItem::plain(r.label(), Action::PickBundle(r.id.clone()))
                .with_icon(Icon::for_source(&r.source))
                .selected_if(is_selected);
            // Details need the manifest, and only the selected bundle's has been
            // read — so the popup is offered once a bundle is picked rather than
            // fetching a manifest per row while the operator scrolls.
            if is_selected && state.bundle.is_some() {
                item.details = Some(DetailsTarget::Bundle(r.id.clone()));
                item.detail = state
                    .bundle
                    .as_ref()
                    .and_then(|b| b.build.resolved_build_number())
                    .map(|n| format!("#{n}"))
                    .unwrap_or_default();
            } else if r.archive.is_some() {
                item.detail = "archive".to_string();
            }
            item
        })
        .collect()
}

/// The legacy free-form flow.
fn custom(state: &AppState) -> Level {
    let uboot = state
        .uboot_builds
        .iter()
        .find(|b| Some(b.id.as_str()) == state.selection.uboot.as_deref())
        .map(|b| b.display_name())
        .unwrap_or_else(|| "(select)".to_string());
    let boot_menu = state
        .boot_menu_builds
        .iter()
        .find(|b| Some(b.id.as_str()) == state.selection.boot_menu.as_deref())
        .map(|b| b.display_name())
        .unwrap_or_else(|| "(select)".to_string());
    let recovery = state
        .recovery_builds
        .iter()
        .find(|b| Some(b.id.as_str()) == state.selection.recovery.as_deref())
        .map(|b| b.display_name())
        .unwrap_or_else(|| "(select)".to_string());
    let snapshot = state
        .snapshot_builds
        .iter()
        .find(|b| Some(b.id.as_str()) == state.selection.snapshot_build.as_deref())
        .map(|b| b.display_name())
        .unwrap_or_else(|| "(select)".to_string());
    // The MCU images are listed per MCU build target, so without one there is
    // no list to open.
    let mcu = if state.mcu.as_ref().is_some_and(|m| m.target.is_some()) {
        let picked = state
            .mcu_builds
            .iter()
            .find(|b| Some(b.id.as_str()) == state.selection.mcu.as_deref())
            .map(|b| b.display_name())
            .unwrap_or_else(|| "(select)".to_string());
        MenuItem::plain("MCU firmware build", Action::Open(MenuKey::Mcu)).with_detail(picked)
    } else {
        MenuItem::inert("MCU firmware build").with_detail("(no updatable MCU)")
    };

    let items = vec![
        MenuItem::plain("U-Boot build", Action::Open(MenuKey::Uboot)).with_detail(uboot),
        MenuItem::plain("Boot menu build", Action::Open(MenuKey::BootMenu)).with_detail(boot_menu),
        MenuItem::plain("Recovery build", Action::Open(MenuKey::Recovery)).with_detail(recovery),
        MenuItem::plain("Snapshot build", Action::Open(MenuKey::Snapshot)).with_detail(snapshot),
        mcu,
    ];
    let mut level = level_of(
        MenuKey::Custom,
        "Custom development build",
        LevelKind::Menu,
        items,
    );
    level.crumb = "Source \u{203a} Custom development build".to_string();
    // Its build lists are only read once the flow is opened.
    level.load = Some(LoadRequest::Catalog);
    level.can_refresh = true;
    // Picking a component's build comes back here, with the others still to
    // check, so this is where the operator says the set is complete — the set
    // shown, whether or not a single build of it was picked by hand.
    level.proceed = Some(Proceed {
        caption: "Done".to_string(),
        action: Action::UseCustomBuilds,
    });
    level
}

/// What every level listing one custom-flow component's builds shares: the
/// catalog it needs read, Refresh, and a placeholder while the list is empty.
fn catalog_level(level: &mut Level, state: &AppState) {
    level.load = Some(LoadRequest::Catalog);
    level.can_refresh = true;
    if level.items.is_empty() {
        level.items = match &state.custom_catalog {
            LoadState::Loaded => vec![MenuItem::inert("(none found)")],
            other => placeholder(other, "builds").unwrap_or_default(),
        };
    }
}

fn uboot(state: &AppState) -> Level {
    let items: Vec<MenuItem> = state
        .uboot_builds
        .iter()
        .map(|b| {
            let mut item = MenuItem::plain(b.display_name(), Action::PickUboot(b.id.clone()))
                .with_detail(human_time(&b.mtime))
                .with_icon(Icon::for_source(&b.source))
                .selected_if(Some(b.id.as_str()) == state.selection.uboot.as_deref());
            item.on_focus = Some(LoadRequest::UbootContents(b.id.clone()));
            item.details = Some(DetailsTarget::Uboot(b.id.clone()));
            item
        })
        .collect();
    let mut level = level_of(MenuKey::Uboot, "U-Boot build", LevelKind::SinglePick, items);
    level.crumb = "Source \u{203a} Custom \u{203a} U-Boot build".to_string();
    catalog_level(&mut level, state);
    level
}

fn boot_menu(state: &AppState) -> Level {
    let items: Vec<MenuItem> = state
        .boot_menu_builds
        .iter()
        .map(|b| {
            let mut item = MenuItem::plain(b.display_name(), Action::PickBootMenu(b.id.clone()))
                .with_detail(human_time(&b.mtime))
                .with_icon(Icon::for_source(&b.source))
                .selected_if(Some(b.id.as_str()) == state.selection.boot_menu.as_deref());
            item.on_focus = Some(LoadRequest::BootMenuContents(b.id.clone()));
            item.details = Some(DetailsTarget::BootMenu(b.id.clone()));
            item
        })
        .collect();
    let mut level = level_of(
        MenuKey::BootMenu,
        "Boot menu build",
        LevelKind::SinglePick,
        items,
    );
    level.crumb = "Source \u{203a} Custom \u{203a} Boot menu build".to_string();
    catalog_level(&mut level, state);
    level
}

fn recovery(state: &AppState) -> Level {
    let items: Vec<MenuItem> = state
        .recovery_builds
        .iter()
        .map(|b| {
            let mut item = MenuItem::plain(b.display_name(), Action::PickRecovery(b.id.clone()))
                .with_detail(human_time(&b.mtime))
                .with_icon(Icon::for_source(&b.source))
                .selected_if(Some(b.id.as_str()) == state.selection.recovery.as_deref());
            item.on_focus = Some(LoadRequest::RecoveryContents(b.id.clone()));
            item.details = Some(DetailsTarget::Recovery(b.id.clone()));
            item
        })
        .collect();
    let mut level = level_of(
        MenuKey::Recovery,
        "Recovery build",
        LevelKind::SinglePick,
        items,
    );
    level.crumb = "Source \u{203a} Custom \u{203a} Recovery build".to_string();
    catalog_level(&mut level, state);
    level
}

fn mcu(state: &AppState) -> Level {
    let items: Vec<MenuItem> = state
        .mcu_builds
        .iter()
        .map(|b| {
            let mut item = MenuItem::plain(b.display_name(), Action::PickMcu(b.id.clone()))
                .with_detail(human_time(&b.mtime))
                .with_icon(Icon::for_source(&b.source))
                .selected_if(Some(b.id.as_str()) == state.selection.mcu.as_deref());
            item.on_focus = Some(LoadRequest::McuContents(b.id.clone()));
            item.details = Some(DetailsTarget::Mcu(b.id.clone()));
            item
        })
        .collect();
    let mut level = level_of(
        MenuKey::Mcu,
        "MCU firmware build",
        LevelKind::SinglePick,
        items,
    );
    level.crumb = "Source \u{203a} Custom \u{203a} MCU firmware build".to_string();
    catalog_level(&mut level, state);
    level
}

fn snapshot(state: &AppState) -> Level {
    let items: Vec<MenuItem> = state
        .snapshot_builds
        .iter()
        .map(|b| {
            let mut item = MenuItem::plain(b.display_name(), Action::PickSnapshot(b.id.clone()))
                .with_detail(human_time(&b.mtime))
                .with_icon(Icon::for_source(&b.source))
                .selected_if(Some(b.id.as_str()) == state.selection.snapshot_build.as_deref());
            item.on_focus = Some(LoadRequest::SnapshotProfiles(b.id.clone()));
            item.details = Some(DetailsTarget::Snapshot(b.id.clone()));
            item
        })
        .collect();
    let mut level = level_of(
        MenuKey::Snapshot,
        "Snapshot build",
        LevelKind::SinglePick,
        items,
    );
    level.crumb = "Source \u{203a} Custom \u{203a} Snapshot build".to_string();
    catalog_level(&mut level, state);
    level
}

fn device(state: &AppState) -> Level {
    let selected = state.selection.target_device.as_deref();
    // The provisioning probe result, but only while it still describes the
    // selected target: it is replaced asynchronously when the target changes.
    // A blank device has no block node to be selected, so its status is always
    // relevant — offering it is the only way out of the chicken-and-egg where an
    // unprovisioned device presents no target to provision. Otherwise the status
    // is shown for the selected device only.
    let ufs = match &state.ufs {
        Some(status) if status.target.disk.is_none() => Some(status),
        Some(status) if status.target.disk.as_deref() == selected => Some(status),
        _ => None,
    };
    let mut items: Vec<MenuItem> = state
        .devices
        .iter()
        .map(|d| {
            // A device the boot ROM cannot boot from is flagged and dimmed, but
            // still selectable: it is a valid target for testing.
            let mark = if d.boot_rom_capable() { "" } else { "! " };
            let name = if d.model.is_empty() {
                format!("{mark}{} [{}]", d.path, d.kind.as_str())
            } else {
                format!("{mark}{} [{}] {}", d.path, d.kind.as_str(), d.model)
            };
            let mut item = MenuItem::plain(name, Action::PickDevice(d.path.clone()))
                .with_detail(d.human_size())
                .selected_if(Some(d.path.as_str()) == selected);
            item.dim = !d.boot_rom_capable();
            // A probe result exists for the selected target only, and offering a
            // details popup with nothing behind it would be a lie.
            if ufs.is_some() && Some(d.path.as_str()) == selected {
                item.details = Some(DetailsTarget::Ufs(d.path.clone()));
            }
            item
        })
        .collect();

    // A UFS target that does not match the scheme can be (re)provisioned from
    // here, which is also how the operator gets the offer back after dismissing
    // it. The row stays visible when the layout is fine, showing that it is. For a
    // blank device this is the only row it has, so it carries the device's name.
    if let Some(status) = ufs {
        let text = if status.is_blank() {
            format!("Provision UFS\u{2026} {}", status.target.name)
        } else {
            "Reprovision UFS\u{2026}".to_string()
        };
        let mut item = MenuItem::plain(text, Action::ReprovisionUfs(status.target.clone()))
            .with_detail(status.short_label());
        item.dim = status.is_provisioned();
        item.details = Some(DetailsTarget::Ufs(status.target.label()));
        items.push(item);
    }

    // Disk information and erase live one level down, so the target list stays
    // a list of targets and the summary keeps its five rows.
    items.push(
        MenuItem::plain("Disks\u{2026}", Action::Open(MenuKey::Disks)).with_detail("info, erase"),
    );

    let mut level = level_of(
        MenuKey::Device,
        "Target device",
        LevelKind::SinglePick,
        items,
    );
    if level.items.is_empty() {
        level.items = vec![MenuItem::inert("(no targets found)")];
    }
    level
}

/// Every disk discovery found: the entry point to disk information and erase.
fn disks(state: &AppState) -> Level {
    let items: Vec<MenuItem> = state
        .devices
        .iter()
        .map(|d| {
            let mark = if d.boot_rom_capable() { "" } else { "! " };
            let name = if d.model.is_empty() {
                format!("{mark}{} [{}]", d.path, d.kind.as_str())
            } else {
                format!("{mark}{} [{}] {}", d.path, d.kind.as_str(), d.model)
            };
            let mut item = MenuItem::plain(name, Action::Open(MenuKey::Disk(d.path.clone())))
                .with_detail(d.human_size());
            item.dim = !d.boot_rom_capable();
            item
        })
        .collect();
    let mut level = level_of(MenuKey::Disks, "Disks", LevelKind::Menu, items);
    level.crumb = "Device \u{203a} Disks".to_string();
    if level.items.is_empty() {
        level.items = vec![MenuItem::inert("(no disks found)")];
    }
    level
}

/// One disk's facts and partitions, with the erase action at the end when the
/// disk is a target this installer may erase.
fn disk(state: &AppState, path: &str) -> Level {
    let mut items = Vec::new();
    match state.devices.iter().find(|d| d.path == path) {
        None => items.push(MenuItem::inert(format!("{path} is no longer present"))),
        Some(device) => {
            match crate::core::disk::inspect(device, &crate::core::disk::Env::default()) {
                Ok(info) => {
                    for (text, detail) in info.rows() {
                        items.push(MenuItem::inert(text).with_detail(detail));
                    }
                }
                Err(e) => {
                    // Still show what discovery knows when the live read failed.
                    items.push(MenuItem::inert("Kind").with_detail(device.kind.as_str()));
                    if !device.model.is_empty() {
                        items.push(MenuItem::inert("Model").with_detail(device.model.clone()));
                    }
                    items.push(MenuItem::inert("Size").with_detail(device.human_size()));
                    items.push(MenuItem::inert(format!("(disk details unavailable: {e})")));
                }
            }
            if device.boot_rom_capable() {
                items.push(
                    MenuItem::plain("Erase disk\u{2026}", Action::RequestErase(path.to_string()))
                        .with_detail("all data is lost"),
                );
            } else {
                items.push(
                    MenuItem::inert("Erase disk unavailable").with_detail("not eMMC, SD or UFS"),
                );
            }
        }
    }
    let mut level = level_of(
        MenuKey::Disk(path.to_string()),
        &format!("Disk {path}"),
        LevelKind::Menu,
        items,
    );
    level.crumb = format!("Device \u{203a} Disks \u{203a} {path}");
    level
}

fn profiles(state: &AppState) -> Level {
    let mut items: Vec<MenuItem> = Vec::new();
    match state.selected_build() {
        None => items.push(MenuItem::inert("(no build selected)")),
        Some(build) if !build.loaded => items.push(MenuItem::inert("(loading\u{2026})")),
        Some(build) => {
            if let Some(base) = build.base() {
                // The base is always deployed, so it is shown checked and inert.
                let mut item = MenuItem::plain(format!("{} (always)", base.name), Action::Inert)
                    .with_marker(Marker::Checked)
                    .with_detail(pack_size(base));
                item.dim = true;
                items.push(item);
            }
            let extras: Vec<&ProfilePack> = build.extra_profiles().collect();
            if !extras.is_empty() {
                let all_on = extras
                    .iter()
                    .all(|p| state.selection.profiles.iter().any(|n| n == &p.name));
                items.push(
                    MenuItem::plain("(all extra profiles)", Action::ToggleAllProfiles(!all_on))
                        .with_marker(if all_on {
                            Marker::Checked
                        } else {
                            Marker::Unchecked
                        }),
                );
            }
            for p in extras {
                let on = state.selection.profiles.iter().any(|n| n == &p.name);
                items.push(
                    MenuItem::plain(
                        p.name.clone(),
                        Action::ToggleProfile {
                            name: p.name.clone(),
                            on: !on,
                        },
                    )
                    .with_marker(if on {
                        Marker::Checked
                    } else {
                        Marker::Unchecked
                    })
                    .with_detail(pack_size(p)),
                );
            }
        }
    }
    level_of(MenuKey::Profiles, "Profiles", LevelKind::MultiPick, items)
}

fn pack_size(p: &ProfilePack) -> String {
    p.incremental
        .as_ref()
        .or(p.full.as_ref())
        .map(|pk| human_bytes(pk.size_bytes))
        .unwrap_or_else(|| "?".to_string())
}

fn fetch(state: &AppState) -> Level {
    let current = state.selection.fetch;
    let items = vec![
        MenuItem::plain(
            "Download & verify",
            Action::PickFetch(FetchMode::VerifyFirst),
        )
        .with_detail("check before writing")
        .selected_if(current == FetchMode::VerifyFirst),
        MenuItem::plain("Stream", Action::PickFetch(FetchMode::Stream))
            .with_detail("check while writing")
            .selected_if(current == FetchMode::Stream),
    ];
    level_of(MenuKey::Fetch, "Fetch mode", LevelKind::SinglePick, items)
}

/// Rows standing in for a level whose contents are missing, or `None` when the
/// listing simply came back empty and the caller has something better to show.
fn placeholder(state: &LoadState, what: &str) -> Option<Vec<MenuItem>> {
    match state {
        LoadState::Idle | LoadState::Loading => Some(vec![MenuItem::inert("(loading\u{2026})")]),
        LoadState::Loaded => Some(vec![MenuItem::inert(format!("(no {what} found)"))]),
        LoadState::Failed(e) => Some(vec![MenuItem::inert(format!("(failed: {e})"))]),
    }
}

/// Channels in a stable, familiar order, with anything unexpected last.
fn ordered_channels(names: &[String]) -> Vec<String> {
    let mut known: Vec<String> = Vec::new();
    for wanted in CHANNEL_ORDER {
        if let Some(found) = names.iter().find(|n| n.as_str() == wanted) {
            known.push(found.clone());
        }
    }
    let mut rest: Vec<String> = names
        .iter()
        .filter(|n| !CHANNEL_ORDER.contains(&n.as_str()))
        .cloned()
        .collect();
    rest.sort();
    known.extend(rest);
    known
}

/// A channel's label: `release-candidate` → `Release candidate`.
fn channel_label(name: &str) -> String {
    title_case(name.replace('-', " "))
}

fn title_case(name: impl AsRef<str>) -> String {
    let name = name.as_ref();
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

// --- activation ------------------------------------------------------------

/// Perform a row's action and report what the frontend should do to its stack.
pub fn activate(ctrl: &Arc<Controller>, level: &Level, index: usize) -> Move {
    let Some(item) = level.items.get(index) else {
        return Move::Stay;
    };
    perform(ctrl, &item.action)
}

/// Perform the level's own [`Level::proceed`] action, from its soft button.
pub fn proceed(ctrl: &Arc<Controller>, level: &Level) -> Move {
    match &level.proceed {
        Some(p) => perform(ctrl, &p.action),
        None => Move::Stay,
    }
}

fn perform(ctrl: &Arc<Controller>, action: &Action) -> Move {
    match action {
        Action::Inert => Move::Stay,
        Action::Open(key) => Move::Push(key.clone()),
        Action::PickDevice(path) => {
            ctrl.select_device(path);
            Move::Pop
        }
        Action::PickUboot(id) => {
            ctrl.select_uboot(id);
            Move::Pop
        }
        Action::PickBootMenu(id) => {
            ctrl.select_boot_menu(id);
            Move::Pop
        }
        Action::PickRecovery(id) => {
            ctrl.select_recovery(id);
            Move::Pop
        }
        Action::PickMcu(id) => {
            ctrl.select_mcu(id);
            Move::Pop
        }
        Action::PickSnapshot(id) => {
            ctrl.select_snapshot_build(id);
            Move::Pop
        }
        Action::PickBundle(id) => {
            ctrl.select_bundle(id);
            // Back to the summary: the bundle also settles the u-boot and rootfs
            // choices, so there is nothing left to pick in the levels above.
            Move::ToRoot
        }
        Action::PickFetch(mode) => {
            ctrl.set_fetch_mode(*mode);
            Move::Pop
        }
        Action::ToggleProfile { name, on } => {
            ctrl.toggle_profile(name, *on);
            Move::Stay
        }
        Action::ToggleAllProfiles(on) => {
            ctrl.select_all_profiles(*on);
            Move::Stay
        }
        Action::StartInstall => {
            ctrl.start_install();
            Move::ToRoot
        }
        Action::UseCustomBuilds => {
            ctrl.use_custom_builds();
            // Back to the summary, where Install is, rather than one Back at a
            // time through the levels that led here.
            Move::ToRoot
        }
        Action::ReprovisionUfs(target) => {
            // Raises the confirmation prompt rather than doing anything: the
            // operator has to agree to what happens to the device.
            ctrl.request_reprovision(target.clone());
            Move::Stay
        }
        Action::RequestErase(disk) => {
            // Same rule: only the question is raised here, and nothing is
            // erased until the operator confirms it.
            ctrl.request_erase(disk);
            Move::Stay
        }
    }
}

/// Start whatever fetch a freshly opened level needs.
pub fn on_open(ctrl: &Arc<Controller>, level: &Level) {
    if let Some(req) = &level.load {
        ctrl.ensure_loaded(req.clone());
    }
}

/// Start the fetch the focused row needs, if any.
pub fn on_focus(ctrl: &Arc<Controller>, level: &Level, index: usize) {
    if let Some(req) = level.items.get(index).and_then(|i| i.on_focus.clone()) {
        ctrl.ensure_loaded(req);
    }
}

/// Start the fetches for the rows currently on screen.
pub fn on_visible(ctrl: &Arc<Controller>, level: &Level, first: usize, count: usize) {
    for index in first..(first + count).min(level.items.len()) {
        on_focus(ctrl, level, index);
    }
}

/// Fingerprint of everything a level renders, for a frontend's rebuild gate.
///
/// Derived from the rendered rows rather than from the state they came from, so
/// a new list cannot be forgotten here and silently stop refreshing.
pub fn signature(level: &Level) -> String {
    let mut out = String::with_capacity(64 + level.items.len() * 24);
    out.push_str(&level.title);
    out.push('|');
    out.push_str(if level.loading { "loading" } else { "ready" });
    for i in &level.items {
        out.push('|');
        out.push_str(&i.text);
        out.push('\u{1}');
        out.push_str(&i.detail);
        out.push('\u{1}');
        // `selected` is not drawn, but it decides where the cursor opens, so a
        // level whose committed choice moved still counts as changed.
        out.push_str(&format!(
            "{}{}{}{}{}",
            i.marker.as_int(),
            i.icon.as_int(),
            i.drill as u8,
            i.dim as u8,
            i.selected as u8
        ));
    }
    out
}

/// The details text for a popup target.
pub fn details_text(state: &AppState, target: &DetailsTarget) -> (String, String) {
    match target {
        DetailsTarget::Uboot(id) => {
            let build = state.uboot_builds.iter().find(|b| &b.id == id);
            (
                "U-Boot details".to_string(),
                build
                    .map(|b| b.details_text())
                    .unwrap_or_else(|| "(gone)".to_string()),
            )
        }
        DetailsTarget::BootMenu(id) => {
            let build = state.boot_menu_builds.iter().find(|b| &b.id == id);
            (
                "Boot menu details".to_string(),
                build
                    .map(|b| b.details_text())
                    .unwrap_or_else(|| "(gone)".to_string()),
            )
        }
        DetailsTarget::Recovery(id) => {
            let build = state.recovery_builds.iter().find(|b| &b.id == id);
            (
                "Recovery details".to_string(),
                build
                    .map(|b| b.details_text())
                    .unwrap_or_else(|| "(gone)".to_string()),
            )
        }
        DetailsTarget::Mcu(id) => {
            let build = state.mcu_builds.iter().find(|b| &b.id == id);
            (
                "MCU firmware details".to_string(),
                build
                    .map(|b| b.details_text())
                    .unwrap_or_else(|| "(gone)".to_string()),
            )
        }
        DetailsTarget::Snapshot(id) => {
            let build = state.snapshot_builds.iter().find(|b| &b.id == id);
            (
                "Snapshot details".to_string(),
                build
                    .map(|b| b.details_text())
                    .unwrap_or_else(|| "(gone)".to_string()),
            )
        }
        DetailsTarget::Bundle(_) => {
            let text = match &state.bundle {
                Some(b) => {
                    let mut out = format!("{} {}\n{}", b.channel, b.version, b.description);
                    if !b.device_types.is_empty() {
                        out.push_str(&format!("\nboards: {}", b.device_types.join(", ")));
                    }
                    out.push_str(&format!("\n\n{}", b.build.details_text()));
                    out
                }
                None => "(not loaded)".to_string(),
            };
            ("Bundle details".to_string(), text)
        }
        DetailsTarget::Ufs(label) => {
            let text = match &state.ufs {
                Some(status) if status.target.label() == *label => status.report().join("\n"),
                // Either the probe has not finished or the target moved on.
                _ => "(not probed)".to_string(),
            };
            ("UFS provisioning".to_string(), text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> AppState {
        AppState {
            devices: vec![StorageDevice {
                path: "/dev/mmcblk0".into(),
                kind: StorageKind::Emmc,
                model: "eMMC".into(),
                size_bytes: 32 * 1024 * 1024 * 1024,
                removable: false,
                logical_block_size: 512,
            }],
            ..AppState::default()
        }
    }

    fn refs() -> Vec<BundleRef> {
        ["20260812-83ddb68-15", "20260811-83ddb68-14"]
            .iter()
            .map(|dir| BundleRef {
                id: format!("nightly/{dir}"),
                channel: "nightly".into(),
                dir: (*dir).into(),
                location: BundleLocation::Remote {
                    base: format!("https://u.invalid/flipper-one/nightly/{dir}/"),
                },
                source: Source::Server,
                archive: None,
            })
            .collect()
    }

    fn falcon_build(id: &str, label: &str, image: &str) -> ImageBuild {
        ImageBuild {
            id: id.into(),
            label: label.into(),
            mtime: "2026-09-16T18:25:35Z".into(),
            image_location: format!("https://i.invalid/{id}/flipper-one/{image}"),
            manifest_location: format!("https://i.invalid/{id}/manifest.json"),
            source: Source::Server,
            size_bytes: 19_450_880,
            sha256: None,
            details: None,
            loaded: true,
        }
    }

    #[test]
    fn the_custom_catalog_is_read_only_once_its_flow_is_opened() {
        // A bundle install needs none of it, so nothing reads it up front:
        // opening the flow, or any of its lists, is what asks for it.
        let mut s = state();
        for key in [
            MenuKey::Custom,
            MenuKey::Uboot,
            MenuKey::BootMenu,
            MenuKey::Recovery,
            MenuKey::Mcu,
            MenuKey::Snapshot,
        ] {
            let level = build(&key, &s);
            assert_eq!(level.load, Some(LoadRequest::Catalog), "{key:?}");
            assert!(level.can_refresh, "{key:?}");
        }
        // Until it has been read, an empty list is not "none found".
        let rows = |s: &AppState| {
            build(&MenuKey::Uboot, s)
                .items
                .iter()
                .map(|i| i.text.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(&s), ["(loading\u{2026})"]);
        s.custom_catalog = LoadState::Failed("unreachable".into());
        assert_eq!(rows(&s), ["(failed: unreachable)"]);
        s.custom_catalog = LoadState::Loaded;
        assert_eq!(rows(&s), ["(none found)"]);
    }

    #[test]
    fn the_custom_components_are_left_with_done_not_back() {
        // Each pick there comes back to the component list, which is two levels
        // deep; Done is the way on to Install, without a row of its own.
        let s = state();
        let custom = build(&MenuKey::Custom, &s);
        assert_eq!(
            custom.proceed.as_ref().map(|p| p.caption.as_str()),
            Some("Done")
        );
        assert_eq!(custom.items.len(), 5, "no extra row");

        // Done takes the builds shown, even with none of them picked by hand:
        // the bundle selected before is not what the operator just accepted.
        let ctrl = crate::core::Controller::new(crate::core::Config::default());
        assert_eq!(ctrl.snapshot().selection.mode, InstallMode::Bundle);
        let mut nav = Nav::new();
        nav.push(MenuKey::Source);
        nav.push(MenuKey::Custom);
        nav.apply(proceed(&ctrl, &custom));
        assert_eq!(nav.depth(), 0, "back on the summary");
        assert_eq!(ctrl.snapshot().selection.mode, InstallMode::Custom);

        // A level whose picks close it by themselves has no such thing.
        let uboot = build(&MenuKey::Uboot, &s);
        assert!(uboot.proceed.is_none());
        assert_eq!(proceed(&ctrl, &uboot), Move::Stay);
    }

    #[test]
    fn the_custom_flow_offers_the_falcon_images_of_their_own() {
        // Both are built separately from the bootloader, so both are picked
        // separately too.
        let mut s = state();
        s.boot_menu_builds = vec![falcon_build("m", "bootmenu d31d718", "bootmenu-falcon.itb")];
        s.recovery_builds = vec![falcon_build("r", "recovery 610760a", "recovery-falcon.itb")];
        s.selection.boot_menu = Some("m".into());
        s.selection.recovery = Some("r".into());

        let custom = build(&MenuKey::Custom, &s);
        let labels: Vec<&str> = custom.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(
            labels,
            [
                "U-Boot build",
                "Boot menu build",
                "Recovery build",
                "Snapshot build",
                "MCU firmware build"
            ]
        );
        assert_eq!(custom.items[1].detail, "bootmenu d31d718");
        assert_eq!(custom.items[2].detail, "recovery 610760a");

        let level = build(&MenuKey::BootMenu, &s);
        assert_eq!(level.kind, LevelKind::SinglePick);
        assert!(level.items[0].selected);
        assert_eq!(level.items[0].action, Action::PickBootMenu("m".into()));
        assert_eq!(
            level.items[0].on_focus,
            Some(LoadRequest::BootMenuContents("m".into()))
        );
        assert_eq!(
            level.details_at(0),
            Some(DetailsTarget::BootMenu("m".into()))
        );

        // The recovery level is the same shape, and must not pick up the boot
        // menu's rows or requests.
        let level = build(&MenuKey::Recovery, &s);
        assert!(level.items[0].selected);
        assert_eq!(level.items[0].action, Action::PickRecovery("r".into()));
        assert_eq!(
            level.items[0].on_focus,
            Some(LoadRequest::RecoveryContents("r".into()))
        );
        assert_eq!(
            level.details_at(0),
            Some(DetailsTarget::Recovery("r".into()))
        );

        // An origin publishing no listing still opens the level, just empty.
        s.boot_menu_builds.clear();
        s.recovery_builds.clear();
        for key in [MenuKey::BootMenu, MenuKey::Recovery] {
            let empty = build(&key, &s);
            assert_eq!(empty.items.len(), 1, "{key:?}");
            assert_eq!(empty.items[0].action, Action::Inert, "{key:?}");
        }
    }

    #[test]
    fn the_custom_flow_offers_an_mcu_build_only_with_a_target() {
        let mut s = state();
        // No MCU the kernel can update: the row says so and leads nowhere.
        let custom = build(&MenuKey::Custom, &s);
        let row = custom.items.last().unwrap();
        assert_eq!(row.text, "MCU firmware build");
        assert_eq!(row.detail, "(no updatable MCU)");
        assert_eq!(row.action, Action::Inert);
        assert!(row.dim);

        s.mcu = Some(McuInfo {
            target: Some("f1".into()),
            version: "0.1.0".into(),
        });
        s.mcu_builds = vec![falcon_build(
            "mcu=504fac3/",
            "mcu 504fac3",
            "flipperone-mcu-firmware.uf2",
        )];
        s.selection.mcu = Some("mcu=504fac3/".into());
        let custom = build(&MenuKey::Custom, &s);
        let row = custom.items.last().unwrap();
        assert_eq!(row.detail, "mcu 504fac3");
        assert_eq!(row.action, Action::Open(MenuKey::Mcu));

        let level = build(&MenuKey::Mcu, &s);
        assert_eq!(level.kind, LevelKind::SinglePick);
        assert!(level.items[0].selected);
        assert_eq!(
            level.items[0].action,
            Action::PickMcu("mcu=504fac3/".into())
        );
        assert_eq!(
            level.items[0].on_focus,
            Some(LoadRequest::McuContents("mcu=504fac3/".into()))
        );
        assert_eq!(
            level.details_at(0),
            Some(DetailsTarget::Mcu("mcu=504fac3/".into()))
        );

        s.mcu_builds.clear();
        let empty = build(&MenuKey::Mcu, &s);
        assert_eq!(empty.items[0].action, Action::Inert);
    }

    #[test]
    fn summary_has_exactly_five_rows() {
        let level = root_level(&state());
        assert_eq!(level.items.len(), 5);
        let labels: Vec<&str> = level.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(labels, ["Source", "Device", "Profiles", "Fetch", "Install"]);
        // The Install row is an action, not a drill-in.
        assert_eq!(level.items[4].action, Action::StartInstall);
        assert!(!level.items[4].drill);
        assert!(level.items[0].drill);
    }

    #[test]
    fn summary_shows_the_selected_values() {
        let mut s = state();
        s.selection.target_device = Some("/dev/mmcblk0".into());
        s.selection.profiles = vec!["Desktop".into(), "Router".into()];
        s.selection.fetch = FetchMode::Stream;
        let level = root_level(&s);
        assert_eq!(level.items[1].detail, "/dev/mmcblk0 32.0 GiB");
        assert!(!level.items[1].dim);
        // No build is selected to name the base after.
        assert_eq!(level.items[2].detail, "Base +2");
        assert_eq!(level.items[3].detail, "stream");
    }

    #[test]
    fn navigation_restores_the_parent_cursor() {
        let mut nav = Nav::new();
        assert_eq!(nav.depth(), 0);
        nav.set_cursor(3);
        nav.push(MenuKey::Source);
        assert_eq!(nav.depth(), 1);
        assert_eq!(nav.cursor(), 0);
        nav.set_cursor(2);
        nav.push(MenuKey::Builds("nightly".into()));
        nav.set_cursor(7);

        assert!(nav.pop());
        assert_eq!(nav.key(), &MenuKey::Source);
        assert_eq!(nav.cursor(), 2, "the parent's cursor is restored");
        assert!(nav.pop());
        assert_eq!(nav.cursor(), 3);
        assert_eq!(nav.depth(), 0);
        // Already at the root: nothing to pop.
        assert!(!nav.pop());
        assert_eq!(nav.key(), &MenuKey::Root);
    }

    #[test]
    fn clamp_keeps_the_cursor_inside_a_shrunken_level() {
        let mut nav = Nav::new();
        nav.push(MenuKey::Device);
        nav.set_cursor(9);
        nav.clamp(3);
        assert_eq!(nav.cursor(), 2);
        // An empty level parks the cursor on the placeholder row.
        nav.clamp(0);
        assert_eq!(nav.cursor(), 0);
    }

    #[test]
    fn a_pending_level_shows_one_inert_placeholder() {
        let s = state();
        let level = build(&MenuKey::Builds("nightly".into()), &s);
        assert!(level.loading);
        assert_eq!(level.items.len(), 1);
        assert_eq!(level.items[0].action, Action::Inert);
        assert!(level.items[0].text.contains("loading"));
        assert_eq!(level.load, Some(LoadRequest::Index));
    }

    #[test]
    fn a_failed_level_reports_why_and_is_not_loading() {
        let mut s = state();
        let mut catalog = CatalogCache::default();
        catalog.builds.insert(
            "nightly".into(),
            Listing {
                items: Vec::new(),
                state: LoadState::Failed("GET …: connection refused".into()),
            },
        );
        s.catalog = Arc::new(catalog);
        let level = build(&MenuKey::Builds("nightly".into()), &s);
        assert!(!level.loading, "a failure must not look like progress");
        assert!(
            level.items[0].text.contains("failed"),
            "{:?}",
            level.items[0]
        );
    }

    #[test]
    fn build_rows_mark_the_selection_and_offer_details_for_it() {
        let mut s = state();
        let mut catalog = CatalogCache::default();
        catalog.builds.insert(
            "nightly".into(),
            Listing {
                items: refs(),
                state: LoadState::Loaded,
            },
        );
        s.catalog = Arc::new(catalog);
        s.selection.bundle = Some("nightly/20260812-83ddb68-15".into());

        let level = build(&MenuKey::Builds("nightly".into()), &s);
        assert_eq!(level.items.len(), 2);
        // The committed choice is not decorated; it is where the cursor opens.
        assert!(level.items[0].selected);
        assert!(!level.items[1].selected);
        assert_eq!(level.items[0].marker, Marker::None);
        assert_eq!(level.preferred_cursor, Some(0));
        // No manifest loaded yet, so no details popup is offered.
        assert!(!level.can_details());
        assert_eq!(
            level.items[0].action,
            Action::PickBundle("nightly/20260812-83ddb68-15".into())
        );
        // Rows carry no per-row fetch: the directory name is the label.
        assert!(level.items.iter().all(|i| i.on_focus.is_none()));
    }

    #[test]
    fn the_dev_channel_opens_straight_onto_its_builds() {
        let mut s = state();
        s.catalog = Arc::new(CatalogCache {
            channels: Listing {
                items: vec!["dev".into()],
                state: LoadState::Loaded,
            },
            ..CatalogCache::default()
        });
        let source = build(&MenuKey::Source, &s);
        assert_eq!(
            source.items[0].action,
            Action::Open(MenuKey::Builds("dev".into()))
        );
        let dev = build(&MenuKey::Builds("dev".into()), &s);
        assert_eq!(dev.crumb, "Source \u{203a} Dev");
        // Every channel level waits on the one index fetch.
        assert_eq!(dev.load, Some(LoadRequest::Index));
        assert_eq!(source.load, Some(LoadRequest::Index));
    }

    #[test]
    fn source_keeps_local_and_custom_reachable_with_no_network() {
        let mut s = state();
        s.catalog = Arc::new(CatalogCache {
            channels: Listing {
                items: Vec::new(),
                state: LoadState::Failed("offline".into()),
            },
            ..CatalogCache::default()
        });
        let level = build(&MenuKey::Source, &s);
        let labels: Vec<&str> = level.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(labels.len(), 3, "{labels:?}");
        assert!(labels[0].contains("failed"));
        assert_eq!(labels[1], "Local bundle");
        assert_eq!(labels[2], "Custom development build");
    }

    #[test]
    fn channels_are_ordered_familiarly() {
        let names = vec![
            "zzz".to_string(),
            "nightly".to_string(),
            "dev".to_string(),
            "release".to_string(),
            "release-candidate".to_string(),
        ];
        assert_eq!(
            ordered_channels(&names),
            ["release", "release-candidate", "nightly", "dev", "zzz"]
        );
    }

    #[test]
    fn a_hyphenated_channel_reads_as_words() {
        let mut s = state();
        s.catalog = Arc::new(CatalogCache {
            channels: Listing {
                items: vec!["release-candidate".to_string()],
                state: LoadState::Loaded,
            },
            ..CatalogCache::default()
        });
        let level = build(&MenuKey::Source, &s);
        assert_eq!(level.items[0].text, "Release candidate");
        assert_eq!(
            level.items[0].action,
            Action::Open(MenuKey::Builds("release-candidate".into())),
            "the label must not leak into the path"
        );
        assert_eq!(
            build(&MenuKey::Builds("release-candidate".into()), &s).title,
            "Release candidate"
        );
    }

    #[test]
    fn profiles_level_is_multi_pick_with_the_base_pinned() {
        let mut s = state();
        s.bundle = None;
        s.selection.mode = InstallMode::Custom;
        s.snapshot_builds = vec![SnapshotBuild {
            id: "b".into(),
            label: "b".into(),
            mtime: String::new(),
            source: Source::Server,
            base_location: "https://u.invalid/b/".into(),
            build_number: Some(1),
            profiles: vec![
                ProfilePack {
                    name: "Basic".into(),
                    build: "9".into(),
                    full: Some(PackFile {
                        location: "m".into(),
                        source: Source::Server,
                        size_bytes: 1024,
                        sha256: None,
                    }),
                    incremental: None,
                },
                ProfilePack {
                    name: "Desktop".into(),
                    build: "9".into(),
                    full: None,
                    incremental: Some(PackFile {
                        location: "d".into(),
                        source: Source::Server,
                        size_bytes: 2048,
                        sha256: None,
                    }),
                },
            ],
            home_pack: None,
            loaded: true,
            details: None,
        }];
        s.selection.snapshot_build = Some("b".into());

        let level = build(&MenuKey::Profiles, &s);
        assert_eq!(level.kind, LevelKind::MultiPick);
        let labels: Vec<&str> = level.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(
            labels,
            ["Basic (always)", "(all extra profiles)", "Desktop"]
        );
        // The base cannot be toggled off.
        assert_eq!(level.items[0].action, Action::Inert);
        assert_eq!(level.items[0].marker, Marker::Checked);
        assert_eq!(level.items[2].marker, Marker::Unchecked);
        assert_eq!(
            level.items[2].action,
            Action::ToggleProfile {
                name: "Desktop".into(),
                on: true
            }
        );
        assert_eq!(level.items[2].detail, "2.0 KiB");
    }

    #[test]
    fn fetch_level_opens_on_the_current_mode() {
        let level = build(&MenuKey::Fetch, &state());
        assert_eq!(level.items.len(), 2);
        // VerifyFirst is the default, and the cursor opens on it rather than the
        // row being marked.
        assert!(level.items[0].selected);
        assert_eq!(level.items[0].marker, Marker::None);
        assert_eq!(level.preferred_cursor, Some(0));
        assert_eq!(level.items[1].action, Action::PickFetch(FetchMode::Stream));
    }

    #[test]
    fn signature_tracks_what_is_rendered() {
        let mut s = state();
        let before = signature(&build(&MenuKey::Device, &s));
        s.selection.target_device = Some("/dev/mmcblk0".into());
        let after = signature(&build(&MenuKey::Device, &s));
        assert_ne!(before, after, "a new selection marker must redraw");

        // A pending level and a failed one look different, so the placeholder
        // gets replaced when the fetch finishes.
        let pending = signature(&build(&MenuKey::Local, &s));
        s.catalog = Arc::new(CatalogCache {
            local: Listing {
                items: Vec::new(),
                state: LoadState::Failed("nope".into()),
            },
            ..CatalogCache::default()
        });
        assert_ne!(pending, signature(&build(&MenuKey::Local, &s)));
    }

    #[test]
    fn dimmed_device_rows_stay_selectable() {
        let mut s = state();
        s.devices.push(StorageDevice {
            path: "/dev/sda".into(),
            kind: StorageKind::Usb,
            model: "stick".into(),
            size_bytes: 1024,
            removable: true,
            logical_block_size: 512,
        });
        let level = build(&MenuKey::Device, &s);
        assert!(level.items[1].dim);
        assert!(level.items[1].text.starts_with("! "));
        assert_eq!(level.items[1].action, Action::PickDevice("/dev/sda".into()));
    }

    #[test]
    fn a_ufs_target_offers_its_provisioning() {
        let mut s = state();
        s.devices = vec![StorageDevice {
            path: "/dev/sda".into(),
            kind: StorageKind::Ufs,
            model: "BWUFS256".into(),
            size_bytes: 256 * 1000 * 1000 * 1000,
            removable: false,
            logical_block_size: 4096,
        }];
        s.selection.target_device = Some("/dev/sda".into());

        // No probe yet: the device row and the way to the disk tools, and no
        // provisioning affordance to offer since there is nothing to say about it.
        let level = build(&MenuKey::Device, &s);
        assert_eq!(level.items.len(), 2);
        assert!(level.items[0].details.is_none());
        assert_eq!(level.items[1].action, Action::Open(MenuKey::Disks));

        // Once the probe lands, the selected UFS row gets a details popup and the
        // level gains the reprovisioning row, labelled with the verdict.
        let target = provision::Target::for_test("/dev/sda");
        s.ufs = Some(unprovisioned_status(target.clone()));
        let level = build(&MenuKey::Device, &s);
        assert_eq!(level.items.len(), 3);
        assert_eq!(
            level.items[0].details,
            Some(DetailsTarget::Ufs("/dev/sda".into()))
        );
        let row = &level.items[1];
        assert_eq!(row.action, Action::ReprovisionUfs(target.clone()));
        assert_eq!(row.detail, "unprovisioned");
        assert!(!row.dim, "a device needing work must not look inert");
        assert!(level.can_details());
        // The report reaches the popup rather than being hidden in the log.
        let (title, text) = details_text(&s, &DetailsTarget::Ufs("/dev/sda".into()));
        assert_eq!(title, "UFS provisioning");
        assert!(text.contains("/dev/sda"), "{text}");

        // A device that is already right keeps the row, dimmed, so the operator
        // can still see the verdict and open the report.
        let mut ok = unprovisioned_status(target);
        ok.mismatches.clear();
        s.ufs = Some(ok);
        let level = build(&MenuKey::Device, &s);
        assert_eq!(level.items[1].detail, "ok");
        assert!(level.items[1].dim);
    }

    #[test]
    fn a_blank_ufs_device_is_offered_with_no_targets_at_all() {
        // The chicken-and-egg this exists to break: a factory-blank UFS device has
        // no logical units, so no block device, so nothing in the target list — and
        // without a row to activate there would be no way to provision it.
        let mut s = state();
        s.devices.clear();
        s.selection.target_device = None;
        s.ufs = Some(unprovisioned_status(provision::Target::blank_for_test()));

        let level = build(&MenuKey::Device, &s);
        assert_eq!(level.items.len(), 2, "{:?}", level.items);
        let row = &level.items[0];
        assert!(
            row.text.starts_with("Provision UFS"),
            "a device with no logical units is provisioned, not reprovisioned: {:?}",
            row.text
        );
        // Named, so the operator can tell which device they are about to set up.
        assert!(row.text.contains("BIWIN BWU2A0526B128G"), "{:?}", row.text);
        assert_eq!(row.detail, "unprovisioned");
        assert!(!row.dim);
        assert!(matches!(row.action, Action::ReprovisionUfs(_)));
        // And no "(no targets found)" placeholder, which is what the operator used
        // to be left staring at.
        assert!(!row.text.contains("no targets"));
    }

    /// A UFS probe result standing in for a device that needs reprovisioning,
    /// built without touching hardware.
    fn unprovisioned_status(target: provision::Target) -> provision::Status {
        use crate::core::provision::{Mismatch, Plan};
        use crate::core::ufs::{ConfigDescriptor, DeviceDescriptor, GeometryDescriptor};

        // Minimal but real descriptors, so `Status` behaves as it would after a
        // probe: a 22/26-byte configuration layout and 4 MiB allocation units.
        let mut device_desc = vec![0u8; 0x59];
        device_desc[0x00] = 0x59;
        device_desc[0x1A] = 0x16;
        device_desc[0x1B] = 0x1A;
        let dev = DeviceDescriptor::parse(&device_desc).expect("device descriptor");
        let mut geometry_desc = vec![0u8; 0x57];
        geometry_desc[0x00] = 0x57;
        geometry_desc[0x01] = 0x07;
        geometry_desc[0x0F] = 0x20; // dSegmentSize = 8192 sectors
        geometry_desc[0x11] = 0x01; // one segment per allocation unit
        let geometry = GeometryDescriptor::parse(&geometry_desc).expect("geometry descriptor");

        provision::Status {
            target,
            scheme_origin: "built-in default".to_string(),
            current: ConfigDescriptor::empty(&dev).lus(),
            plan: Plan {
                descriptor: ConfigDescriptor::empty(&dev),
                clear: Vec::new(),
                boot_lun_en: 1,
                summary: Vec::new(),
            },
            boot_enable: 0,
            boot_lun_en: 0,
            config_locked: false,
            power_on_wp: false,
            permanent_wp: false,
            geometry,
            mismatches: vec![Mismatch {
                what: "LU 1 is absent, want it enabled".to_string(),
                critical: true,
                descriptor_write: true,
            }],
        }
    }

    #[test]
    fn disks_level_lists_every_disk_and_opens_its_info() {
        let mut s = state();
        s.devices.push(StorageDevice {
            path: "/dev/sda".into(),
            kind: StorageKind::Usb,
            model: "stick".into(),
            size_bytes: 8 << 30,
            removable: true,
            logical_block_size: 512,
        });
        let level = build(&MenuKey::Disks, &s);
        assert_eq!(level.crumb, "Device \u{203a} Disks");
        assert_eq!(level.items.len(), 2);
        assert_eq!(
            level.items[0].action,
            Action::Open(MenuKey::Disk("/dev/mmcblk0".into()))
        );
        assert!(!level.items[0].dim);
        assert_eq!(level.items[0].detail, "32.0 GiB");
        // A USB stick is listed and can be inspected, but flagged as no target.
        assert!(level.items[1].dim);
        assert!(level.items[1].text.starts_with("! "));
        assert_eq!(
            level.items[1].action,
            Action::Open(MenuKey::Disk("/dev/sda".into()))
        );

        s.devices.clear();
        let empty = build(&MenuKey::Disks, &s);
        assert_eq!(empty.items.len(), 1);
        assert_eq!(empty.items[0].action, Action::Inert);
        assert!(empty.items[0].text.contains("no disks found"));
    }

    #[test]
    fn a_disk_level_offers_erase_only_for_erasable_disks() {
        // The host's sysfs does not know the fake eMMC, so the level falls back
        // to what discovery knows and says why the live read failed.
        let mut s = state();
        s.devices.push(StorageDevice {
            path: "/dev/sda".into(),
            kind: StorageKind::Usb,
            model: "stick".into(),
            size_bytes: 8 << 30,
            removable: true,
            logical_block_size: 512,
        });
        let level = build(&MenuKey::Disk("/dev/mmcblk0".into()), &s);
        assert_eq!(level.crumb, "Device \u{203a} Disks \u{203a} /dev/mmcblk0");
        let erase = level.items.last().unwrap();
        assert_eq!(erase.action, Action::RequestErase("/dev/mmcblk0".into()));
        assert_eq!(erase.detail, "all data is lost");
        assert!(!erase.dim);
        // Model and size from discovery are still shown.
        assert!(level
            .items
            .iter()
            .any(|i| i.text == "Model" && i.detail == "eMMC"));
        assert!(level
            .items
            .iter()
            .any(|i| i.text == "Size" && i.detail == "32.0 GiB"));

        // A USB stick gets no erase action.
        let level = build(&MenuKey::Disk("/dev/sda".into()), &s);
        let last = level.items.last().unwrap();
        assert_eq!(last.action, Action::Inert);
        assert!(last.text.contains("Erase disk unavailable"));

        // A disk that vanished has nothing to erase either.
        let level = build(&MenuKey::Disk("/dev/gone".into()), &s);
        assert_eq!(level.items.len(), 1);
        assert_eq!(level.items[0].action, Action::Inert);
        assert!(level.items[0].text.contains("no longer present"));
    }

    #[test]
    fn erasing_from_the_disk_level_asks_first_and_erases_only_on_confirm() {
        let wiped = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = std::sync::Arc::clone(&wiped);
        let ctrl = Controller::with_disk_wiper(crate::core::Config::default(), move |_, _, d| {
            seen.lock().unwrap().push(d.path.clone());
            Ok(())
        });
        ctrl.update_for_test(|s| {
            s.phase = Phase::Ready;
            s.devices = vec![StorageDevice {
                path: "/dev/mmcblk0".into(),
                kind: StorageKind::SdCard,
                model: "SD32G".into(),
                size_bytes: 32 << 30,
                removable: true,
                logical_block_size: 512,
            }];
        });
        let level = build(&MenuKey::Disk("/dev/mmcblk0".into()), &ctrl.snapshot());
        let erase = level
            .items
            .iter()
            .position(|i| i.action == Action::RequestErase("/dev/mmcblk0".into()))
            .expect("erase row");

        // Activating the row only raises the question.
        assert_eq!(activate(&ctrl, &level, erase), Move::Stay);
        let prompt = ctrl.snapshot().prompt.expect("erase prompt");
        assert_eq!(
            prompt.kind,
            PromptKind::EraseDisk {
                disk: "/dev/mmcblk0".into()
            }
        );
        assert!(
            prompt.lines[0].contains("ALL DATA ON /dev/mmcblk0"),
            "{prompt:?}"
        );
        assert!(
            wiped.lock().unwrap().is_empty(),
            "nothing before the answer"
        );

        // Declining leaves the card alone.
        ctrl.dismiss_prompt();
        assert!(ctrl.snapshot().prompt.is_none());
        assert!(wiped.lock().unwrap().is_empty());

        // Confirming erases exactly the disk that was asked about.
        activate(&ctrl, &level, erase);
        ctrl.confirm_prompt();
        for _ in 0..200 {
            if ctrl.snapshot().phase == Phase::Ready && !wiped.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(*wiped.lock().unwrap(), ["/dev/mmcblk0"]);
        assert_eq!(ctrl.snapshot().phase, Phase::Ready);
    }
}
