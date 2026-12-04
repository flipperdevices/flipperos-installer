// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Flipper FZCO

//! Whether the installer can reach an update source yet: an Ethernet link with
//! an address and a route out, a clock HTTPS can trust, or a removable drive.
//!
//! The installer does not bring the network up itself. The initramfs runs a
//! DHCP client on every Ethernet interface in the background, and steps the
//! clock from NTP once a lease arrives — until then every certificate looks
//! not yet valid. Both take a while after boot, and a cable may be plugged in
//! long after that, so [`crate::core::Controller::watch`] polls this once a
//! second and fetches the update index as soon as it can work.
//!
//! Everything here reads sysfs and procfs only, so a poll is cheap.

use std::fs;
use std::net::Ipv4Addr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::core::model::{AppState, LoadState};
use crate::core::removable;

/// One Ethernet interface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Link {
    pub name: String,
    /// Whether a cable is plugged in and the link negotiated.
    pub carrier: bool,
    /// Its IPv4 address, once DHCP has given it one.
    pub addr: Option<Ipv4Addr>,
    /// No carrier yet, but too soon to say there is no cable: a link takes a
    /// few seconds to negotiate once brought up. Set by the watcher, which
    /// knows how long it has been.
    pub connecting: bool,
}

/// How long a link may go without a carrier before that means no cable.
pub const NEGOTIATION_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// What the installer can see of its ways to an update source.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Connectivity {
    /// Whether this has been looked at yet, or is the empty default.
    pub checked: bool,
    /// Ethernet interfaces, the USB link to a host excluded.
    pub links: Vec<Link>,
    /// Whether one of [`Self::links`] carries a default route.
    pub default_route: bool,
    /// Whether a name server is configured. The DHCP client writes it after
    /// the address and the route, and a lookup started before then gets
    /// nowhere — on musl only after a 5 s timeout.
    pub resolver: bool,
    /// Whether the clock is late enough for certificates to check out.
    pub clock_ok: bool,
    /// Removable SD and USB disks present, by device node.
    pub media: Vec<String>,
    /// While the update index cannot be read with the network up: how many
    /// seconds until the next attempt.
    pub retry_in: Option<u64>,
    /// Where the install page is served over USB, once that link is up.
    pub usb_url: Option<String>,
}

impl Connectivity {
    /// Whether a fetch from the internet could get anywhere: a link with an
    /// address, a route out, and a name server to look the server up with.
    pub fn online(&self) -> bool {
        self.default_route
            && self.resolver
            && self.links.iter().any(|l| l.carrier && l.addr.is_some())
    }

    /// Whether the way out differs from `other`'s in anything a fetch depends
    /// on: a link's carrier or address, the route, the name server. Each such
    /// change is worth a fresh attempt, whatever the backoff says.
    pub fn network_differs(&self, other: &Connectivity) -> bool {
        self.default_route != other.default_route
            || self.resolver != other.resolver
            || self.links.len() != other.links.len()
            || self
                .links
                .iter()
                .zip(&other.links)
                .any(|(a, b)| a.name != b.name || a.carrier != b.carrier || a.addr != b.addr)
    }
}

/// Whether `resolv_conf` names a name server.
pub fn has_resolver(resolv_conf: &str) -> bool {
    resolv_conf
        .lines()
        .any(|l| l.split_whitespace().next() == Some("nameserver"))
}

/// The status window's text, built here once so the frontends say the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceStatus {
    pub title: String,
    /// How far the network has got, e.g. `eth0: waiting for an address`.
    pub network: String,
    /// What is plugged in, e.g. `sda: no update bundles found`.
    pub media: String,
    /// What to do about it, one paragraph per entry.
    pub help: Vec<String>,
}

/// What the status window says about `s`.
pub fn source_status(s: &AppState) -> SourceStatus {
    // One line each on the device's panel, which shows six at a time: the
    // drive's two layouts as a list, the USB page after them.
    let mut help = vec!["Plug in Ethernet, or a USB drive or SD card with:\n\
         - an update bundle (*.tar.zst) in its top folder, or\n\
         - flipper-one/<channel>/<build>/ with manifest.json"
        .to_string()];
    if let Some(url) = &s.connectivity.usb_url {
        help.push(format!("Or upload one over USB-C: {url}"));
    }
    if let LoadState::Failed(e) = &s.catalog.channels.state {
        if s.connectivity.online() {
            help.push(format!("The update server said: {e}"));
        }
    }
    SourceStatus {
        title: "Waiting for an update".to_string(),
        network: network_status(s),
        media: media_status(s),
        help,
    }
}

