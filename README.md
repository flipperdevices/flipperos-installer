# flipperos-installer

A small installer for Rockchip **RK3576** boards (the **Flipper One** and other
RK3576 boards used for testing), designed to run from a Linux **initramfs** for
on-device installs.

It can:

- **Discover the running board** from the device tree (`/proc/device-tree`).
- **Enumerate local storage** the RK3576 boot ROM can boot from (UFS, eMMC, SD)
  via sysfs.
- **Inspect and erase storage**: show each discovered disk's model, size,
  partitions and filesystems, and erase an SD card, eMMC or UFS device after an
  explicit confirmation (see [Disk tools](#disk-tools)).
- **Check a UFS target's logical units** against the Flipper provisioning scheme
  and offer to **reprovision** it — writing the Configuration Descriptor over the
  kernel's UFS BSG endpoint.
- **Browse update bundles** published per channel (`release`,
  `release-candidate`, `nightly`, and `dev` builds of per-developer topic
  branches), and verify each artifact against the SHA-256 digests in the bundle's
  manifest.
- **Query the image server** for available U-Boot images and exported profile
  snapshots for the board (the *custom development build* flow).
- **Mount removable storage** (SD / USB) read-only and search it for update
  bundles, offline U-Boot images and profile snapshots.
- Present a **TUI** (Cursive + Crossterm) for serial-console operation.
- Present a **GUI** (Slint's software renderer, straight onto DRM/KMS) on the
  Flipper One 256×144 screen, driven by the on-device buttons (read from evdev).
- Present a **web page and an HTTP API** over a USB network link on the Type-C
  port, taking an uploaded update bundle — no Ethernet needed (see
  [Installing over USB](#installing-over-usb)).
- **Run the installation**: `blkdiscard`, write a fresh GPT, `mkfs.btrfs` with a
  subvolume skeleton, `btrfs receive` the selected profile snapshots, and
  install a kernel for each.

## Architecture

All three frontends are thin views over a single shared installer state:

```
                    ┌──────────────────────────┐            ┌────────────────────┐
                    │ TUI                      │  actions   │                    │
 serial console ───>│ cursive / crossterm      ├───────────>│                    │
                    │                          │<───────────┤                    │
                    └──────────────────────────┘ snapshots  │                    │
                    ┌──────────────────────────┐            │ Controller         │
                    │ GUI                      │  actions   │                    │
 on-device ────────>│ slint / drm-kms          ├───────────>│ owns AppState —    │
 buttons            │                          │<───────────┤ the single source  │
                    └──────────────────────────┘ snapshots  │ of truth           │
                    ┌──────────────────────────┐            │                    │
 browser or ───────>│ Web                      │  actions   │                    │
 script, over       │ HTTP server: install     ├───────────>│                    │
 USB (NCM)          │ page and API             │<───────────┤                    │
                    └──────────────────────────┘ snapshots  └────────────────────┘
```

Whatever one frontend does shows on the others: an install started from a
browser appears on the device's screen and the serial console, and one started
there can be followed from the browser.

The TUI and GUI render the *same* menu tree, built once in
[`core::menu`](src/core/menu.rs); only the current position in that tree is
per-frontend, so the two can sit on different screens while sharing every
selection. The web frontend has no menus: one `/install` request carries the
target, the profiles and the update bundle together (see
[Installing over USB](#installing-over-usb)).

- [`core::model`](src/core/model.rs) — plain data model (`AppState`, devices,
  images, snapshots, bundles).
- [`core::controller`](src/core/controller.rs) — owns `AppState`, applies all
  mutations, and broadcasts immutable snapshots to every subscribed frontend so
  they mirror each other live.
- [`core::menu`](src/core/menu.rs) — the menu tree: what each screen contains,
  built once and rendered by the TUI and GUI. Only the *position* in the tree is
  per-frontend.
- [`core::board`](src/core/board.rs) / [`core::storage`](src/core/storage.rs) /
  [`core::removable`](src/core/removable.rs) — discovery.
- [`core::disk`](src/core/disk.rs) — disk information (partitions, filesystems)
  and whole-disk erasure.
- [`core::ufs`](src/core/ufs.rs) — UFS descriptors and attributes over the SCSI
  BSG endpoint (transport and wire format only);
  [`core::provision`](src/core/provision.rs) — the logical-unit scheme, the
  comparison against it, and the destructive rewrite.
- [`core::bundle`](src/core/bundle.rs) / [`core::archive`](src/core/archive.rs) /
  [`core::catalog`](src/core/catalog.rs) — the two kinds of image source.
- [`core::fetch`](src/core/fetch.rs) — every byte the installer reads, plus the
  SHA-256 primitives; [`core::stage`](src/core/stage.rs) — verifying artifacts
  before the target is touched.
- [`core::install`](src/core/install.rs) — the destructive install pipeline
  (honours `--dry-run`).
- [`tui`](src/tui/mod.rs) / [`gui`](src/gui/mod.rs) — the two menu frontends.
- [`web`](src/web/mod.rs) — the web frontend: a small HTTP server with the
  install page, the activity log and the [API](#the-http-api).
  [`web::upload`](src/web/upload.rs) unpacks and checks a bundle as it arrives,
  and [`web::cors`](src/web/cors.rs) decides which pages from other sites may use
  the API.
- [`net`](src/net/mod.rs) — the USB link the web frontend is served on: the NCM
  gadget, the board's address and a DHCP server for the host.

## Building

Built and tested with **rustc 1.95.0** (via `rustup`). The GUI depends on
**Slint 1.17**, which sets a minimum of **rustc 1.92**; the TUI-only build has a
lower floor (its highest-MSRV dependency is `uuid`, at rustc 1.85).

This repository uses a git submodule for the on-device font
([flipctl-fonts](https://github.com/flipperdevices/flipctl-fonts), tracking the
`dev` branch). Clone recursively, or initialise it after cloning:

```sh
git clone --recurse-submodules <repo-url>
# or, in an existing checkout:
git submodule update --init --recursive
```

```sh
# Default: both frontends, host build (for development).
cargo build

# Release build for the device (RK3576 is ARMv8):
rustup target add aarch64-unknown-linux-gnu
cargo build --release --target aarch64-unknown-linux-gnu

# Slim, TUI-only variant (drops the renderer and the panel code):
cargo build --release --no-default-features --features tui \
    --target aarch64-unknown-linux-gnu
```

The binary links dynamically against the system C library and nothing else —
`libc`, `libm` and `libgcc_s` — with or without the GUI, so the initramfs needs
no shared libraries beyond the C runtime and no `-dev` packages are needed to
build it. Everything the screen and the buttons need is in-process: `drm` talks
to the kernel through ioctls with pregenerated bindings (no `libdrm`), the
buttons are read straight from `/dev/input/event*`, and glyphs are rasterised by
the pure-Rust `skrifa`.

Getting there took saying no to two things. Slint's LinuxKMS backend is not
used, because its `libinput`, `libudev` and `libxkbcommon` dependencies are not
optional — we take the software renderer on its own and drive DRM and evdev
through [`flipper-ui`](https://github.com/flipperdevices/flipctl), shared
with flipctl and the Falcon boot menu. And `libfontconfig` (which drags in
freetype, expat, png, brotli and bz2) is switched from link-time to `dlopen` by
a direct dependency on `i-slint-common` with its `fontconfig-dlopen` feature;
that library arrives through `fontique`, not through any backend, so no amount
of backend selection would have removed it.

The GUI's text is rendered with the compiled-in **HaxrCorp 4090 (FlipCTL)** pixel
font (vendored as the `third_party/flipctl-fonts` submodule and embedded by the
Slint compiler), so no system fonts are required on the device, and no
`fonts.conf` or font directory has to be staged into the initramfs. The flip
side is that there is no fallback: a character outside the three FlipCTL fonts
has nothing to render with.

Cargo feature flags:

| Feature | Frontend                          |
|---------|-----------------------------------|
| `tui`   | Cursive/Crossterm (serial)        |
| `gui`   | Slint/DRM-KMS (on-device screen)  |
| `web`   | USB NCM link + HTTP (host browser or script) |

All three are on by default. The `web` feature adds a single small dependency,
`edge-dhcp` (rustc 1.88), and is left out of the slim TUI-only build above.

The installer reports the commit it was built from — `--version`, the first
line of its log, the install page and `/status` — which `build.rs` asks git
for, marking it `-dirty` when the tree had uncommitted changes. A source
tarball has no repository to ask, so packaging that builds from one passes the
commit in `FLIPPEROS_INSTALLER_REVISION`, which takes precedence over git:

```sh
FLIPPEROS_INSTALLER_REVISION=$(git rev-parse HEAD) cargo build --release
```

## Running

```sh
# Both frontends concurrently (default), safe dry-run:
sudo ./flipperos-installer

# Serial console only:
sudo ./flipperos-installer --tui

# On-device screen only, real install. The panel is found by its driver name,
# so --kms-device is only needed to override that:
sudo ./flipperos-installer --gui --no-dry-run
sudo ./flipperos-installer --gui --no-dry-run --kms-device /dev/dri/card0

# Install from a bundle sitting on a USB stick, streaming rather than staging:
sudo ./flipperos-installer --no-dry-run --fetch stream \
    --bundle /mnt/usb/flipperone-update-20260812-83ddb68-nightly-15.tar.zst

# Hand-picked U-Boot + rootfs pair from the image server:
sudo ./flipperos-installer --custom --server https://images.flipperos.example

# On a development host: the web frontend alone, on localhost, dry-run. With no
# terminal and no screen it is the only frontend, and the installer stays up
# serving it.
./flipperos-installer --web-listen 127.0.0.1:8080 --no-automount \
    --cache-dir /tmp/flipperos-cache </dev/null
```

Until it has something to install from, the installer shows a **status window**
on both the device's screen and the serial console instead of the menus: how far
the network has got (no cable, waiting for an address, setting the clock, the
update server not answering yet), which USB drive or SD card is plugged in and
what was found on it, and what to do — plug in an Ethernet cable, or copy a
bundle `*.tar.zst` to the top folder of a drive (or an unpacked
`flipper-one/<channel>/<build>/` folder with its `manifest.json`), or upload one
over USB. It goes away by itself as soon as a bundle turns up, from either. Skip
(EXIT on the device, Esc in the console) goes to the menus without one.

By default the installer runs in **dry-run** mode: every destructive command is
logged but not executed. Pass `--no-dry-run` to actually flash. `--help` lists
every flag; the bundle-specific ones are described under
[Update bundles](#update-bundles).

On the device's screen, an install replaces the selections with its own log,
following the newest line above the progress bar. Up/Down, or a one-finger swipe
on the touchpad, scroll back through it; scrolled to the end it follows again.
Once the run is over, EXIT (`Back`) returns to the selections — to try again
after a failure, say — and the next install brings the log back.

Once a real install has finished, every frontend offers to reboot: `<ReBoot>`
(Alt+B) in the serial console's button bar, the RUN soft button on the
device, where it replaces Install, and a Reboot button under the web log. Use it
instead of power-cycling — it closes the frontends first, which is what leaves
the serial console usable afterwards
(a terminal still in raw mode / the alternate screen survives a power cut). The
action is absent in a dry run, since nothing was written to boot into.

Two examples double as development probes, and both run without a screen or a
serial console:

```sh
# Browse the real bundle index and resolve the newest bundle.
cargo run --example bundle_probe --no-default-features

# Drive a whole installation headlessly, in dry-run mode.
cargo run --example dry_run --no-default-features
```

## Installing over USB

Once loaded, the installer turns the dual-role **Type-C port** (the fusb302
`USB-C` connector, DWC3 `23000000.usb`) into a **USB NCM network adapter** and
serves an install page on it. Plug the board into a computer and open
**<http://192.168.241.1/>** — no Ethernet, no removable media.

- **The link.** The gadget is created through configfs as `37c1:f121`, a
  single-function CDC device with no driver to install on Linux, macOS, or
  Windows 11 (and Windows 10 from 20H1). Its MAC addresses come from the board's
  serial number, so a host sees the same adapter on every boot. Should a host
  need the composite (IAD) presentation instead, it goes with product ID
  `f12f`; both are kept together in [`net::gadget`](src/net/gadget.rs).
- **Addressing.** The board takes `192.168.241.1/24` (241 is `0xf1`) and leases
  the host `192.168.241.2` over DHCP — with **no router and no DNS server**, so
  a laptop plugged in keeps its own default route and resolver. `--usb-net`
  picks another subnet.
- **The page** sets the target, the profiles (`all`, `none` or names) and
  whether to reprovision UFS, and takes the bundle `*.tar.zst`. It works without
  JavaScript; with it, an upload progress bar shows and the log appears in
  place. Once a valid request is in, the browser follows the installation log
  live.
- **The bundle is never stored.** It is unpacked as it arrives, keeping only
  this board's images, its MCU target's firmware and the selected profiles'
  packs, and every file is checked against the manifest on the way. A ~2 GB
  bundle thus costs only what it installs in the RAM-backed scratch directory.
  The manifest is normally the archive's first member, which lets a bundle
  that cannot be installed (wrong board, unknown profile, no room) be refused
  within its first kilobytes. If it comes later, everything is unpacked until
  it arrives and the surplus is deleted then.
- **The device's screen and serial console** show the upload and the install
  as they happen; the web frontend drives the same installer state as they do.

### The HTTP API

Every path answers a browser (which asks for `text/html`) with a page and
anything else with plain text or JSON, so a script needs no more than the
form's field names:

```sh
# The bundle as the body, the settings in the query string:
curl -T flipperone-update-….tar.zst \
    'http://192.168.241.1/install?target=/dev/sda&profiles=all'

# Or the same fields the page posts (settings first, the bundle last):
curl -F target=/dev/sda -F profiles=Desktop,Router -F ufs=reprovision \
    -F bundle=@flipperone-update-….tar.zst http://192.168.241.1/install
```

| Path | Does |
|---|---|
| `POST`/`PUT /install` | Takes `target` (default: the current selection), `profiles` (default `all`) and `ufs` (`keep`, the default, or `reprovision`) with the bundle. Streams back the installation log as `text/plain`, ending in `status: done` or `status: failed: <reason>`. A request refused before the install starts gets a 4xx and `error: <reason>`: `409` when the installer is busy (still probing the hardware, or installing — but not merely looking for bundles of its own, which an upload does not wait for), `422` for a bundle or setting that cannot be installed — including a UFS target that does not match the provisioning scheme without `ufs=reprovision` — `507` when it does not fit. With `Expect: 100-continue` (which curl sends for large uploads) the query-string settings are checked before a byte of the bundle is sent. |
| `GET /log` | The activity log; `?since=N` starts after line `N`, and it follows a running install to its end (`?follow=1`: until the client hangs up). |
| `GET /status` | JSON: the installer's `version` and the commit it was built from (`revision`, `null` when unknown), phase, progress, board, MCU, devices, selection, `log_seq`, `can_reboot`, and `can_upload`, which says whether `/install` would take a bundle now — the thing to wait for before sending one. (`can_install` answers for the device's own menus, which also need a bundle selected there, so it stays false on an installer that found none of its own.) `ufs_needs_reprovision` says that the UFS device, factory-blank or selected as the target, does not match the provisioning scheme, so `/install` would refuse it without `ufs=reprovision`; it is `false` while nothing is known about the device, before it has been probed or while another target is selected. |
| `GET /disks` | Every discovered disk with its model, size, partitions, filesystems, labels and mount points. JSON for scripts, a page with erase forms for browsers. |
| `POST /erase` | Erase one whole storage device: `disk=<path>` names it and `confirm=<path>` must name the same disk. Only discovered eMMC, SD and UFS devices are accepted. Returns `erased <disk>` (or `dry run: <disk> was not erased`) as plain text, or a page for a browser. |
| `POST /reboot` | Reboot into the installed system, once a real install is done. |

A page from another site can use the same API if its origin is allowed.
[Flipper One Web Recovery](https://flipperdevices.github.io/flipperone-web-recovery/)
(`https://flipperdevices.github.io`) always is, as are `localhost`, `127.0.0.1`
and `[::1]` on any port; `--web-allow-origin <ORIGIN>` (repeatable) adds more.
Responses to it carry the
CORS headers, errors and the `/install` log included, and every path answers the
`OPTIONS` preflight a browser sends before an upload. Anything but a `GET` or
`HEAD` from any other origin gets a `403`, so a site that happens to be open
cannot start an install. Requests without an `Origin` header, such as curl's, are
not affected.

The kernel booting the installer needs the configfs NCM gadget built in
(`CONFIG_USB_CONFIGFS`, `CONFIG_USB_LIBCOMPOSITE`, `CONFIG_USB_F_NCM`,
`CONFIG_USB_CONFIGFS_NCM`), as the initramfs carries no modules. Without it,
or with no USB device controller, the installer logs why and carries on with
its other frontends. `--no-web` leaves the port alone, `--usb-udc` picks a
controller where there are several, and `--web-listen ADDR:PORT` serves the
same page somewhere else (Ethernet, or a development host) without touching
USB at all.

## Disk tools

Both frontends list the storage devices discovery found under **Device › Disks**
and show each disk's kind, model, size, sector size, partitions and the
filesystem on each (from `/proc/mounts`, the udev database, or the on-disk
signature when neither knows it). The web frontend serves the same information
at [`GET /disks`](#the-http-api).

Erasing is limited to whole disks that discovery found and the RK3576 boot ROM
can boot from: UFS (the Flipper One's internal storage), eMMC and SD cards. USB
drives and every other block device on the system are never erased, and only
the exact device node discovery listed is accepted, never a partition or a path
typed by hand. Before anything is erased the operator has to confirm: the TUI
and the GUI raise a prompt naming the disk (Cancel is the default button), and
the web API requires `confirm=<disk>` to repeat the `disk=<disk>` parameter
exactly (`POST /erase?disk=/dev/sda&confirm=/dev/sda`).

The erase itself is the same step an installation starts with: the installer's
own read-only media mounts on that disk are released, a disk anything else is
using (mounted, swap, holder) is refused, and the disk must still be the one
discovery saw (same path, kind, model and size), so a card swapped or a device
re-enumerated under the same node is not wiped. It then runs `blkdiscard -f`
on the whole disk and asks the kernel to drop the partition table. A device
that does not support discard fails with that error rather than being zeroed.
Like every destructive step this honours `--dry-run`: it logs the command and
writes nothing.

## Update bundles

An **update bundle** is one artifact set that pins a U-Boot build and a rootfs
build together, with a SHA-256 digest for every file. Installing from a bundle is
the default. Bundles are published per channel (`release`, `release-candidate`,
`nightly`, and `dev` for per-developer topic branches) into an R2 bucket:

```
flipper-one/<channel>/<release>-<build>/
flipper-one/dev/<user>/<branch>/<release>-<build>/
```

and each build directory holds a `manifest.json`, the flashable
`u-boot/<board>/u-boot-rockchip.bin` for every supported board, the matching
`boot-menu/<board>/bootmenu-falcon.itb` (see [The boot menu](#the-boot-menu)) and
`recovery/<board>/recovery-falcon.itb` (see [The recovery system](#the-recovery-system)),
the `profile-packs/` (the same `<Profile>_<build>_stock[_inc]_pack.zst` and
`home_<build>_pack.zst` files the image server publishes), the MCU firmware
`mcu/<target>/flipperone-mcu-firmware.uf2` for every MCU build target (see
[The MCU firmware](#the-mcu-firmware)), and a `*.tar.zst` of the whole tree.

The bucket cannot be listed anonymously, so the installer reads what is
published from the update indexer's `directory.json` (`--bundle-index` to point
it elsewhere), fetched with gzip at startup and on every Refresh. The installer
does not bring the network up itself — the initramfs runs DHCP on every
Ethernet interface in the background and sets the clock from NTP once a lease
arrives — so it watches for that, four times a second. The index is fetched only
once an Ethernet link has an address, a default route and a name server: a
lookup started any earlier gets nowhere, and on the shipped (musl) build it
holds everything up for a 5 s timeout. While the index has not been read it is
tried again at once, then backing off from 2 s to a minute, and at once again
whenever a link, an address, the route or the name server changes. A USB drive
or SD card plugged in or pulled out is rescanned for bundles the same way,
without a Refresh, and the drives are always scanned before the network is
tried. It relies on the index alone,
not on the layout above: each version's build directory is wherever the index
says its manifest is, or, while the index does not list manifests, wherever its
`*.tar.zst` is, and every file is downloaded from there. The `dev` channel is
one flat list like the others. Builds are ordered by publish time, newest
first; the build number shown in the UI comes from the manifest once a bundle is
selected, so nothing depends on the shape of the directory name.

A bundle can equally come from a local directory holding a `manifest.json`, or
from a `*.tar.zst` — passed with `--bundle` or found on removable media, which
the installer mounts read-only during discovery (`--no-automount` opts out).
On media it also finds unpacked bundles copied with their bucket path,
`flipper-one/<channel>/<build>/` (or the older `bundles/<channel>/<build>/`).
A local archive is unpacked into the scratch directory before installing; a
remote install never reads the archive, only the individual files its manifest
lists and the operator's profile selection call for.

### Verifying

The **Fetch** row chooses when artifacts are checked:

- `verify first` (the default) downloads exactly what the run needs — the U-Boot
  image, the boot menu and recovery system on a UFS target, the base profile's
  full pack, each selected incremental, the `/home` seed and the MCU firmware —
  into `--cache-dir`, compares each against its manifest digest, and only then
  starts partitioning. A bad or truncated artifact therefore cannot leave a wiped
  device behind. The space needed (~0.9–1.5 GiB, the higher end of it on UFS,
  which also stages the two Falcon images) is checked up front.
- `stream` writes as it downloads, hashing on the way through. The verdict
  necessarily arrives after the bytes have landed, so a mismatch is reported as a
  warning that says the target must not be booted. The MCU firmware is the
  exception: it is checked before the MCU receives any of it, so a mismatch
  fails the run in this mode too.

Either way, an artifact whose manifest publishes no digest is installed with a
warning that verification was skipped. Both modes also work for the *custom
development build* flow, whose manifests now carry digests too.

## Image sources

The *custom development build* flow reads the image server's two-level catalog
(default base `https://dl-linux-images.flipp.dev`, override with `--server`):

- **U-Boot:** `/u-boot/manifest.json` lists build directories; each build's
  `manifest.json` contains `<board>/u-boot-rockchip.bin`. The installer flashes
  the one for the detected board (`flipper-one`, else `generic`).
- **Boot menu:** `/falcon-bootmenu/manifest.json` lists build directories; each
  build's `manifest.json` contains `<board>/bootmenu-falcon.itb` (see
  [The boot menu](#the-boot-menu)).
- **Recovery:** `/falcon-recovery/manifest.json`, the same shape again, with
  `<board>/recovery-falcon.itb` (see
  [The recovery system](#the-recovery-system)).
- **MCU firmware:** `/mcu-firmware/manifest.json`, the same shape with the MCU
  build target where the others have the board:
  `<target>/flipperone-mcu-firmware.uf2` (see [The MCU firmware](#the-mcu-firmware)).
  Listed only when the kernel reports a target.
- **Snapshots (rootfs):** `/rootfs/manifest.json` lists build directories; each
  build's `manifest.json` contains per-profile packs
  `<Profile>_<build>_stock_pack.zst` (full) and `<Profile>_<build>_stock_inc_pack.zst`
  (incremental delta vs. the base profile).

Every list is presented **newest first**, and the operator picks one build from
each — any combination, which is what makes this the *custom* flow rather than the
default one. Picking a build returns to the list of components, and **Done** (the
RUN button on the device, `<Done>`/Alt+O in the console) installs the builds shown
— the newest of each, the MCU's from `dev` (see [The MCU firmware](#the-mcu-firmware)),
except where one was picked by hand — and goes on to the summary and Install.
Only the newest 8 builds of each are listed (`--custom-builds N` for
more): each one on screen costs a manifest fetch, which adds up on a slow uplink.
A bundle install needs none of this, so the catalog is not read at all until the
custom flow is opened (or the installer is started on it with `--custom`).

Either way — bundle or custom pair — **the base profile is always deployed**. It
is whichever profile ships the build's one full (`_stock_pack`) pack, whatever
it is called (`Minimal` in older builds, `Basic` in newer ones); a build with none, or
with more than one, cannot be installed. Any extra profiles the operator selects
are received from their **incremental** (`_stock_inc_pack`) packs on top of the
base. Packs are zstd-compressed `btrfs send`
streams, decompressed in-process and piped into `btrfs receive`.

A removable-media mirror of the same `u-boot/` and `rootfs/` tree is picked up
automatically and merged into the lists.

## UFS provisioning

A UFS device is divided into **logical units** by its manufacturer, and the layout
we need differs from the one they ship. When a UFS device is selected as the
install target, the installer reads its Configuration Descriptor and compares it
against the scheme in [config/flipperos-ufs.toml](config/flipperos-ufs.toml):

| LU | Role | Memory type | Size |
|----|------|-------------|------|
| 0  | main system — GPT, loader partition (the boot menu), Btrfs | Normal | all remaining |
| 1  | U-Boot, flagged **Boot LU A** | Enhanced1 | 16 MiB |
| 2  | U-Boot, flagged **Boot LU B** | Enhanced1 | 16 MiB |
| 3  | recovery — the Falcon recovery system, see [The recovery system](#the-recovery-system) | Enhanced1 | 128 MiB |

If the layout differs in a way that matters — which units exist, their size,
memory type or boot flag, whether the boot feature is on, or whether the boot ROM
is pointed at a boot LU at all — both frontends raise a confirmation prompt. So
does a descriptor that matches the scheme while the kernel shows no block device
for one of its boot LUs: the device was configured but never took the
configuration up, and the rewrite (which makes it initialise) is what fixes that. A
target the operator picks by hand is offered this as soon as it is picked. One
the installer picked by itself at startup is only reported then — an operator
about to insert an SD card should not have to answer for the soldered-on UFS —
and the Install row reads `reprovision`. Either way, pressing Install checks the
target again and, if it still does not match, asks **Reprovision UFS and
install?** instead of starting: confirming rewrites the device and goes straight
on to the install, cancelling leaves it untouched. Reprovisioning is
**destructive**: the device rebuilds its whole mapping and everything on it is
lost. Differences that do not change what the device *is* (the WriteBooster size,
data reliability, provisioning type) are logged and tolerated. The full report is
on the target-device level's details popup.

A **factory-blank** device is the case that has to be handled without a target at
all. It has no logical units, so it presents no block device: nothing in
`/sys/block`, nothing in the target list, and so — if provisioning were keyed on a
disk — nothing to select in order to provision it. Provisioning is therefore keyed
on the UFS *host controller*, found from the SCSI host (`proc_name` is `ufshcd`)
with its `/dev/bsg/ufs-bsg<host>` endpoint, which exists from `ufshcd_init` onwards
regardless of logical units. Such a device still identifies itself — the SCSI
vendor and model of its well-known UFS DEVICE logical unit — so it appears as
`Provision UFS… <vendor> <model>` and is offered as soon as discovery finds it.
Offering it unprompted is safe precisely because it is blank, and the prompt says
so rather than claiming data loss:

```
Provision UFS?
  BIWIN BWU2A0526B128G has no logical units yet. Provisioning creates them:

  Logical units, now and wanted:
  LU 0: absent → 118.7 GiB
  LU 1: absent → 16.0 MiB boot A
  LU 2: absent → 16.0 MiB boot B
  LU 3: absent → 128.0 MiB
```

Once it is provisioned, LU 0 shows up as an ordinary `/dev/sd*`, is selected
automatically, and the install proceeds as it would on any other target.

Provisioning goes through `/dev/bsg/ufs-bsg<host>` (needs `CONFIG_SCSI_UFS_BSG`) and
takes four steps: write the Configuration Descriptor, set `bBootLunEn`, set
**`fDeviceInit`** so the device rebuilds its logical units, and rescan the SCSI host
so the kernel picks up their new capacities. `fDeviceInit` is the same step
Rockchip's downstream USB-plug loader performs after provisioning
(`ufshcd_complete_dev_init` inside `_ufs_start`, see
`drivers/ufs/ufs-rockchip-usbplug.c` in `rockchip-linux/u-boot`), which is why no
power cycle is needed even though a device applies a new configuration only when it
initialises. The installer then re-reads the descriptor and refuses to call the job
done unless it reads back as the scheme.

Every descriptor field we do not vary is set to the value that loader writes, so a
device provisioned by either agrees with the other.

Two details are worth knowing before touching this code. The UPIU header's
`data_segment_length` **must** be set by us for a WRITE DESCRIPTOR: the kernel fills
it in on its own query path but not on the raw BSG one, and a device that receives a
zero-length data segment answers a perfectly good descriptor with `INVALID VALUE`,
having never seen it (`ufs-utils` sets it in `prepare_upiu` for the same reason). And
the rescan must delete only *data* logical units: the well-known LUNs live under the
same SCSI target, the driver holds pointers to them, and deleting
`hba->ufs_device_wlun` earned a NULL dereference in `rpm_drop_usage_count` from
`ufshcd_err_handler`.

### The A/B bootloader pair

On UFS the boot LU is the **only** place the bootloader goes. The boot ROM reads
DRAM init and the SPL from whichever LU `bBootLunEn` selects and never looks at
the main LU's loader partition, so a copy there would be dead weight — the
installer writes none, and puts [the boot menu](#the-boot-menu) in that partition
instead. Every other kind of target keeps its bootloader on the loader partition,
which is where its boot ROM reads it from.

Because each boot LU holds 16 MiB, a whole `u-boot-rockchip.bin` fits in one, so a
UFS bootloader update is fail-safe:

1. read `bBootLunEn` to see which boot LU the boot ROM currently reads;
2. write the image to the **other** one, in full;
3. verify it against the manifest digest;
4. only then point `bBootLunEn` at it, and read the attribute back.

An interrupted or corrupted update therefore leaves the board booting exactly what
it booted before. A digest mismatch leaves the old boot LU active — the install
fails outright under `verify first`, and warns under `stream`, where the bytes have
already landed. A device with only one boot LU is written in place, with a warning
that says so. An install onto a device whose boot LU is too small for the image is
refused **before** anything is erased.

Which side is live is consequently not fixed, so the provisioning check accepts
either — otherwise every second install would offer to wipe the device.

LU 1–3 are meant to end up RPMB write-protected; that is separate work, so
`bLUWriteProtect` is left clear for now (setting it would make them read-only
after a power-on reset, which would break the installer's own U-Boot write).

`--no-ufs-check` skips the check entirely, `--reprovision-ufs` reprovisions a
mismatched target without asking (for unattended and factory runs), and
`--ufs-scheme <PATH>` tries a different scheme without a rebuild.

## The boot menu

`bootmenu-falcon.itb` is a FIT image holding a Falcon-mode Linux kernel and an
initramfs that draws the graphical boot menu. It is written raw to the **start of
the loader partition** (`/dev/sda1`), and **only when the target is UFS** — that
is the one case where the bootloader lives elsewhere and leaves the partition
free. Nothing changes for eMMC, SD or USB targets, whose loader partition is
occupied by U-Boot and has nowhere else to put it.

Where it comes from:

- bundle: `boot-menu/<board>/bootmenu-falcon.itb`, for the same board directory
  the bootloader is taken from;
- custom development build: `<board>/bootmenu-falcon.itb` from the
  `falcon-bootmenu/` build the operator picked, which is a build of its own
  because the image server builds the menu separately from the bootloader.

A U-Boot build from before that split carries `<board>/bootmenu-falcon.itb` in its
own directory, and the installer still reads it — but only when no
`falcon-bootmenu/` listing is reachable at all, which is what keeps an older
removable-media mirror working.

The image is verified against its manifest digest exactly like the bootloader, and
it is staged with the other artifacts under `verify first`. A source that offers no
boot menu is still installable: the loader partition is left empty, with a warning,
and the board boots through full U-Boot as it did before.

The loader partition runs from 32 KiB to 60 MiB, so it holds 58.6 MiB. The image
is ~19 MiB today and grows with the menu, so an install that would not fit is
refused **before** anything is erased, rather than failing with the target already
wiped. That check is what will eventually ask for a larger partition.

## The recovery system

`recovery-falcon.itb` is a second Falcon-mode FIT: a kernel plus an initramfs for
on-device rescue. It is written raw to the **start of UFS logical unit 3**, the
one [the provisioning scheme](config/flipperos-ufs.toml) reserves for it, and
**only when the target is UFS** — no other kind of device has a logical unit to
put it in.

Keeping it on its own LU is the point of it. It sits outside the GPT and outside
the Btrfs volume, so an installation that will not boot, or a volume damaged
beyond repair, still leaves something to boot into.

Where it comes from:

- bundle: `recovery/<board>/recovery-falcon.itb`;
- custom development build: `<board>/recovery-falcon.itb` from the
  `falcon-recovery/` build the operator picked.

Unlike the boot menu there is no fallback to a U-Boot build's own copy: builds
from before the split do publish one, but nothing has ever installed it.

The image is ~45 MiB against a 128 MiB logical unit. That unit's size comes from
how the device was provisioned rather than from anything this installer controls,
so it is read off the device and checked **before** anything is erased. A device
with no LU 3 at all is installed without a recovery system, with a warning — the
rest of the installation is unaffected by its absence, so refusing would help
nobody.

## The MCU firmware

The Flipper One's MCU runs firmware of its own, and kernels with the
`flipper-one-mcu-update` driver can update it from Linux through the firmware
upload class at `/sys/class/firmware/flipper-one-mcu/`. The installer does so
whenever the source ships an image for this board's MCU, on every kind of target
— the MCU is on the board, not on the disk.

Which image fits is decided by the MCU's firmware **build target** (`f1`, `f2`),
which follows the board revision rather than the board, and which the driver
reports as the `target` attribute of its platform device. An image does not say
which target it was built for, so nothing else can choose:

- bundle: `mcu/<target>/flipperone-mcu-firmware.uf2`;
- custom development build: `<target>/flipperone-mcu-firmware.uf2` from the
  `mcu-firmware/` build the operator picked. The default is the newest build
  from `dev`, not the newest overall: every pushed branch is built, and a topic
  branch's build is not what an unattended pick should flash. When none of the
  listed builds is from `dev`, nothing is picked and the MCU keeps its firmware.

A kernel without the driver, or a board revision the driver does not know, leaves
the MCU alone, with a warning on a Flipper One.

The update is the **last** install step, after every profile is deployed; only the
record in the metadata partition comes after it, so that a custom install can
record the MCU build as one of its components once the MCU has taken it. It
takes about 25 s: the MCU erases its spare
firmware slot, takes the image over I2C, and checks it. The firmware it booted
stays where it is, so an update that fails leaves it exactly as it was — and still
**fails the run**, with a message that the system itself is installed: the system
may need the new firmware, and a warning is easy to miss on the device's screen.

The image is checked against its manifest digest before the driver is told to
start, and a mismatch drops it with `-1 > loading`, so the MCU never receives a
bad image in either fetch mode. The installer never writes `cancel`: an abort that
reaches the MCU during its erase has been seen to wedge the CPU–MCU I2C link until
the MCU loses power. An update that outlives the installer's three-minute backstop
is reported and left to finish.

The new firmware runs **once the MCU restarts**, which the installer does not do:
rebooting the CPU leaves the MCU running. `firmware_version` beside `target` tells
which firmware it runs.

## Btrfs layout

The shared, top-level Btrfs subvolume skeleton (`boot`, `@home`, `@var-log`,
`@var-cache`, `@snapshots`, with `boot` kept uncompressed and the journal dir
NODATACOW) is described by a small TOML file that mirrors the build recipe. See
[config/flipperos-btrfs.toml](config/flipperos-btrfs.toml).

At install time the installer prefers a `btrfs-layout.toml` shipped with the
images and falls back to the copy compiled into the binary. Per-profile roots
(`@Basic`, `@Desktop-Computer`, …) are not listed there — they are received from the
selected snapshot packs.

## Status

This is an early scaffold: the architecture, discovery, both frontends and the
dry-run install pipeline are in place. GPT partitioning, the U-Boot and boot menu
writes and UFS provisioning are done in-process (the `gpt` crate, and `SG_IO`
ioctls for UFS);
the remaining destructive steps shell out to
`blkdiscard`, `mkfs.btrfs`, `btrfs` and `chattr`. Kernel installation is driven
by an embedded POSIX shell script
([scripts/flipperos-install-kernel.sh](scripts/flipperos-install-kernel.sh))
that `chroot`s into each deployed profile and runs the profile's own
`kernel-install` for every installed kernel, writing into the shared `/boot`
subvolume. These tools (`mount`/`umount`, `chroot`, `sh`, and the profile's
`kernel-install`) must be present in the initramfs / profile.

## Licensing

The installer's own source in this repository is **MIT-licensed** (see
[`LICENSES/MIT.txt`](LICENSES/MIT.txt); the repository follows the
[REUSE](https://reuse.software) specification, so `reuse lint` is green).

However, the shipped binary links the [Slint](https://slint.dev) GUI toolkit,
which we use under the **GNU GPL v3.0** option of its tri-license (wehold no
separate Slint agreement, and want the binary to be buildable purely from
public sources). Linking GPL code makes the **combined binary as a whole
GPL-3.0-only**. MIT is GPL-compatible, so our own sources are unaffected and
may still be reused under MIT on their own.

Full license texts for every crate linked into the binary are collected in
[`THIRD-PARTY-LICENSES.md`](THIRD-PARTY-LICENSES.md). Regenerate it from the
current `Cargo.lock` whenever dependencies change:

```sh
cargo install cargo-about --features cli   # once
sh scripts/gen-third-party-licenses.sh
```

The bundled fonts live in the `third_party/flipctl-fonts` submodule and carry
their own licenses (HaxrCorp 4090 — CC BY-SA 3.0; Born2bSportyV2 — The Unlicense;
Busy9px — MIT); see the `LICENSE` file in each font's folder.
