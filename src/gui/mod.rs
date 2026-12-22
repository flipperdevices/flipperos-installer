//! Slint GUI frontend for the Flipper One 256x144 DRM/KMS screen.
//!
//! Like the TUI, this is a thin view over the shared [`Controller`]. The Slint
//! window renders the current [`AppState`] snapshot and drives navigation with
//! the on-device buttons (read straight from evdev — see the `panel` module). All
//! selection changes and the install action call back into the controller, so
//! the GUI and the serial-console TUI stay in lock-step.
//!
//! Slint is taken with the software renderer and *no backend*, so it supplies
//! no event loop: [`run_window`] is the loop, and it owns the panel and the
//! buttons as well. The LinuxKMS backend would have done all three, but its
//! libinput, libudev and libxkbcommon dependencies are not optional, and this
//! binary runs from an initramfs where every shared library has to be staged
//! alongside it.
//!
//! One consequence runs through this file: `slint`'s `unsafe-single-threaded`
//! feature is on, so no Slint handle may leave this thread. Snapshots from the
//! controller's worker threads arrive over an [`mpsc`] channel carrying plain
//! [`AppState`] values, and the loop is what touches the window.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use crate::core::connectivity;
use crate::core::menu::{self, DetailsTarget, Level, LevelKind, Nav};
use crate::core::model::{AppState, InstallMode, Phase};
use crate::core::Controller;

mod panel;

// The Slint UI is authored as external `.slint` files under `src/gui/ui/` (the
// path is relative to this source file). We compile them with the `slint!`
// proc-macro rather than a build.rs + `slint-build`: `slint-build` pulls in
// `i-slint-compiler` with its full default feature set, which unifies the fat
// `image` crate (avif/exr/tiff/rayon codecs) into the graph on a same-platform
// build, whereas the proc-macro's `slint-macros` uses a slim compiler that
// keeps `image` at just png/jpeg. Re-exporting from the external file gives the
// same generated `MainWindow` type (and `flipperos_installer::gui::MainWindow`
// export) with no extra dependencies.
slint::slint! {
    export { MainWindow, MenuEntry } from "ui/main.slint";
}

/// Convert one core menu row into the struct the Slint rows render.
fn entry(item: &menu::MenuItem) -> MenuEntry {
    MenuEntry {
        text: item.text.clone().into(),
        detail: item.detail.clone().into(),
        icon: item.icon.as_int(),
        marker: item.marker.as_int(),
        drill: item.drill,
        dim: item.dim,
        action: matches!(item.action, menu::Action::StartInstall),
    }
}

fn entries(level: &Level) -> slint::ModelRc<MenuEntry> {
    let rows: Vec<MenuEntry> = level.items.iter().map(entry).collect();
    slint::ModelRc::new(slint::VecModel::from(rows))
}

/// Everything [`run_window`] needs to drive the GUI: the window, the panel it is
/// drawn on, and the two ways the rest of the process talks to the loop.
///
/// None of this is `Send` — the window least of all — which is the point. It is
/// built on the thread that will run the loop and never leaves it.
pub struct Gui {
    window: MainWindow,
    /// The software-rendered surface behind `window`. Held separately because
    /// rendering goes through the adapter, not the component.
    surface: std::rc::Rc<slint::platform::software_renderer::MinimalSoftwareWindow>,
    panel: panel::Panel,
    /// Snapshots from the controller's worker threads.
    snapshots: mpsc::Receiver<AppState>,
    /// Set by the controller's exit hook, from whichever thread asked to quit.
    quit: Arc<AtomicBool>,
    cache: Arc<Mutex<AppState>>,
    nav: Arc<Mutex<Nav>>,
    detail_target: Arc<Mutex<Option<DetailsTarget>>>,
}

