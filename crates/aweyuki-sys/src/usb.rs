//! The functions the USB port offers, which init sets up as
//! `sys.usb.config` asks: adb while the recovery waits, with files over MTP
//! beside it while file transfer is on.

use crate::{prop, set_prop, wait_prop};
use anyhow::{ensure, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static MTP: AtomicBool = AtomicBool::new(false);

/// What the port offers while nothing else has it.
pub fn resting() -> &'static str {
    if MTP.load(Ordering::Relaxed) {
        "mtp,adb"
    } else {
        "adb"
    }
}

/// Whether MTP goes beside adb while the port rests: from when its function
/// has its descriptors until it goes.
pub fn set_mtp(on: bool) {
    MTP.store(on, Ordering::Relaxed);
}

/// Ask init for `config` and wait until it is in place. Going to "none"
/// also waits for adbd to be gone, so its function is free.
///
/// A port already carrying `config` is left alone: writing the property it
/// already holds makes init run the action for it again, and that action
/// fails on the function link it finds in place and on a gadget already
/// bound, which takes the port down and up again — the computer sees the
/// phone leave and come back, and adb with it.
pub fn set(config: &str, timeout: Duration) -> Result<()> {
    if config != "none" && prop("sys.usb.config").as_deref() == Some(config) && prop("sys.usb.state").as_deref() == Some(config) {
        return Ok(());
    }
    set_prop("sys.usb.config", config)?;
    wait_prop("sys.usb.state", config, timeout)?;
    if config == "none" {
        let start = Instant::now();
        while !matches!(prop("init.svc.adbd").as_deref(), None | Some("stopped")) {
            ensure!(start.elapsed() < timeout, "adbd still runs {} ms after the port went to none", timeout.as_millis());
            thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

/// Hand the port to `config` through "none", which stops the programs
/// serving it and takes every function off; init then sets the port up
/// once the programs behind the new configuration are ready.
pub fn switch(config: &str, timeout: Duration) -> Result<()> {
    // File transfer comes and goes beside adb, and adbd need not be stopped
    // for it: a port that already runs adb takes the second function on as
    // it is, and gives it up the same way.
    if matches!((prop("sys.usb.state").as_deref(), config), (Some("adb"), "mtp,adb" | "sideload") | (Some("mtp,adb" | "sideload"), "adb")) {
        return set(config, timeout);
    }
    set("none", timeout)?;
    set(config, timeout)
}