fn network_status(s: &AppState) -> String {
    let c = &s.connectivity;
    if !c.checked {
        return "checking the network\u{2026}".to_string();
    }
    // The link that has got furthest speaks for all of them.
    let best = c
        .links
        .iter()
        .max_by_key(|l| (l.carrier && l.addr.is_some(), l.carrier, l.connecting));
    let Some(link) = best else {
        return "no Ethernet port".to_string();
    };
    let name = &link.name;
    match link.addr {
        _ if !link.carrier && link.connecting => format!("{name}: connecting\u{2026}"),
        _ if !link.carrier => "no cable plugged in".to_string(),
        None => format!("{name}: waiting for an address"),
        Some(addr) if !c.default_route => format!("{name} {addr}: no route out"),
        Some(addr) if !c.resolver => format!("{name} {addr}: no name server"),
        Some(addr) if !c.clock_ok => format!("{name} {addr}: setting the clock"),
        Some(addr) => match (&s.catalog.channels.state, c.retry_in) {
            (LoadState::Loaded, _) => format!("{name} {addr}: connected"),
            (LoadState::Failed(_), Some(secs)) => {
                format!("update server unreachable, retrying in {secs} s")
            }
            (LoadState::Failed(_), None) => "update server unreachable".to_string(),
            _ => "reading the update index\u{2026}".to_string(),
        },
    }
}

fn media_status(s: &AppState) -> String {
    let c = &s.connectivity;
    if c.media.is_empty() {
        return "no USB drive or SD card".to_string();
    }
    let names: Vec<&str> = c
        .media
        .iter()
        .map(|d| d.trim_start_matches("/dev/"))
        .collect();
    let names = names.join(", ");
    let found = s.catalog.local.items.len();
    match &s.catalog.local.state {
        _ if found > 0 => format!("{names}: {found} bundle(s)"),
        LoadState::Idle | LoadState::Loading => format!("{names}: looking for bundles\u{2026}"),
        _ => format!("{names}: no update bundles found"),
    }
}

/// Look at the links, the routes, the clock and the removable media now.
/// `excluded` names interfaces that are not a way out, such as the USB link.
pub fn poll(excluded: &[String]) -> Connectivity {
    let addrs = ipv4_addrs();
    let links: Vec<Link> = ethernet_links()
        .into_iter()
        .filter(|name| !excluded.contains(name))
        .map(|name| Link {
            carrier: carrier(&name),
            addr: addrs.iter().find(|(n, _)| n == &name).map(|(_, a)| *a),
            connecting: false,
            name,
        })
        .collect();
    let names: Vec<String> = links.iter().map(|l| l.name.clone()).collect();
    Connectivity {
        checked: true,
        default_route: has_default_route(
            &fs::read_to_string("/proc/net/route").unwrap_or_default(),
            &names,
        ),
        links,
        resolver: has_resolver(&fs::read_to_string("/etc/resolv.conf").unwrap_or_default()),
        clock_ok: clock_ok_at(SystemTime::now()),
        media: removable::present(),
        retry_in: None,
        usb_url: None,
    }
}

/// When the source the installer was built from is dated; see `build.rs`.
const BUILD_EPOCH: &str = env!("FLIPPEROS_INSTALLER_EPOCH");

/// Whether `now` is no earlier than the installer's own source. A board whose
/// clock has not been set yet starts near 1970, which no certificate accepts.
pub fn clock_ok_at(now: SystemTime) -> bool {
    let epoch = BUILD_EPOCH.parse().unwrap_or(0);
    now >= UNIX_EPOCH + Duration::from_secs(epoch)
}

/// Every Ethernet interface (`ARPHRD_ETHER`), loopback and the like left out:
/// the same rule the initramfs uses to decide where to run DHCP.
fn ethernet_links() -> Vec<String> {
    let Ok(dir) = fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut out: Vec<String> = dir
        .flatten()
        .filter(|e| fs::read_to_string(e.path().join("type")).is_ok_and(|t| t.trim() == "1"))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name != "lo")
        .collect();
    out.sort();
    out
}

/// Whether `name` has a carrier. Reading `carrier` fails on an interface that
/// is down, which means no.
fn carrier(name: &str) -> bool {
    fs::read_to_string(format!("/sys/class/net/{name}/carrier")).is_ok_and(|c| c.trim() == "1")
}

/// Whether `/proc/net/route` holds a default route through one of `links`.
pub fn has_default_route(route_table: &str, links: &[String]) -> bool {
    route_table.lines().skip(1).any(|line| {
        let mut fields = line.split_whitespace();
        let (Some(iface), Some(dest)) = (fields.next(), fields.next()) else {
            return false;
        };
        dest == "00000000" && links.iter().any(|l| l == iface)
    })
}

