// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Flipper FZCO

//! The web frontend: install over a USB cable from a browser or a script.
//!
//! It brings up the USB link (see [`crate::net`]) and serves, on the board's
//! address there:
//!
//! | Path | What |
//! |---|---|
//! | `GET /` | the installation form |
//! | `POST`/`PUT /install` | upload a bundle and install it, see [`upload`] |
//! | `GET /log` | the activity log, following a running install |
//! | `GET /status` | the installer's state, as JSON |
//! | `GET /disks` | every discovered disk with its partitions and filesystems |
//! | `POST /erase` | erase one whole storage device, confirmed by naming it twice |
//! | `POST /reboot` | reboot into the installed system |
//!
//! Every path also answers an `OPTIONS` preflight, so a recovery page served
//! from another origin can use the same API; see [`cors`] for which origins
//! may.
//!
//! A browser (which asks for `text/html`) gets pages; anything else gets plain
//! text or JSON from the very same paths, so a client app needs to know no more
//! than the form's field names. Pages work without scripts; `app.js` adds an
//! upload progress bar and nothing else of substance.
//!
//! Like the other two frontends, this one only drives the shared
//! [`Controller`]: an install started here shows on the device's screen and
//! the serial console, and one started there shows here.

pub mod cors;
pub mod http;
mod hub;
mod multipart;
mod pages;
mod upload;

use std::io::{self, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::json;

use crate::core::model::{AppState, Phase};
use crate::core::{disk, Controller};
use crate::net::{self, Subnet};
use crate::version;

use hub::Hub;

const STYLE: &str = include_str!("assets/style.css");
const SCRIPT: &str = include_str!("assets/app.js");

/// Connections served at once. A browser opens a few; more than this on a
/// point-to-point cable means something is wrong.
const MAX_CONNECTIONS: usize = 8;

/// How long a connection may sit idle in either direction. Bounds how long a
/// stalled upload holds the installer in its Receiving phase.
const IO_TIMEOUT: Duration = Duration::from_secs(60);

/// How often an idle log stream checks that its client is still there.
const HANGUP_CHECK: Duration = Duration::from_secs(5);

/// Origins whose first refused request is logged. A page that keeps trying,
/// or many pages, would otherwise fill the device's screen.
const REFUSALS_LOGGED: usize = 16;

/// Where and how to serve.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Serve here instead of on the USB link, and leave the USB port alone. For
    /// installing over Ethernet, or running the installer on a development host.
    pub listen: Option<SocketAddr>,
    /// The USB device controller to bind the gadget to; the only one if `None`.
    pub udc: Option<String>,
    /// The USB link's addressing.
    pub subnet: Subnet,
    /// Origins, besides loopback ones, whose pages may use the API from
    /// another site; see [`cors`].
    pub allow_origins: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            listen: None,
            udc: None,
            subnet: Subnet::DEFAULT,
            allow_origins: Vec::new(),
        }
    }
}

/// What every connection shares.
struct Ctx {
    ctrl: Arc<Controller>,
    hub: Arc<Hub>,
    allow_origins: Vec<String>,
    /// Origins refused so far, each logged once; see [`REFUSALS_LOGGED`].
    refused: Mutex<Vec<String>>,
    active: AtomicUsize,
    stop: AtomicBool,
}

/// The running server.
pub struct Running {
    pub addr: SocketAddr,
    accept: JoinHandle<()>,
}

impl Running {
    /// Block until the server stops, which it does when the installer closes
    /// its frontends (see [`Controller::request_reboot`]).
    pub fn wait(self) {
        let _ = self.accept.join();
    }
}

/// Bring up the USB link (unless told to listen elsewhere) and start serving
/// on a thread of its own.
pub fn start(ctrl: &Arc<Controller>, settings: Settings) -> Result<Running, String> {
    let addr = match settings.listen {
        Some(addr) => addr,
        None => {
            let log_ctrl = Arc::clone(ctrl);
            let ifname = net::start(
                settings.udc.as_deref(),
                settings.subnet,
                Arc::new(move |line| log_ctrl.log(line)),
            )
            .map_err(|e| format!("usb: {e}"))?;
            ctrl.log(format!(
                "usb: {ifname} is up as {}; the host gets {} over DHCP",
                settings.subnet,
                settings.subnet.host()
            ));
            ctrl.note_usb_link(&ifname, format!("http://{}/", settings.subnet.addr));
            SocketAddr::from((settings.subnet.addr, 80))
        }
    };
    let listener = TcpListener::bind(addr).map_err(|e| format!("web: listen on {addr}: {e}"))?;
    let addr = listener.local_addr().unwrap_or(addr);

    let ctx = Arc::new(Ctx {
        ctrl: Arc::clone(ctrl),
        hub: Hub::new(ctrl),
        allow_origins: settings.allow_origins,
        refused: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        stop: AtomicBool::new(false),
    });
    {
        let ctx = Arc::clone(&ctx);
        ctrl.on_exit(move || {
            ctx.stop.store(true, Ordering::SeqCst);
            // Wake the accept loop so it sees the flag.
            let _ = TcpStream::connect_timeout(&addr, Duration::from_secs(1));
        });
    }
    let accept = std::thread::Builder::new()
        .name("web".to_string())
        .spawn(move || accept_loop(ctx, listener))
        .map_err(|e| format!("web: start: {e}"))?;
    ctrl.log(format!("web: serving http://{addr}/"));
    Ok(Running { addr, accept })
}

