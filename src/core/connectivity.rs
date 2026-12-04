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

use crate::core::removable;

/// One Ethernet interface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Link {
    pub name: String,
    /// Whether a cable is plugged in and the link negotiated.
    pub carrier: bool,
    /// Its IPv4 address, once DHCP has given it one.
    pub addr: Option<Ipv4Addr>,
}

/// What the installer can see of its ways to an update source.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Connectivity {
    /// Ethernet interfaces, the USB link to a host excluded.
    pub links: Vec<Link>,
    /// Whether one of [`Self::links`] carries a default route.
    pub default_route: bool,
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
    /// address, and a route out.
    pub fn online(&self) -> bool {
        self.default_route && self.links.iter().any(|l| l.carrier && l.addr.is_some())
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
            name,
        })
        .collect();
    let names: Vec<String> = links.iter().map(|l| l.name.clone()).collect();
    Connectivity {
        default_route: has_default_route(
            &fs::read_to_string("/proc/net/route").unwrap_or_default(),
            &names,
        ),
        links,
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
        };
        let mut c = Connectivity {
            links: vec![link(true, Some(Ipv4Addr::new(192, 168, 1, 23)))],
            default_route: true,
            ..Connectivity::default()
        };
        assert!(c.online());
        c.default_route = false;
        assert!(!c.online(), "no route out");
        c.default_route = true;
        c.links = vec![link(true, None)];
        assert!(!c.online(), "cable in, no lease yet");
        c.links = vec![link(false, Some(Ipv4Addr::new(192, 168, 1, 23)))];
        assert!(!c.online(), "cable pulled, address left behind");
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