/// Build the window and wire it to `ctrl`, without starting the loop.
///
/// This is what opens the DRM/KMS panel and the button devices, so it is the
/// step that fails when there is no screen. Callers that run the GUI alongside
/// the TUI use it to bring the GUI up on the main thread *before* the TUI takes
/// over the terminal, so a failure here still reaches a sane console.
///
/// Must be called on the thread that will call [`run_window`].
pub fn build(ctrl: Arc<Controller>) -> Result<Gui, slint::PlatformError> {
    // Open the panel and the buttons before the platform, so a display failure
    // is an error from here rather than a half-initialised Slint.
    let panel = panel::Panel::open(&ctrl.config().kms_device, ctrl.config().debug_keys)
        .map_err(slint::PlatformError::Other)?;

    // The whole platform: a window adapter and a clock. It has to be installed
    // before any component is created, and exactly once.
    let surface = flipper_ui::slint_render::FlipperSlintPlatform::install();

    let win = MainWindow::new()?;
    win.show()?;

    // Input-debug trace: only wired under `--debug-keys`. Left unwired the
    // callback is a no-op, so keypresses never reach stderr / the shared console.
    if ctrl.config().debug_keys {
        win.on_trace_key(|text, screen, menu, cursor| {
            eprintln!("gui key: text=<{text}> screen={screen} menu={menu} cursor={cursor}");
        });
    }

    // A cache of the latest snapshot, so a callback carrying only a row index can
    // resolve it against exactly the rows that were on screen.
    let cache: Arc<Mutex<AppState>> = Arc::new(Mutex::new(ctrl.snapshot()));

    // Where this frontend is in the menu tree. Kept here rather than in the
    // shared state so arrow keys never take the state lock, and so the TUI can
    // sit on a different level at the same time.
    let nav: Arc<Mutex<Nav>> = Arc::new(Mutex::new(Nav::new()));

    // What the details popup is showing, so every snapshot can refresh it as the
    // sourcestamps arrive.
    let detail_target: Arc<Mutex<Option<DetailsTarget>>> = Arc::new(Mutex::new(None));

    {
        // Activate a row: the core performs the action and says where to go; we
        // apply that to the stack and repaint.
        let ctrl = Arc::clone(&ctrl);
        let cache = Arc::clone(&cache);
        let nav = Arc::clone(&nav);
        let weak = win.as_weak();
        win.on_activate(move |idx| {
            let state = cache.lock().unwrap().clone();
            let mut nav_now = nav.lock().unwrap();
            let level = menu::level(&nav_now, &state);
            let index = idx.max(0) as usize;
            nav_now.set_cursor(index);
            let mv = menu::activate(&ctrl, &level, index);
            nav_now.apply(mv);
            // A level that was just entered starts on its committed choice.
            let opened = menu::level(&nav_now, &state);
            if let Some(preferred) = opened.preferred_cursor {
                nav_now.set_cursor(preferred);
            }
            let nav_copy = nav_now.clone();
            drop(nav_now);

            menu::on_open(&ctrl, &opened);
            menu::on_focus(&ctrl, &opened, nav_copy.cursor());
            if let Some(win) = weak.upgrade() {
                apply_nav(&win, &state, &nav_copy);
            }
        });
    }
    {
        // Leave the current level. The stack lives in Rust, so Slint delegates
        // rather than decrementing a screen counter itself.
        let ctrl = Arc::clone(&ctrl);
        let cache = Arc::clone(&cache);
        let nav = Arc::clone(&nav);
        let weak = win.as_weak();
        win.on_back(move || {
            let state = cache.lock().unwrap().clone();
            let mut nav_now = nav.lock().unwrap();
            nav_now.pop();
            let nav_copy = nav_now.clone();
            drop(nav_now);
            let level = menu::level(&nav_copy, &state);
            menu::on_open(&ctrl, &level);
            if let Some(win) = weak.upgrade() {
                apply_nav(&win, &state, &nav_copy);
            }
        });
    }
    {
        // The level's own way on to the summary (the custom flow's Done).
        let ctrl = Arc::clone(&ctrl);
        let cache = Arc::clone(&cache);
        let nav = Arc::clone(&nav);
        let weak = win.as_weak();
        win.on_proceed(move || {
            let state = cache.lock().unwrap().clone();
            let mut nav_now = nav.lock().unwrap();
            let level = menu::level(&nav_now, &state);
            nav_now.apply(menu::proceed(&ctrl, &level));
            let nav_copy = nav_now.clone();
            drop(nav_now);
            if let Some(win) = weak.upgrade() {
                apply_nav(&win, &state, &nav_copy);
            }
        });
    }
    {
        let ctrl = Arc::clone(&ctrl);
        win.on_start_install(move || ctrl.start_install());
    }
    {
        // The reboot itself happens in `main`, after this event loop (and the
        // TUI's) has returned; all this does is record it and start the teardown.
        let ctrl = Arc::clone(&ctrl);
        win.on_reboot(move || ctrl.request_reboot());
    }
    {
        // Re-scan sources off the event-loop thread, like the TUI's Refresh.
        let ctrl = Arc::clone(&ctrl);
        win.on_refresh(move || {
            let ctrl = Arc::clone(&ctrl);
            std::thread::spawn(move || ctrl.refresh_sources());
        });
    }
    {
        // Start whatever lazy fetch the rows now on screen need. Deduping happens
        // in the controller, which both frontends share.
        let ctrl = Arc::clone(&ctrl);
        let cache = Arc::clone(&cache);
        let nav = Arc::clone(&nav);
        win.on_ensure_visible(move |first, count| {
            let state = cache.lock().unwrap().clone();
            let nav_now = nav.lock().unwrap().clone();
            let level = menu::level(&nav_now, &state);
            menu::on_visible(&ctrl, &level, first.max(0) as usize, count.max(0) as usize);
        });
    }
    {
        // Record every arrow move in the stack. Each snapshot repaints the cursor
        // from it, so without this a background fetch landing would snap the
        // highlight back to wherever the level was opened.
        let cache = Arc::clone(&cache);
        let nav = Arc::clone(&nav);
        let weak = win.as_weak();
        win.on_cursor_moved(move |idx| {
            let index = idx.max(0) as usize;
            let mut nav_now = nav.lock().unwrap();
            nav_now.set_cursor(index);
            let nav_copy = nav_now.clone();
            drop(nav_now);
            // VIEW is per-row, so its availability follows the highlight.
            if nav_copy.depth() > 0 {
                let state = cache.lock().unwrap().clone();
                let level = menu::level(&nav_copy, &state);
                if let Some(win) = weak.upgrade() {
                    win.set_level_can_details(level.details_at(index).is_some());
                }
            }
        });
    }
    {
        // Answering the core's prompt only calls the controller: it clears the
        // prompt in the shared state, and the snapshot that follows is what takes
        // the popup down — in both frontends at once.
        let ctrl = Arc::clone(&ctrl);
        win.on_confirm_prompt(move || ctrl.confirm_prompt());
    }
    {
        let ctrl = Arc::clone(&ctrl);
        win.on_dismiss_prompt(move || ctrl.dismiss_prompt());
    }
    {
        // Like the prompt, the status window is the core's: skipping it only
        // tells the controller, and the snapshot that follows takes it down.
        let ctrl = Arc::clone(&ctrl);
        win.on_skip_source_gate(move || ctrl.dismiss_source_gate());
    }
    {
        let cache = Arc::clone(&cache);
        let nav = Arc::clone(&nav);
        let detail_target = Arc::clone(&detail_target);
        let weak = win.as_weak();
        win.on_show_details(move |idx| {
            let state = cache.lock().unwrap().clone();
            let nav_now = nav.lock().unwrap().clone();
            let level = menu::level(&nav_now, &state);
            if let Some(target) = level.details_at(idx.max(0) as usize) {
                *detail_target.lock().unwrap() = Some(target);
                if let Some(win) = weak.upgrade() {
                    apply_details(&win, &state, &detail_target.lock().unwrap());
                }
            }
        });
    }

    // Close this frontend when either frontend's Reboot action asks the
    // installer to shut down. The hook runs on whichever thread asked, which is
    // what lets the TUI (on its own thread) end the GUI loop that owns the main
    // thread — without it, quitting the TUI would leave the process running and
    // nothing would ever reboot. A flag rather than a call into Slint, because
    // nothing off this thread may touch the window.
    let quit = Arc::new(AtomicBool::new(false));
    {
        let quit = Arc::clone(&quit);
        ctrl.on_exit(move || quit.store(true, Ordering::Release));
    }

    // Subscribe: hand every snapshot to the loop over a channel. `subscribe`
    // delivers the current state synchronously before it returns, so the first
    // frame the loop draws already has whatever discovery has found.
    let (tx, snapshots) = mpsc::channel();
    ctrl.subscribe(move |snapshot| {
        let _ = tx.send(snapshot);
    });

    Ok(Gui {
        window: win,
        surface,
        panel,
        snapshots,
        quit,
        cache,
        nav,
        detail_target,
    })
}