fn accept_loop(ctx: Arc<Ctx>, listener: TcpListener) {
    for stream in listener.incoming() {
        if ctx.stop.load(Ordering::SeqCst) {
            return;
        }
        let Ok(mut stream) = stream else { continue };
        if ctx.active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            ctx.active.fetch_sub(1, Ordering::SeqCst);
            let _ = http::respond(
                &mut stream,
                503,
                "text/plain; charset=utf-8",
                b"error: too many connections\n",
                &[],
            );
            continue;
        }
        let conn_ctx = Arc::clone(&ctx);
        let spawned = std::thread::Builder::new()
            .name("web-conn".to_string())
            .spawn(move || {
                serve(&conn_ctx, stream);
                conn_ctx.active.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            ctx.active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Answer the one request a connection carries.
fn serve(ctx: &Ctx, stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(64 * 1024, read_half);
    let mut w = stream;
    let req = match http::read_head(&mut reader) {
        Ok(req) => req,
        Err(http::HeadError::Closed) => return,
        Err(http::HeadError::Bad(status, msg)) => {
            let _ = plain(&mut w, status, &format!("error: {msg}\n"));
            return;
        }
    };
    let verdict = cors::judge(req.header("origin"), req.header("host"), &ctx.allow_origins);
    if let cors::Verdict::Allowed(origin) = &verdict {
        http::set_connection_headers(vec![
            ("Access-Control-Allow-Origin".to_string(), origin.clone()),
            ("Vary".to_string(), "Origin".to_string()),
        ]);
    } else if !matches!(verdict, cors::Verdict::NoOrigin) {
        http::set_connection_headers(vec![("Vary".to_string(), "Origin".to_string())]);
    }
    // Write errors mean the client left; there is nobody to tell.
    let _ = if req.method == "OPTIONS" {
        preflight(&req, &verdict, &mut w)
    } else if let (cors::Verdict::Refused(origin), false) =
        (&verdict, matches!(req.method.as_str(), "GET" | "HEAD"))
    {
        // A page may navigate here or read nothing; it may not change
        // anything. The browser would hide the answer from the page anyway;
        // refusing keeps the request itself from doing anything.
        if first_refusal(ctx, origin) {
            ctx.ctrl.log(format!(
                "web: refused {} {} from {origin}",
                req.method, req.path
            ));
        }
        // Read a small body so closing does not reset the connection under
        // the answer; a large one is cut off, which is what it deserves. A
        // client waiting for the go-ahead has sent none.
        if !req.expects_continue() {
            let _ = io::copy(
                &mut http::body(&req, &mut reader).take(64 * 1024),
                &mut io::sink(),
            );
        }
        plain(
            &mut w,
            403,
            &format!("error: pages from {origin} may not use this installer\n"),
        )
    } else {
        route(ctx, &req, &mut reader, &mut w)
    };
    http::set_connection_headers(Vec::new());
}

/// Whether `origin` is refused for the first time, and so worth a line in the
/// log. Past [`REFUSALS_LOGGED`] origins, none is.
fn first_refusal(ctx: &Ctx, origin: &str) -> bool {
    let mut seen = ctx.refused.lock().unwrap();
    if seen.len() >= REFUSALS_LOGGED || seen.iter().any(|o| o == origin) {
        return false;
    }
    seen.push(origin.to_string());
    true
}

/// The methods each path answers, for `Allow` and preflights.
fn methods(path: &str) -> Option<&'static str> {
    match path {
        "/" | "/style.css" | "/app.js" | "/log" | "/status" | "/disks" => Some("GET"),
        "/install" => Some("POST, PUT"),
        "/reboot" | "/erase" => Some("POST"),
        _ => None,
    }
}

/// `OPTIONS`: what a path allows, and, for a browser's CORS preflight, whether
/// the page asking may send the request it is about to.
fn preflight(req: &http::Request, verdict: &cors::Verdict, w: &mut TcpStream) -> io::Result<()> {
    let Some(allow) = methods(&req.path) else {
        return plain(
            w,
            404,
            &format!("error: there is nothing at {}\n", req.path),
        );
    };
    if let cors::Verdict::Refused(origin) = verdict {
        return plain(
            w,
            403,
            &format!("error: pages from {origin} may not use this installer\n"),
        );
    }
    let mut extra = vec![("Allow", allow)];
    if matches!(verdict, cors::Verdict::Allowed(_)) {
        extra.extend([
            ("Access-Control-Allow-Methods", allow),
            // The only header a script sets that is not safe by default: a
            // bundle goes up as application/zstd or similar.
            ("Access-Control-Allow-Headers", "Content-Type"),
            ("Access-Control-Max-Age", "600"),
        ]);
        // The preflight of Chrome's Private Network Access, which asked before
        // a public page reached a device on the local network. Chrome now asks
        // the user instead (Local Network Access), but an older one may still
        // send this.
        if req
            .header("access-control-request-private-network")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        {
            extra.push(("Access-Control-Allow-Private-Network", "true"));
        }
    }
    http::no_content(w, &extra)
}

fn route(
    ctx: &Ctx,
    req: &http::Request,
    reader: &mut BufReader<TcpStream>,
    w: &mut TcpStream,
) -> io::Result<()> {
    let html = req.wants_html();
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => {
            let page = pages::index(
                &ctx.hub.snapshot(),
                &pages::FormValues::default(),
                None,
                &host(req, w),
            );
            http::respond(w, 200, HTML, page.as_bytes(), &[])
        }
        ("GET", "/style.css") => {
            http::respond(w, 200, "text/css; charset=utf-8", STYLE.as_bytes(), &[])
        }
        ("GET", "/app.js") => http::respond(
            w,
            200,
            "text/javascript; charset=utf-8",
            SCRIPT.as_bytes(),
            &[],
        ),
        ("POST" | "PUT", "/install") => upload::handle(ctx, req, reader, w),
        ("GET", "/log") => log(ctx, req, w),
        ("GET", "/status") => {
            let body = status(&ctx.hub.snapshot()).to_string() + "\n";
            http::respond(w, 200, "application/json", body.as_bytes(), &[])
        }
        ("GET", "/disks") => disks(ctx, req, w),
        ("POST", "/erase") => erase(ctx, req, reader, w),
        ("POST", "/reboot") => reboot(ctx, req, reader, w),
        (_, path) => {
            let allow = methods(path);
            let (status, msg) = match allow {
                Some(_) => (405, format!("{} is not allowed here", req.method)),
                None => (404, format!("there is nothing at {path}")),
            };
            let extra: Vec<(&str, &str)> = allow.map(|a| ("Allow", a)).into_iter().collect();
            if html {
                let page = pages::message(&ctx.hub.snapshot(), http::reason(status), &msg);
                http::respond(w, status, HTML, page.as_bytes(), &extra)
            } else {
                http::respond(
                    w,
                    status,
                    TEXT,
                    format!("error: {msg}\n").as_bytes(),
                    &extra,
                )
            }
        }
    }
}

const HTML: &str = "text/html; charset=utf-8";
const TEXT: &str = "text/plain; charset=utf-8";

fn plain<W: Write>(w: &mut W, status: u16, body: &str) -> io::Result<()> {
    http::respond(w, status, TEXT, body.as_bytes(), &[])
}

/// The address the client reached us at, for the examples on the form.
fn host(req: &http::Request, w: &TcpStream) -> String {
    req.header("host")
        .map(str::to_string)
        .or_else(|| w.local_addr().ok().map(|a| a.to_string()))
        .unwrap_or_default()
}

/// `GET /log[?since=N][&follow=1]`
fn log(ctx: &Ctx, req: &http::Request, w: &mut TcpStream) -> io::Result<()> {
    let since = req.param("since").and_then(|s| s.parse().ok()).unwrap_or(0);
    let follow = matches!(req.param("follow"), Some("1" | "true" | "yes"));
    let until = if follow && !req.wants_html() {
        Until::Forever
    } else {
        Until::RunEnds
    };
    if req.wants_html() {
        let conn = w.try_clone()?;
        let mut out = http::stream(&mut *w, 200, HTML)?;
        out.write_all(pages::log_open(&ctx.hub.snapshot()).as_bytes())?;
        let end = follow_log(ctx, &mut out, since, Format::Html, until, &conn)?;
        out.write_all(pages::log_close(&end).as_bytes())?;
        out.finish()
    } else {
        let conn = w.try_clone()?;
        let mut out = http::stream(&mut *w, 200, TEXT)?;
        follow_log(ctx, &mut out, since, Format::Plain, until, &conn)?;
        out.finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Until {
    /// Until nothing is running: the end of an install, or at once when idle.
    RunEnds,
    /// Until the client hangs up.
    Forever,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Plain,
    Html,
}

/// Send the log lines after `seq`, then each new one as it is logged, until
/// `until`. Returns the state it stopped at.
fn follow_log<W: Write>(
    ctx: &Ctx,
    out: &mut W,
    mut seq: u64,
    format: Format,
    until: Until,
    conn: &TcpStream,
) -> io::Result<Arc<AppState>> {
    let mut state = ctx.hub.snapshot();
    loop {
        let (dropped, lines) = state.log_since(seq);
        let mut chunk = String::new();
        if dropped > 0 {
            let note = format!("[{dropped} earlier line(s) are no longer kept]");
            chunk.push_str(&match format {
                Format::Plain => note + "\n",
                Format::Html => pages::log_line(&note),
            });
        }
        for line in lines {
            match format {
                Format::Plain => {
                    chunk.push_str(line);
                    chunk.push('\n');
                }
                Format::Html => chunk.push_str(&pages::log_line(line)),
            }
        }
        if !chunk.is_empty() {
            out.write_all(chunk.as_bytes())?;
        }
        seq = state.log_seq;
        if until == Until::RunEnds && !state.phase.is_busy() {
            return Ok(state);
        }
        if hung_up(conn) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        state = ctx.hub.wait(seq, state.phase.is_busy(), HANGUP_CHECK);
    }
}

/// Whether the client closed its end. A stream that only writes would
/// otherwise not notice until the next line is logged, which, on an idle
/// installer, may be never.
fn hung_up(conn: &TcpStream) -> bool {
    let mut fd = libc::pollfd {
        fd: conn.as_raw_fd(),
        events: libc::POLLRDHUP,
        revents: 0,
    };
    // SAFETY: one valid pollfd, no waiting.
    let n = unsafe { libc::poll(&mut fd, 1, 0) };
    n > 0 && fd.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0
}

/// The last line of a plain-text install log.
fn status_line(state: &AppState) -> String {
    match &state.phase {
        Phase::Done => "status: done\n".to_string(),
        Phase::Failed(e) => format!("status: failed: {e}\n"),
        other => format!("status: {}\n", other.label()),
    }
}

/// `GET /status`
fn status(s: &AppState) -> serde_json::Value {
    let phase = match s.phase {
        Phase::Discovering => "discovering",
        Phase::Searching => "searching",
        Phase::Ready => "ready",
        Phase::Provisioning => "provisioning",
        Phase::Erasing => "erasing",
        Phase::Receiving => "receiving",
        Phase::Installing => "installing",
        Phase::Done => "done",
        Phase::Failed(_) => "failed",
    };
    let error = match &s.phase {
        Phase::Failed(e) => Some(e.as_str()),
        _ => None,
    };
    json!({
        "version": version::VERSION,
        "revision": version::revision(),
        "phase": phase,
        "phase_label": s.phase.label(),
        "error": error,
        "progress": s.progress,
        "dry_run": s.dry_run,
        "board": { "id": s.board.board_id, "model": s.board.model },
        "mcu": s.mcu.as_ref().map(|m| json!({ "version": m.version, "target": m.target })),
        "devices": s.devices.iter().map(|d| json!({
            "path": d.path,
            "kind": d.kind.as_str(),
            "model": d.model.trim(),
            "size_bytes": d.size_bytes,
            "removable": d.removable,
        })).collect::<Vec<_>>(),
        "target": s.selection.target_device,
        // Whether the UFS device does not match the Flipper scheme, so that
        // `/install` takes a bundle for it only with `ufs=reprovision`. Read
        // from the probe itself rather than through the selected target: a
        // factory-blank device has no block node to be selected.
        "ufs_needs_reprovision": s.ufs.as_ref().is_some_and(|st| !st.is_provisioned()),
        "bundle": s.bundle.as_ref().map(|b| json!({
            "name": b.name,
            "version": b.version,
            "channel": b.channel,
        })),
        "profiles": s.selection.profiles,
        "log_seq": s.log_seq,
        // Whether `/install` would take a bundle now. `can_install` is a
        // different question — whether Install on the device's own menus would
        // start, which also needs a bundle selected there — and stays false
        // for an idle installer that has found no bundle of its own.
        "can_upload": s.phase.accepts_upload(),
        "can_install": s.can_install(),
        "can_reboot": s.can_reboot(),
    })
}

/// `GET /disks`: JSON for a script, a page for a browser.
fn disks(ctx: &Ctx, req: &http::Request, w: &mut TcpStream) -> io::Result<()> {
    let state = ctx.hub.snapshot();
    if req.wants_html() {
        let page = pages::disks(&state);
        http::respond(w, 200, HTML, page.as_bytes(), &[])
    } else {
        let body = disks_json(&state).to_string() + "\n";
        http::respond(w, 200, "application/json", body.as_bytes(), &[])
    }
}

/// Every discovered disk with its partitions and filesystems, read live.
///
/// A disk whose layout cannot be read is still listed with what discovery
/// knew, and an `error` saying why the extra details are missing.
fn disks_json(state: &AppState) -> serde_json::Value {
    let env = disk::Env::default();
    let disks: Vec<serde_json::Value> = state
        .devices
        .iter()
        .map(|d| match disk::inspect(d, &env) {
            Ok(info) => json!({
                "path": info.path,
                "kind": info.kind.as_str(),
                "model": info.model.trim(),
                "vendor": info.vendor,
                "size_bytes": info.size_bytes,
                "logical_block_size": info.logical_block_size,
                "removable": info.removable,
                "read_only": info.read_only,
                "erasable": info.kind.boot_rom_capable(),
                "filesystem": info.filesystem,
                "label": info.label,
                "mountpoint": info.mountpoint,
                "partitions": info.partitions.iter().map(|p| json!({
                    "path": p.path,
                    "number": p.number,
                    "start_bytes": p.start_bytes,
                    "size_bytes": p.size_bytes,
                    "filesystem": p.filesystem,
                    "label": p.label,
                    "mountpoint": p.mountpoint,
                })).collect::<Vec<_>>(),
            }),
            Err(e) => json!({
                "path": d.path,
                "kind": d.kind.as_str(),
                "model": d.model.trim(),
                "vendor": null,
                "size_bytes": d.size_bytes,
                "logical_block_size": d.logical_block_size,
                "removable": d.removable,
                "read_only": null,
                "erasable": d.boot_rom_capable(),
                "filesystem": null,
                "label": null,
                "mountpoint": null,
                "partitions": Vec::<serde_json::Value>::new(),
                "error": e,
            }),
        })
        .collect();
    json!({ "disks": disks })
}

/// Longest body accepted by `/erase` (a urlencoded form with two short fields).
const MAX_ERASE_BODY: u64 = 4096;

/// `POST /erase`: erase one whole storage device.
///
/// `disk` names one of the storage devices this installer found, and `confirm`
/// must name the same disk. That repeated name is the explicit confirmation: a
/// request that only names a disk erases nothing. Only devices the boot ROM can
/// boot from (UFS, eMMC, SD) are accepted, never a partition, an arbitrary
/// path, or a removable USB stick. Settings come from the query string or an
/// `application/x-www-form-urlencoded` body.
fn erase(
    ctx: &Ctx,
    req: &http::Request,
    reader: &mut BufReader<TcpStream>,
    w: &mut TcpStream,
) -> io::Result<()> {
    let html = req.wants_html();
    let state = ctx.hub.snapshot();
    let params = match erase_params(req, reader) {
        Ok(params) => params,
        Err((status, msg)) => return erase_refuse(w, html, &state, status, &msg),
    };
    let disk = match unique_param(&params, "disk") {
        Ok(Some(d)) if !d.is_empty() => d.to_string(),
        Ok(_) => {
            return erase_refuse(
                w,
                html,
                &state,
                400,
                "name the disk to erase with disk=<path>",
            )
        }
        Err(e) => return erase_refuse(w, html, &state, 400, &e),
    };
    let confirm = match unique_param(&params, "confirm") {
        Ok(Some(c)) if !c.is_empty() => c.to_string(),
        Ok(_) => {
            return erase_refuse(
                w,
                html,
                &state,
                400,
                &format!("erasing needs an explicit confirmation: send confirm={disk} too"),
            )
        }
        Err(e) => return erase_refuse(w, html, &state, 400, &e),
    };
    if confirm != disk {
        return erase_refuse(
            w,
            html,
            &state,
            400,
            &format!("confirmation '{confirm}' does not match disk '{disk}'; send confirm={disk}"),
        );
    }
    if state.phase.is_busy() {
        return erase_refuse(
            w,
            html,
            &state,
            409,
            &format!("the installer is busy ({})", state.phase.label()),
        );
    }
    if let Err(e) = disk::erasable_device(&state.devices, &disk) {
        return erase_refuse(w, html, &state, 422, &e);
    }
    if let Err(e) = ctx.ctrl.erase_disk(&disk) {
        let status = if e.contains("busy") {
            409
        } else if e.contains("is not a storage device this installer found")
            || e.contains("cannot be erased")
        {
            422
        } else {
            500
        };
        return erase_refuse(w, html, &ctx.hub.snapshot(), status, &e);
    }
    let after = ctx.hub.snapshot();
    let title = if after.dry_run {
        "Dry run"
    } else {
        "Disk erased"
    };
    let text = if after.dry_run {
        format!("Dry run: {disk} was not erased.")
    } else {
        format!("{disk} was erased.")
    };
    if html {
        let page = pages::message(&after, title, &text);
        http::respond(w, 200, HTML, page.as_bytes(), &[])
    } else if after.dry_run {
        plain(w, 200, &format!("dry run: {disk} was not erased\n"))
    } else {
        plain(w, 200, &format!("erased {disk}\n"))
    }
}

/// The settings of an erase request: the query string plus, when present, a
/// urlencoded form body, so the page's form and a curl command share one shape.
fn erase_params(
    req: &http::Request,
    reader: &mut BufReader<TcpStream>,
) -> Result<Vec<(String, String)>, (u16, String)> {
    let mut params = req.query.clone();
    if !req.has_body() {
        return Ok(params);
    }
    let content_type = req
        .header("content-type")
        .unwrap_or("")
        .to_ascii_lowercase();
    let form = content_type.starts_with("application/x-www-form-urlencoded")
        || (content_type.is_empty() && req.content_length().is_some());
    if !form {
        let _ = io::copy(
            &mut http::body(req, reader).take(64 * 1024),
            &mut io::sink(),
        );
        return Err((
            415,
            "send the settings as a query string or an application/x-www-form-urlencoded \
             form"
                .to_string(),
        ));
    }
    if req.content_length().is_some_and(|n| n > MAX_ERASE_BODY) {
        let _ = io::copy(
            &mut http::body(req, reader).take(64 * 1024),
            &mut io::sink(),
        );
        return Err((413, "erase request body too large".to_string()));
    }
    let mut raw = Vec::new();
    http::body(req, reader)
        .take(MAX_ERASE_BODY + 1)
        .read_to_end(&mut raw)
        .map_err(|e| (400, format!("reading the request body: {e}")))?;
    if raw.len() as u64 > MAX_ERASE_BODY {
        return Err((413, "erase request body too large".to_string()));
    }
    params.extend(http::parse_query(&String::from_utf8_lossy(&raw)));
    Ok(params)
}

/// One parameter value, refusing a name given twice with different values so a
/// request cannot mean two things at once.
fn unique_param<'a>(params: &'a [(String, String)], name: &str) -> Result<Option<&'a str>, String> {
    let mut found: Option<&'a str> = None;
    for (key, value) in params {
        if key != name {
            continue;
        }
        let value = value.trim();
        if found.is_some_and(|prev| prev != value) {
            return Err(format!("'{name}' was given twice with different values"));
        }
        found = Some(value);
    }
    Ok(found)
}

fn erase_refuse(
    w: &mut TcpStream,
    html: bool,
    state: &AppState,
    status: u16,
    msg: &str,
) -> io::Result<()> {
    if html {
        let page = pages::message(state, http::reason(status), msg);
        http::respond(w, status, HTML, page.as_bytes(), &[])
    } else {
        plain(w, status, &format!("error: {msg}\n"))
    }
}

/// `POST /reboot`
fn reboot(
    ctx: &Ctx,
    req: &http::Request,
    reader: &mut BufReader<TcpStream>,
    w: &mut TcpStream,
) -> io::Result<()> {
    // A form post carries an (empty) body; read it so closing does not reset
    // the connection under the response.
    let _ = io::copy(
        &mut http::body(req, reader).take(64 * 1024),
        &mut io::sink(),
    );
    let state = ctx.hub.snapshot();
    let html = req.wants_html();
    if !state.can_reboot() {
        let why = if state.dry_run {
            "This was a dry run: there is no installed system to boot into."
        } else {
            "Reboot is offered once an installation has finished."
        };
        return if html {
            let page = pages::message(&state, "Not now", why);
            http::respond(w, 409, HTML, page.as_bytes(), &[])
        } else {
            plain(w, 409, &format!("error: {why}\n"))
        };
    }
    if html {
        let page = pages::message(
            &state,
            "Rebooting",
            "The device is restarting into the installed system. This page will not \
             come back: the installer is gone once it has.",
        );
        http::respond(w, 200, HTML, page.as_bytes(), &[])?;
    } else {
        plain(w, 200, "rebooting\n")?;
    }
    ctx.ctrl.request_reboot();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::model::{StorageDevice, StorageKind};
    use crate::core::Config;

    /// A small bundle for the generic board, as `tar.zst` bytes.
    fn bundle(manifest_last: bool) -> Vec<u8> {
        let files: [(&str, &[u8]); 5] = [
            ("u-boot/generic/u-boot-rockchip.bin", b"uboot"),
            ("u-boot/evb/u-boot-rockchip.bin", b"someone else's"),
            ("profile-packs/Minimal_9_stock_pack.zst", b"minimal"),
            ("profile-packs/Desktop_9_stock_inc_pack.zst", b"desktop"),
            ("profile-packs/home_9_pack.zst", b"home"),
        ];
        let sha = |b: &[u8]| {
            let mut s = crate::core::fetch::Sha256::new();
            s.update(b);
            s.finish_hex()
        };
        let manifest = json!({
            "schema": 1,
            "bundle": { "name": "test", "version": "1" },
            "files": files.iter().map(|(p, b)| json!({
                "path": p, "size": b.len(), "sha256": sha(b),
            })).collect::<Vec<_>>(),
        })
        .to_string();
        let mut members: Vec<(String, Vec<u8>)> = files
            .iter()
            .map(|(p, b)| (format!("b/{p}"), b.to_vec()))
            .collect();
        let m = ("b/manifest.json".to_string(), manifest.into_bytes());
        if manifest_last {
            members.push(m);
        } else {
            members.insert(0, m);
        }
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            for (name, body) in &members {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, name, &body[..]).unwrap();
            }
            builder.finish().unwrap();
        }
        zstd::stream::encode_all(&tar_bytes[..], 1).unwrap()
    }

    /// A dry-run installer with one eMMC, served on a free local port.
    fn server(name: &str) -> (Arc<Controller>, SocketAddr) {
        let cache = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&cache);
        let ctrl = Controller::new(Config {
            automount: false,
            ufs_check: false,
            cache_dir: cache.to_string_lossy().into_owned(),
            ..Config::default()
        });
        ctrl.update_for_test(|s| {
            s.phase = Phase::Ready;
            s.devices = vec![StorageDevice {
                path: "/dev/fake-emmc".into(),
                kind: StorageKind::Emmc,
                model: "fake".into(),
                size_bytes: 32 << 30,
                removable: false,
                logical_block_size: 512,
            }];
        });
        let running = start(
            &ctrl,
            Settings {
                listen: Some("127.0.0.1:0".parse().unwrap()),
                ..Settings::default()
            },
        )
        .unwrap();
        (ctrl, running.addr)
    }

    /// Send one request and read the whole response.
    fn exchange(addr: SocketAddr, head: &str, body: &[u8]) -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(body).unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    /// The body of a chunked response, decoded.
    fn dechunk(response: &str) -> String {
        let body = response.split_once("\r\n\r\n").unwrap().1;
        let mut r = io::BufReader::new(body.as_bytes());
        let req = http::Request {
            headers: vec![("transfer-encoding".into(), "chunked".into())],
            ..http::Request::default()
        };
        let mut out = String::new();
        http::body(&req, &mut r).read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn a_client_uploads_and_follows_the_install() {
        let (ctrl, addr) = server("flipperos-web-raw");
        let body = bundle(true);
        let response = exchange(
            addr,
            &format!(
                "PUT /install?target=/dev/fake-emmc&profiles=none HTTP/1.1\r\n\
                 Host: test\r\nContent-Length: {}\r\n\r\n",
                body.len()
            ),
            &body,
        );
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        let log = dechunk(&response);
        assert!(log.contains("upload: received"), "{log}");
        let last = log.trim_end().lines().last().unwrap();
        assert!(last.starts_with("status: "), "{log}");
        // Whatever the dry run made of the fake disk, the log said it before
        // the status line did.
        assert!(
            log.contains("installation complete") || log.contains("installation failed"),
            "{log}"
        );

        // Only Minimal was asked for, and the manifest came last: what arrived
        // before it and is not needed was pruned.
        let cache = std::path::PathBuf::from(&ctrl.config().cache_dir).join("upload");
        assert!(cache
            .join("profile-packs/Minimal_9_stock_pack.zst")
            .is_file());
        assert!(!cache
            .join("profile-packs/Desktop_9_stock_inc_pack.zst")
            .exists());
        assert!(!cache.join("u-boot/evb").exists());
        assert_eq!(ctrl.snapshot().selection.profiles, Vec::<String>::new());
    }

    #[test]
    fn a_browser_is_sent_to_the_log_page() {
        let (_ctrl, addr) = server("flipperos-web-form");
        let mut form = b"--B\r\nContent-Disposition: form-data; name=\"target\"\r\n\r\n\
            /dev/fake-emmc\r\n--B\r\nContent-Disposition: form-data; name=\"profiles\"\r\n\r\n\
            Desktop\r\n--B\r\nContent-Disposition: form-data; name=\"bundle\"; \
            filename=\"b.tar.zst\"\r\n\r\n"
            .to_vec();
        form.extend_from_slice(&bundle(false));
        form.extend_from_slice(b"\r\n--B--\r\n");
        let response = exchange(
            addr,
            &format!(
                "POST /install HTTP/1.1\r\nHost: test\r\nAccept: text/html\r\n\
                 Content-Type: multipart/form-data; boundary=B\r\nContent-Length: {}\r\n\r\n",
                form.len()
            ),
            &form,
        );
        assert!(response.starts_with("HTTP/1.1 303 "), "{response}");
        assert!(response.contains("\r\nLocation: /log?since="), "{response}");
    }

    #[test]
    fn a_refused_request_says_why() {
        let (_ctrl, addr) = server("flipperos-web-refused");
        // An unknown profile is only found once the manifest is in.
        let body = bundle(false);
        let response = exchange(
            addr,
            &format!(
                "PUT /install?target=/dev/fake-emmc&profiles=Gaming HTTP/1.1\r\n\
                 Content-Length: {}\r\n\r\n",
                body.len()
            ),
            &body,
        );
        assert!(response.starts_with("HTTP/1.1 422 "), "{response}");
        assert!(response.contains("error: this bundle has no profile 'Gaming'"));

        // A browser gets the form back, with the reason on it.
        let response = exchange(
            addr,
            "PUT /install?target=/dev/nope HTTP/1.1\r\nAccept: text/html\r\n\
             Expect: 100-continue\r\nContent-Length: 10\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 422 "), "{response}");
        assert!(response.contains("/dev/nope is not an installable device"));
        assert!(response.contains("<form"));

        let response = exchange(addr, "GET /nowhere HTTP/1.1\r\n\r\n", b"");
        assert!(response.starts_with("HTTP/1.1 404 "), "{response}");
        let response = exchange(addr, "GET /install HTTP/1.1\r\n\r\n", b"");
        assert!(response.starts_with("HTTP/1.1 405 "), "{response}");
        assert!(response.contains("\r\nAllow: POST, PUT\r\n"));
    }

    #[test]
    fn answers_pages_from_other_origins() {
        let (ctrl, addr) = server("flipperos-web-cors");

        // A localhost page's preflight for an upload is let through.
        let response = exchange(
            addr,
            "OPTIONS /install HTTP/1.1\r\nHost: 192.168.241.1\r\n\
             Origin: http://localhost:8765\r\nAccess-Control-Request-Method: PUT\r\n\
             Access-Control-Request-Headers: content-type\r\n\
             Access-Control-Request-Private-Network: true\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 204 "), "{response}");
        for h in [
            "Access-Control-Allow-Origin: http://localhost:8765",
            "Access-Control-Allow-Methods: POST, PUT",
            "Access-Control-Allow-Headers: Content-Type",
            "Access-Control-Allow-Private-Network: true",
            "Vary: Origin",
        ] {
            assert!(
                response.contains(&format!("\r\n{h}\r\n")),
                "{h}\n{response}"
            );
        }
        assert!(!response.contains("Content-Length"), "{response}");

        // Its reads, and the errors it gets, name it too.
        let response = exchange(
            addr,
            "GET /status HTTP/1.1\r\nOrigin: http://localhost:8765\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        assert!(response.contains("\r\nAccess-Control-Allow-Origin: http://localhost:8765\r\n"));
        let response = exchange(
            addr,
            "PUT /install?target=/dev/nope HTTP/1.1\r\nOrigin: http://localhost:8765\r\n\
             Content-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
        assert!(response.contains("\r\nAccess-Control-Allow-Origin: http://localhost:8765\r\n"));

        // Any other site is refused, and nothing it sends is acted on.
        let response = exchange(
            addr,
            "OPTIONS /install HTTP/1.1\r\nOrigin: https://evil.example\r\n\
             Access-Control-Request-Method: PUT\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 403 "), "{response}");
        assert!(!response.contains("Access-Control-Allow-Origin"));
        let body = bundle(true);
        let response = exchange(
            addr,
            &format!(
                "PUT /install?target=/dev/fake-emmc&profiles=none HTTP/1.1\r\n\
                 Origin: https://evil.example\r\nContent-Length: {}\r\n\r\n",
                body.len()
            ),
            &body,
        );
        assert!(response.starts_with("HTTP/1.1 403 "), "{response}");
        assert_eq!(ctrl.snapshot().phase, Phase::Ready);
        let response = exchange(
            addr,
            "GET /status HTTP/1.1\r\nOrigin: https://evil.example\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        assert!(!response.contains("Access-Control-Allow-Origin"));

        // The installer's own form still posts, from its own origin.
        let response = exchange(
            addr,
            "PUT /install?target=/dev/nope HTTP/1.1\r\nHost: 192.168.241.1\r\n\
             Origin: http://192.168.241.1\r\nContent-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
        assert!(!response.contains("Access-Control-Allow-Origin"));

        // A site rebound to the installer's address sends its own name as the
        // host, and does not pass for the installer's page.
        let response = exchange(
            addr,
            "PUT /install?target=/dev/nope HTTP/1.1\r\nHost: rebound.example\r\n\
             Origin: http://rebound.example\r\nContent-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 403 "), "{response}");

        // Each refused origin is logged once, however often it tries.
        let response = exchange(
            addr,
            "POST /reboot HTTP/1.1\r\nOrigin: https://evil.example\r\n\
             Content-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 403 "), "{response}");
        let log = ctrl.snapshot().log;
        let refusals = |origin: &str| {
            log.iter()
                .filter(|l| l.starts_with("web: refused ") && l.ends_with(origin))
                .count()
        };
        assert_eq!(refusals("from https://evil.example"), 1, "{log:#?}");
        assert_eq!(refusals("from http://rebound.example"), 1, "{log:#?}");

        // A plain client with no Origin sees what it always did.
        let response = exchange(addr, "OPTIONS /install HTTP/1.1\r\n\r\n", b"");
        assert!(response.starts_with("HTTP/1.1 204 "), "{response}");
        assert!(response.contains("\r\nAllow: POST, PUT\r\n"));
        assert!(!response.contains("Access-Control"));
    }

    #[test]
    fn reports_the_state_as_json() {
        let mut s = AppState {
            phase: Phase::Failed("disk on fire".into()),
            log_seq: 42,
            ..AppState::default()
        };
        let v = status(&s);
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(v["revision"].as_str(), version::revision());
        assert_eq!(v["phase"], "failed");
        assert_eq!(v["error"], "disk on fire");
        assert_eq!(v["log_seq"], 42);
        assert_eq!(v["can_reboot"], false);
        assert_eq!(status_line(&s), "status: failed: disk on fire\n");
        s.phase = Phase::Done;
        assert_eq!(status_line(&s), "status: done\n");
    }

    #[test]
    fn says_when_the_ufs_device_needs_reprovisioning() {
        use crate::core::provision;

        // Nothing known about it yet: an upload finds out for itself.
        let mut s = AppState::default();
        assert_eq!(status(&s)["ufs_needs_reprovision"], false);

        s.ufs = Some(provision::Status::foresee_for_test("/dev/sda", true));
        assert_eq!(status(&s)["ufs_needs_reprovision"], false);
        s.ufs = Some(provision::Status::foresee_for_test("/dev/sda", false));
        assert_eq!(status(&s)["ufs_needs_reprovision"], true);

        // A factory-blank device, with no block node to be the selected target.
        let mut blank = provision::Status::foresee_for_test("/dev/sda", false);
        blank.target = provision::Target::blank_for_test();
        s.ufs = Some(blank);
        assert!(s.selection.target_device.is_none());
        assert_eq!(status(&s)["ufs_needs_reprovision"], true);
    }

    #[test]
    fn says_when_an_upload_would_be_taken() {
        for (phase, upload) in [
            (Phase::Discovering, false),
            (Phase::Searching, true),
            (Phase::Ready, true),
            (Phase::Erasing, false),
            (Phase::Receiving, false),
            (Phase::Installing, false),
            (Phase::Done, true),
            (Phase::Failed("x".into()), true),
        ] {
            let s = AppState {
                phase,
                ..AppState::default()
            };
            let v = status(&s);
            assert_eq!(v["can_upload"], upload, "{}", v["phase"]);
            // Nothing selected on the device, so its menus could not install.
            assert_eq!(v["can_install"], false);
        }
    }

    /// A dry-run installer with one fake eMMC and one fake USB stick, served on
    /// a free local port, whose disk eraser records the disks it is asked to
    /// wipe instead of touching a device.
    fn disk_server(
        name: &str,
    ) -> (
        Arc<Controller>,
        SocketAddr,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let cache = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&cache);
        let wiped = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&wiped);
        let ctrl = Controller::with_disk_wiper(
            Config {
                automount: false,
                ufs_check: false,
                cache_dir: cache.to_string_lossy().into_owned(),
                ..Config::default()
            },
            move |_, _, d| {
                seen.lock().unwrap().push(d.path.clone());
                Ok(())
            },
        );
        ctrl.update_for_test(|s| {
            s.phase = Phase::Ready;
            s.devices = vec![
                StorageDevice {
                    path: "/dev/fake-emmc".into(),
                    kind: StorageKind::Emmc,
                    model: "fake".into(),
                    size_bytes: 32 << 30,
                    removable: false,
                    logical_block_size: 512,
                },
                StorageDevice {
                    path: "/dev/fake-usb".into(),
                    kind: StorageKind::Usb,
                    model: "stick".into(),
                    size_bytes: 8 << 30,
                    removable: true,
                    logical_block_size: 512,
                },
            ];
        });
        let running = start(
            &ctrl,
            Settings {
                listen: Some("127.0.0.1:0".parse().unwrap()),
                ..Settings::default()
            },
        )
        .unwrap();
        (ctrl, running.addr, wiped)
    }

    #[test]
    fn reports_disks_as_json_and_html() {
        let (_ctrl, addr, _wiped) = disk_server("flipperos-web-disks");
        let response = exchange(addr, "GET /disks HTTP/1.1\r\nHost: test\r\n\r\n", b"");
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        let body = response.split_once("\r\n\r\n").unwrap().1;
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        let disks = v["disks"].as_array().unwrap();
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0]["path"], "/dev/fake-emmc");
        assert_eq!(disks[0]["kind"], "eMMC");
        assert_eq!(disks[0]["erasable"], true);
        assert_eq!(disks[1]["path"], "/dev/fake-usb");
        assert_eq!(disks[1]["erasable"], false);
        // The host's sysfs does not know the fake devices, and the JSON says so
        // instead of pretending they have no partitions.
        assert!(disks[0]["error"].as_str().unwrap().contains("sysfs"), "{v}");

        let response = exchange(
            addr,
            "GET /disks HTTP/1.1\r\nHost: test\r\nAccept: text/html\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.contains("<h1>Disks</h1>"));
        assert!(response.contains("/dev/fake-emmc"));
        assert!(response.contains("action=\"/erase\""));
        assert!(response.contains("name=\"confirm\""));
        assert!(response.contains("/dev/fake-usb"));
        // The USB stick is not erasable, so only the eMMC gets an erase form.
        assert_eq!(
            response.matches("action=\"/erase\"").count(),
            1,
            "{response}"
        );
    }

    #[test]
    fn erasing_needs_the_disk_to_be_named_as_confirmation() {
        let (ctrl, addr, wiped) = disk_server("flipperos-web-erase-confirm");
        // No confirmation at all.
        let response = exchange(
            addr,
            "POST /erase?disk=/dev/fake-emmc HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
        assert!(response.contains("explicit confirmation"), "{response}");
        // Confirmation for another disk.
        let response = exchange(
            addr,
            "POST /erase?disk=/dev/fake-emmc&confirm=/dev/fake-usb HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
        assert!(response.contains("does not match disk"), "{response}");
        // No disk named.
        let response = exchange(
            addr,
            "POST /erase?confirm=/dev/fake-emmc HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
        // Two different disks in one request.
        let response = exchange(
            addr,
            "POST /erase?disk=/dev/fake-emmc&confirm=/dev/fake-emmc&disk=/dev/fake-usb HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
        assert!(response.contains("given twice"), "{response}");
        assert!(
            wiped.lock().unwrap().is_empty(),
            "no request got as far as erasing"
        );
        assert_eq!(ctrl.snapshot().phase, Phase::Ready);
    }

    #[test]
    fn erase_refuses_anything_but_a_discovered_boot_capable_disk() {
        let (ctrl, addr, wiped) = disk_server("flipperos-web-erase-refuse");
        // A path discovery never found, even with matching confirmation.
        let response = exchange(
            addr,
            "POST /erase?disk=/dev/sda&confirm=/dev/sda HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 422 "), "{response}");
        assert!(
            response.contains("not a storage device this installer found"),
            "{response}"
        );
        // A discovered USB stick is not a target this tool erases.
        let response = exchange(
            addr,
            "POST /erase?disk=/dev/fake-usb&confirm=/dev/fake-usb HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 422 "), "{response}");
        assert!(response.contains("cannot be erased"), "{response}");
        // A busy installer takes no erase.
        ctrl.update_for_test(|s| s.phase = Phase::Installing);
        let response = exchange(
            addr,
            "POST /erase?disk=/dev/fake-emmc&confirm=/dev/fake-emmc HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 409 "), "{response}");
        assert!(wiped.lock().unwrap().is_empty());
    }

    #[test]
    fn a_confirmed_erase_runs_on_the_named_disk_only() {
        let (ctrl, addr, wiped) = disk_server("flipperos-web-erase-ok");
        // Query string, plain client.
        let response = exchange(
            addr,
            "POST /erase?disk=/dev/fake-emmc&confirm=/dev/fake-emmc HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(
            response.ends_with("dry run: /dev/fake-emmc was not erased\n"),
            "{response}"
        );
        assert_eq!(*wiped.lock().unwrap(), ["/dev/fake-emmc"]);
        assert_eq!(ctrl.snapshot().phase, Phase::Ready);
        assert!(ctrl
            .snapshot()
            .log
            .iter()
            .any(|l| l == "dry run: /dev/fake-emmc was not erased"));

        // A browser's urlencoded form post.
        let body = "disk=%2Fdev%2Ffake-emmc&confirm=%2Fdev%2Ffake-emmc";
        let response = exchange(
            addr,
            &format!(
                "POST /erase HTTP/1.1\r\nHost: test\r\nAccept: text/html\r\n\
                 Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n",
                body.len()
            ),
            body.as_bytes(),
        );
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(
            response.contains("Dry run: /dev/fake-emmc was not erased."),
            "{response}"
        );
        assert_eq!(wiped.lock().unwrap().len(), 2);

        // The wrong method is refused with the allowed one named.
        let response = exchange(addr, "GET /erase HTTP/1.1\r\n\r\n", b"");
        assert!(response.starts_with("HTTP/1.1 405 "), "{response}");
        assert!(response.contains("\r\nAllow: POST\r\n"), "{response}");
        let response = exchange(
            addr,
            "POST /disks HTTP/1.1\r\nContent-Length: 0\r\n\r\n",
            b"",
        );
        assert!(response.starts_with("HTTP/1.1 405 "), "{response}");
    }
}