/// `(interface, address)` for every IPv4 address configured.
fn ipv4_addrs() -> Vec<(String, Ipv4Addr)> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list we own until freeifaddrs,
    // and every node it links is valid until then.
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return out;
        }
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_addr.is_null()
                && i32::from((*ifa.ifa_addr).sa_family) == libc::AF_INET
                && !ifa.ifa_name.is_null()
            {
                let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                let addr = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                let name = std::ffi::CStr::from_ptr(ifa.ifa_name)
                    .to_string_lossy()
                    .into_owned();
                out.push((name, addr));
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTES: &str = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t0101A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t0001A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
usb0\t00F1A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
";

    #[test]
    fn a_default_route_counts_only_through_a_watched_link() {
        let eth0 = ["eth0".to_string()];
        assert!(has_default_route(ROUTES, &eth0));
        // The USB link to a host has a route of its own, never a default one,
        // and is not a way out even if it had.
        assert!(!has_default_route(ROUTES, &["usb0".to_string()]));
        // A lease not yet in: only the subnet route, or nothing at all.
        let subnet_only: String = ROUTES
            .lines()
            .filter(|l| !l.contains("\t00000000\t0101"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!has_default_route(&subnet_only, &eth0));
        assert!(!has_default_route("", &eth0));
    }

    #[test]
    fn online_needs_an_address_and_a_way_out() {
        let link = |carrier, addr: Option<Ipv4Addr>| Link {
            name: "eth0".into(),
            carrier,
            addr,
            connecting: false,
        };
        let mut c = Connectivity {
            links: vec![link(true, Some(Ipv4Addr::new(192, 168, 1, 23)))],
            default_route: true,
            resolver: true,
            ..Connectivity::default()
        };
        assert!(c.online());
        c.default_route = false;
        assert!(!c.online(), "no route out");
        c.default_route = true;
        c.resolver = false;
        assert!(!c.online(), "no name server to look the server up with");
        c.resolver = true;
        c.links = vec![link(true, None)];
        assert!(!c.online(), "cable in, no lease yet");
        c.links = vec![link(false, Some(Ipv4Addr::new(192, 168, 1, 23)))];
        assert!(!c.online(), "cable pulled, address left behind");
    }

    #[test]
    fn a_name_server_is_a_nameserver_line() {
        assert!(has_resolver(
            "# udhcpc\nsearch lan\nnameserver 192.168.1.1\n"
        ));
        assert!(has_resolver("nameserver\t127.0.0.53"));
        assert!(!has_resolver(""));
        assert!(!has_resolver("search lan\n# nameserver 1.1.1.1\n"));
    }

    #[test]
    fn only_what_a_fetch_needs_counts_as_a_network_change() {
        let base = Connectivity {
            checked: true,
            links: vec![Link {
                name: "eth0".into(),
                carrier: true,
                addr: None,
                connecting: false,
            }],
            ..Connectivity::default()
        };
        let mut c = base.clone();
        // The clock, the media, the retry countdown: not the way out.
        c.clock_ok = true;
        c.media = vec!["/dev/sda".into()];
        c.retry_in = Some(3);
        assert!(!c.network_differs(&base));
        // An address, a route, a name server, a carrier: each is.
        for change in [
            |c: &mut Connectivity| c.links[0].addr = Some(Ipv4Addr::new(10, 0, 0, 7)),
            |c: &mut Connectivity| c.default_route = true,
            |c: &mut Connectivity| c.resolver = true,
            |c: &mut Connectivity| c.links[0].carrier = false,
        ] {
            let mut c = base.clone();
            change(&mut c);
            assert!(c.network_differs(&base), "{c:?}");
        }
    }

    fn local_bundle() -> crate::core::model::BundleRef {
        crate::core::model::BundleRef {
            id: "/run/flipperos-media/sda1/x.tar.zst".into(),
            channel: "local".into(),
            dir: "x".into(),
            location: crate::core::model::BundleLocation::Dir {
                root: "/run/flipperos-media/sda1/".into(),
            },
            source: crate::core::model::Source::Removable {
                device: "/dev/sda1".into(),
                mountpoint: "/run/flipperos-media/sda1".into(),
            },
            archive: Some("/run/flipperos-media/sda1/x.tar.zst".into()),
        }
    }

    #[test]
    fn the_window_waits_for_a_source_and_no_longer() {
        use crate::core::model::Phase;
        // It is the first thing on screen, before anything has been looked at.
        let mut s = AppState::default();
        assert_eq!(s.phase, Phase::Discovering);
        assert!(s.awaiting_source());
        // It stays up through the search, and once that ends with nothing.
        s.phase = Phase::Searching;
        assert!(s.awaiting_source());
        s.phase = Phase::Ready;
        assert!(s.awaiting_source());
        // A drive with a bundle on it is a source: the window goes, but only
        // once the search that found it is over, so the menus never come up
        // with a bundle still being resolved.
        std::sync::Arc::make_mut(&mut s.catalog)
            .local
            .items
            .push(local_bundle());
        s.phase = Phase::Searching;
        assert!(s.awaiting_source());
        s.phase = Phase::Ready;
        assert!(!s.awaiting_source());
        std::sync::Arc::make_mut(&mut s.catalog).local.items.clear();
        // An upload or an install takes the screen over.
        s.phase = Phase::Receiving;
        assert!(!s.awaiting_source());
        s.phase = Phase::Ready;
        // Skipping it closes it for good.
        s.source_gate_dismissed = true;
        assert!(!s.awaiting_source());
    }

    #[test]
    fn the_window_says_how_far_the_network_has_got() {
        let mut s = AppState::default();
        let net = |s: &AppState| source_status(s).network;
        // Not looked at yet: no claims about ports or cables.
        assert_eq!(net(&s), "checking the network\u{2026}");
        s.connectivity.checked = true;
        assert_eq!(net(&s), "no Ethernet port");
        let mut c = Connectivity {
            checked: true,
            links: vec![
                Link {
                    name: "eth0".into(),
                    carrier: false,
                    addr: None,
                    connecting: false,
                },
                Link {
                    name: "eth1".into(),
                    carrier: false,
                    addr: None,
                    connecting: true,
                },
            ],
            ..Connectivity::default()
        };
        // A link brought up moments ago may still be negotiating.
        s.connectivity = c.clone();
        assert_eq!(net(&s), "eth1: connecting\u{2026}");
        c.links[1].connecting = false;
        s.connectivity = c.clone();
        assert_eq!(net(&s), "no cable plugged in");
        c.links[1].carrier = true;
        s.connectivity = c.clone();
        assert_eq!(net(&s), "eth1: waiting for an address");
        c.links[1].addr = Some(Ipv4Addr::new(10, 0, 0, 7));
        s.connectivity = c.clone();
        assert_eq!(net(&s), "eth1 10.0.0.7: no route out");
        c.default_route = true;
        s.connectivity = c.clone();
        assert_eq!(net(&s), "eth1 10.0.0.7: no name server");
        c.resolver = true;
        s.connectivity = c.clone();
        assert_eq!(net(&s), "eth1 10.0.0.7: setting the clock");
        c.clock_ok = true;
        s.connectivity = c.clone();
        assert_eq!(net(&s), "reading the update index\u{2026}");
        std::sync::Arc::make_mut(&mut s.catalog).channels.state =
            LoadState::Failed("timed out".into());
        c.retry_in = Some(20);
        s.connectivity = c.clone();
        let status = source_status(&s);
        assert_eq!(
            status.network,
            "update server unreachable, retrying in 20 s"
        );
        assert!(status.help.iter().any(|p| p.contains("timed out")));
        std::sync::Arc::make_mut(&mut s.catalog).channels.state = LoadState::Loaded;
        assert_eq!(net(&s), "eth1 10.0.0.7: connected");
    }

    #[test]
    fn the_window_says_what_is_on_the_drive_and_where_bundles_go() {
        let mut s = AppState::default();
        let status = source_status(&s);
        assert_eq!(status.media, "no USB drive or SD card");
        assert!(status.help[0].contains("*.tar.zst"), "{:?}", status.help);
        assert!(status.help[0].contains("flipper-one/<channel>/<build>/"));
        assert!(status.help[0].contains("manifest.json"));
        // The USB page is only offered once that link is up.
        assert_eq!(status.help.len(), 1);
        s.connectivity.usb_url = Some("http://192.168.241.1/".into());
        assert!(source_status(&s).help[1].contains("http://192.168.241.1/"));

        s.connectivity.media = vec!["/dev/sda".into()];
        std::sync::Arc::make_mut(&mut s.catalog).local.state = LoadState::Loaded;
        assert_eq!(source_status(&s).media, "sda: no update bundles found");
        std::sync::Arc::make_mut(&mut s.catalog)
            .local
            .items
            .push(local_bundle());
        assert_eq!(source_status(&s).media, "sda: 1 bundle(s)");
    }

    #[test]
    fn a_clock_from_before_the_build_is_wrong() {
        assert!(!clock_ok_at(UNIX_EPOCH));
        assert!(!clock_ok_at(
            UNIX_EPOCH + Duration::from_secs(1_700_000_000)
        ));
        assert!(clock_ok_at(SystemTime::now()));
    }
}