/// Build the window, wire it to `ctrl`, and run the loop.
pub fn run(ctrl: Arc<Controller>) -> Result<(), slint::PlatformError> {
    run_window(build(ctrl)?)
}

/// Drive an already-built GUI until something asks it to stop.
///
/// Split out from [`run`] so a caller can build on the main thread (bringing the
/// screen up) before starting other frontends, then block here.
///
/// Each turn drains the buttons, drains the snapshot channel, and repaints if
/// either produced anything. The repaint is conditional twice over: `dirty`
/// skips the work when nothing happened, and `Panel::present` skips the commit
/// when Slint reports no damage, so an idle installer transmits nothing over
/// SPI at all.
pub fn run_window(gui: Gui) -> Result<(), slint::PlatformError> {
    let Gui {
        window,
        surface,
        mut panel,
        snapshots,
        quit,
        cache,
        nav,
        detail_target,
    } = gui;

    // Nothing here calls `slint::platform::update_timers_and_animations`, and
    // nothing repaints on a clock: this UI has no `animate` blocks and starts no
    // Slint timers, so every frame is a reaction to a key or a snapshot. Adding
    // an animation to the .slint would need both that call and a redraw while
    // `window.has_active_animations()`, or it would start and then stall.
    //
    // The first turn always draws: nothing has been on the panel yet.
    let mut dirty = true;
    while !quit.load(Ordering::Acquire) {
        if panel.pump_keys(window.window()) {
            dirty = true;
        }
        // A swipe scrolls whatever text is on screen; the UI decides what that is.
        let lines = panel.pump_swipes();
        if lines != 0 {
            window.invoke_scroll_lines(lines);
            dirty = true;
        }

        for snapshot in snapshots.try_iter() {
            dirty = true;
            apply_snapshot(&window, &snapshot, &cache, &nav, &detail_target);
        }

        // Checked again here: a key or a snapshot may have been the Reboot that
        // ends the run, and there is no point painting a frame nobody sees.
        if quit.load(Ordering::Acquire) {
            break;
        }

        if dirty {
            dirty = false;
            surface.request_redraw();
            panel
                .present(&surface)
                .map_err(slint::PlatformError::Other)?;
        }

        panel.wait();
    }
    Ok(())
}

