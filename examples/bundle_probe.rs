//! Ad-hoc probe: browse the real update-bundle index and resolve a bundle,
//! printing everything the installer would use.
//!
//! Run with: `cargo run --example bundle_probe --no-default-features`
//!
//! Optional arguments:
//!   `--index <url>`      read a bundle index other than the installer's default
//!   `--channel <name>`   resolve from a channel other than the first non-dev one
//!   `--archive <path>`   read a local `*.tar.zst` bundle instead of the index
//!   `--board <id>`       resolve for a board other than `flipper-one`
//!   `--mcu-target <t>`   pick the MCU firmware for a target other than `f1`

use flipperos_installer::core::bundle;
use flipperos_installer::core::model::{human_bytes, BundleLocation, BundleRef, Source};
use flipperos_installer::core::Config;

fn main() {
    let mut index_url = Config::default().bundle_index_url;
    let mut channel: Option<String> = None;
    let mut archive: Option<String> = None;
    let mut board = "flipper-one".to_string();
    let mut mcu_target = "f1".to_string();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--index" => index_url = args.next().unwrap_or(index_url),
            "--channel" => channel = args.next(),
            "--archive" => archive = args.next(),
            "--board" => board = args.next().unwrap_or(board),
            "--mcu-target" => mcu_target = args.next().unwrap_or(mcu_target),
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }

    if let Some(path) = archive {
        let reference = BundleRef {
            id: path.clone(),
            channel: "local".to_string(),
            dir: path.clone(),
            location: BundleLocation::Dir {
                root: "/tmp/bundle-probe".to_string(),
            },
            source: Source::Local {
                root: "/tmp/bundle-probe".to_string(),
            },
            archive: Some(path.clone()),
        };
        println!("== Local archive: {path} ==");
        match bundle::load(&reference, &board, Some(&mcu_target)) {
            Ok(b) => print_bundle(&b),
            Err(e) => println!("  error: {e}"),
        }
        return;
    }

    let index = match bundle::index(&index_url) {
        Ok(i) => i,
        Err(e) => {
            println!("reading the bundle index failed: {e}");
            return;
        }
    };
    let channels = index.channels();
    println!("== Channels: {} ==", channels.join(", "));

    for name in &channels {
        let builds = index.builds(name);
        println!("  {name} — {} build(s), newest first:", builds.len());
        for b in builds.iter().take(5) {
            println!("      {:<28} {}", b.dir, b.location.manifest());
        }
        let unplaced = index.unplaced(name);
        if unplaced > 0 {
            println!("      ({unplaced} version(s) with no manifest or archive left out)");
        }
    }

    let target = channel.or_else(|| {
        channels
            .iter()
            .find(|c| c.as_str() != bundle::DEV_CHANNEL)
            .cloned()
    });
    let Some(target) = target else {
        println!("no channel to resolve");
        return;
    };
    let Some(newest) = index.builds(&target).into_iter().next() else {
        println!("no builds in {target}");
        return;
    };

    println!("\n== Resolving {} (board {board}) ==", newest.id);
    match bundle::load(&newest, &board, Some(&mcu_target)) {
        Ok(b) => print_bundle(&b),
        Err(e) => println!("  error: {e}"),
    }
}

fn print_bundle(b: &flipperos_installer::core::model::SelectedBundle) {
    println!("  channel : {}", b.channel);
    println!("  version : {}", b.version);
    println!("  build   : {}", b.build.display_name());
    println!("  archive : {}", b.archive);
    println!("  boards  : {}", b.device_types.join(", "));
    println!(
        "  u-boot  : {} ({})",
        b.uboot.image_location,
        human_bytes(b.uboot.size_bytes)
    );
    println!(
        "            sha256 {}",
        b.uboot.sha256.as_deref().unwrap_or("(none)")
    );
    match &b.boot_menu {
        Some(m) => {
            println!("  menu    : {} ({})", m.location, human_bytes(m.size_bytes));
            println!(
                "            sha256 {}",
                m.sha256.as_deref().unwrap_or("(none)")
            );
        }
        None => println!("  menu    : (none)"),
    }
    match &b.recovery {
        Some(r) => {
            println!("  recovery: {} ({})", r.location, human_bytes(r.size_bytes));
            println!(
                "            sha256 {}",
                r.sha256.as_deref().unwrap_or("(none)")
            );
        }
        None => println!("  recovery: (none)"),
    }
    match &b.mcu_firmware {
        Some(m) => {
            println!("  mcu     : {} ({})", m.location, human_bytes(m.size_bytes));
            println!(
                "            sha256 {}",
                m.sha256.as_deref().unwrap_or("(none)")
            );
        }
        None => println!("  mcu     : (none)"),
    }
    println!("  profiles: {}", b.build.profiles.len());
    for p in &b.build.profiles {
        for (kind, pack) in [("full", &p.full), ("inc", &p.incremental)] {
            if let Some(pack) = pack {
                println!(
                    "      {:<14} {:<4} {:>10}  sha256 {}",
                    p.name,
                    kind,
                    human_bytes(pack.size_bytes),
                    pack.sha256.as_deref().unwrap_or("(none)"),
                );
            }
        }
    }
    match &b.build.home_pack {
        Some(h) => println!("  /home   : {} ({})", h.location, human_bytes(h.size_bytes)),
        None => println!("  /home   : (no seed)"),
    }
}