/// Apply one snapshot to the window, in the order the screens depend on.
fn apply_snapshot(
    win: &MainWindow,
    snapshot: &AppState,
    cache: &Mutex<AppState>,
    nav: &Mutex<Nav>,
    detail_target: &Mutex<Option<DetailsTarget>>,
) {
    *cache.lock().unwrap() = snapshot.clone();
    let mut nav_now = nav.lock().unwrap();
    // An install takes over the screen, so drop back to the summary.
    if matches!(snapshot.phase, Phase::Installing) {
        nav_now.reset();
    }
    let nav_copy = nav_now.clone();
    drop(nav_now);
    apply(win, snapshot);
    apply_nav(win, snapshot, &nav_copy);
    apply_details(win, snapshot, &detail_target.lock().unwrap());
    // These two own `screen` while they are up, so they come last, the prompt
    // last of all: a question outranks the status window, which outranks
    // whatever level `apply_nav` just decided to show.
    apply_source_gate(win, snapshot, &nav_copy);
    apply_prompt(win, snapshot, &nav_copy);
}

/// Raise, refresh or drop the status window (screen 4) that waits for an
/// update source. Like the prompt it lives in the shared state, so this is the
/// only place that puts the GUI on that screen or takes it off.
fn apply_source_gate(win: &MainWindow, state: &AppState, nav: &Nav) {
    if !state.awaiting_source() {
        if win.get_screen() == SOURCE_SCREEN {
            win.set_screen(menu_screen(nav));
        }
        return;
    }
    let status = connectivity::source_status(state);
    win.set_source_title(status.title.into());
    win.set_source_network(status.network.into());
    win.set_source_media(status.media.into());
    win.set_source_help(status.help.join("\n\n").into());
    // A prompt keeps the screen; this one shows once it is answered.
    if win.get_screen() != SOURCE_SCREEN && win.get_screen() != PROMPT_SCREEN {
        win.set_source_scroll(0);
        win.set_screen(SOURCE_SCREEN);
    }
}

/// The screen the menus are on: the summary, or the level popup over it.
fn menu_screen(nav: &Nav) -> i32 {
    if nav.depth() > 0 {
        1
    } else {
        0
    }
}

/// Best-effort check for whether there is a display to draw on.
///
/// Callers use this to choose frontends before committing to one, so it has to
/// be cheap and side-effect free: opening the panel for real acquires DRM master
/// and waits for it, which is [`build`]'s job, not this one's. A node that
/// exists but cannot be driven still fails there — but the common "no display at
/// all" case is caught here, and the failure is a returned error either way.
pub fn display_available() -> bool {
    std::fs::read_dir("/dev/dri")
        .map(|entries| {
            entries
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("card"))
        })
        .unwrap_or(false)
}

/// Fill the details popup (title + source-stamp text) for the currently open
/// target, resolving it against the freshest snapshot.
fn apply_details(win: &MainWindow, state: &AppState, target: &Option<DetailsTarget>) {
    let (title, text) = match target {
        Some(target) => menu::details_text(state, target),
        None => (String::new(), String::new()),
    };
    win.set_details_title(title.into());
    win.set_details_text(text.into());
}

/// Raise or drop the core's modal prompt (screen 3).
///
/// The prompt lives in the shared state, so this is the only thing that puts the
/// GUI on that screen and the only thing that takes it off again — pressing a
/// soft button just answers the controller. Called after [`apply_nav`], whose
/// `screen` decision it overrides while a prompt is pending.
fn apply_prompt(win: &MainWindow, state: &AppState, nav: &Nav) {
    let Some(prompt) = &state.prompt else {
        // Back to whatever was on screen before, unless a level popup or the
        // summary is already showing: the status window if it is still
        // waiting, else the menus.
        if win.get_screen() == PROMPT_SCREEN {
            win.set_screen(if state.awaiting_source() {
                SOURCE_SCREEN
            } else {
                menu_screen(nav)
            });
        }
        return;
    };
    win.set_prompt_title(prompt.title.clone().into());
    win.set_prompt_confirm(prompt.confirm.clone().into());
    win.set_prompt_cancel(prompt.cancel.clone().into());
    win.set_prompt_text(prompt.lines.join("\n").into());
    if win.get_screen() != PROMPT_SCREEN {
        win.set_prompt_scroll(0);
        win.set_screen(PROMPT_SCREEN);
    }
}

/// `screen` value of the confirmation prompt; see the property's comment in
/// `ui/main.slint`.
const PROMPT_SCREEN: i32 = 3;
/// `screen` value of the status window waiting for an update source.
const SOURCE_SCREEN: i32 = 4;
/// How much of an install's log the log view holds, newest last. The serial
/// console and the web page have all of it.
const LOG_VIEW_LINES: usize = 200;

/// Push the menu rows and the navigation position into the Slint properties.
///
/// The summary rows are set unconditionally: the GUI draws them dimmed behind an
/// open level. `screen` follows the stack depth, so leaving the last level is
/// what returns to the summary — except while a prompt is up, which
/// [`apply_prompt`] owns.
fn apply_nav(win: &MainWindow, state: &AppState, nav: &Nav) {
    win.set_summary_items(entries(&menu::root_level(state)));

    let level = menu::level(nav, state);
    win.set_level_items(entries(&level));
    win.set_level_title(level.title.clone().into());
    win.set_level_multi(level.kind == LevelKind::MultiPick);
    win.set_level_can_refresh(level.can_refresh);
    win.set_level_proceed(
        level
            .proceed
            .as_ref()
            .map(|p| p.caption.clone())
            .unwrap_or_default()
            .into(),
    );

    // Keep the cursor inside a level whose contents just changed — a level that
    // was showing a single "(loading…)" row may now have a hundred entries, or
    // none at all.
    let cursor = (nav.cursor() as i32).min(level.items.len().saturating_sub(1) as i32);
    win.set_cursor(cursor.max(0));
    win.set_level_can_details(level.details_at(cursor.max(0) as usize).is_some());

    // A pending prompt or the status window owns the screen; `apply_prompt`
    // and `apply_source_gate` restore it afterwards.
    if win.get_screen() == PROMPT_SCREEN || win.get_screen() == SOURCE_SCREEN {
        return;
    }
    if nav.depth() == 0 {
        win.set_menu_index((nav.cursor() as i32).min(level.items.len().saturating_sub(1) as i32));
        // The details popup belongs to a level, so it cannot outlive one.
        if win.get_screen() != 0 {
            win.set_screen(0);
        }
    } else if win.get_screen() == 0 {
        win.set_screen(1);
    }
}

/// Push the parts of a state snapshot that are not menu rows: the header, the
/// progress bar and the status lines.
fn apply(win: &MainWindow, state: &AppState) {
    // Header: "Device type: <model> [<id>]". The model is the device-tree human
    // string; the bracketed id is the device type we mapped it to.
    win.set_device_type_text(
        format!(
            "Device type: {} [{}]",
            state.board.model, state.board.board_id
        )
        .into(),
    );
    win.set_progress(state.progress);
    win.set_can_install(state.can_install());
    win.set_can_reboot(state.can_reboot());

    // The progress bar + log line only appear once installation has started;
    // until then the freed line shows a discovery/summary count instead. A bundle
    // uploaded over the network shows its upload there too.
    let installing = matches!(
        state.phase,
        Phase::Receiving | Phase::Installing | Phase::Erasing | Phase::Done | Phase::Failed(_)
    );
    win.set_installing(installing);
    // Hide Refresh while discovery / install is in flight.
    win.set_busy(state.phase.is_busy());
    win.set_status_text(state.log.last().cloned().unwrap_or_default().into());
    if installing {
        let run = state.run_log_start as i32;
        let new_run = win.get_log_run() != run;
        // Scrolled back during a run, the operator is reading: hold the text
        // still until they scroll to its end again. Only the newest lines are
        // kept, so new ones would push the old off the top and slide the text
        // under them. Once the run is over nothing slides, and its last lines
        // must not be held back.
        if new_run || win.get_log_follow() || !state.phase.is_busy() {
            // The run's newest lines only: the panel wraps and lays out all of
            // what it is given on every change, in software.
            let lines = state.run_log();
            let log = lines[lines.len().saturating_sub(LOG_VIEW_LINES)..].join("\n");
            // A progress update repeats the same text; leave it be, or the
            // panel would lay it out again for nothing.
            if win.get_log_text() != log.as_str() {
                win.set_log_text(log.into());
            }
        }
        win.set_log_run(run);
    }
    // What the current flow has to choose from: bundles for a bundle install,
    // the image server's builds for a custom one.
    let builds = match state.selection.mode {
        InstallMode::Bundle => {
            state
                .catalog
                .builds
                .values()
                .map(|l| l.items.len())
                .sum::<usize>()
                + state.catalog.local.items.len()
        }
        InstallMode::Custom => {
            state.uboot_builds.len()
                + state.boot_menu_builds.len()
                + state.recovery_builds.len()
                + state.mcu_builds.len()
                + state.snapshot_builds.len()
        }
    };
    let info = match state.phase {
        Phase::Discovering => "discovering…".to_string(),
        Phase::Searching => "looking for bundles…".to_string(),
        _ => format!("{} target(s), {builds} build(s) found", state.devices.len()),
    };
    win.set_info_text(info.into());

    // Everything list-shaped — the summary rows and the open level's rows, with
    // their values, markers and chevrons — is built by `core::menu` and pushed by
    // `apply_nav`, which the same subscriber calls.
}
