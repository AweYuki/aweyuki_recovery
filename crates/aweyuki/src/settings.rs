//! Where the settings the pages keep between starts live: a file of the
//! recovery's own on /metadata, which every phone here has, which needs no
//! screen lock to open, and which is there before the data partition opens,
//! in fastboot too. Aweyuki keeps /metadata read-only; it is writable only
//! while the file is written.

use anyhow::{Context, Result};
use aweyuki_block::mount;
use aweyuki_ui::settings::{Kept, Settings};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::Path;

const METADATA: &str = "/metadata";
const FOLDER: &str = "/metadata/aweyuki";
const FILE: &str = "/metadata/aweyuki/settings.json";
/// What a write goes into first, to be moved over the file whole.
const WRITING: &str = "/metadata/aweyuki/settings.json.new";

/// What the file holds. The recovery starts as well where it cannot be
/// read, as with /metadata damaged, so why goes to the kernel log.
pub fn read() -> Result<Kept> {
    match with_metadata(read_file) {
        Ok(kept) => Ok(kept),
        Err(e) => {
            aweyuki_sys::kmsg(&format!("the settings were not read: {e:#}"))?;
            Ok(Kept::Unreadable)
        }
    }
}

fn read_file() -> Result<Kept> {
    match fs::read_to_string(FILE) {
        Ok(text) => match Settings::read(&text) {
            Ok(settings) => Ok(Kept::Settings(Box::new(settings))),
            Err(e) => {
                aweyuki_sys::kmsg(&format!("{FILE} does not read as settings, and is written afresh: {e:#}"))?;
                Ok(Kept::Nothing)
            }
        },
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Kept::Nothing),
        Err(e) => Err(e).with_context(|| format!("read {FILE}")),
    }
}

/// Write `settings` whole: into a file beside theirs, flushed, then moved
/// over it, with /metadata writable only meanwhile.
pub fn write(settings: &Settings) -> Result<()> {
    with_metadata(|| {
        aweyuki_vab::metadata_writable(true)?;
        let wrote = write_file(settings);
        let back = aweyuki_vab::metadata_writable(false);
        wrote?;
        back
    })
}

fn write_file(settings: &Settings) -> Result<()> {
    fs::create_dir_all(FOLDER).with_context(|| format!("make {FOLDER}"))?;
    let mut file = File::create(WRITING).with_context(|| format!("make {WRITING}"))?;
    file.write_all(settings.text().as_bytes()).with_context(|| format!("write {WRITING}"))?;
    file.sync_all().with_context(|| format!("write {WRITING}"))?;
    fs::rename(WRITING, FILE).with_context(|| format!("move {WRITING} over {FILE}"))?;
    File::open(FOLDER).and_then(|folder| folder.sync_all()).with_context(|| format!("write {FOLDER}"))
}

const WIFI_FILE: &str = "/metadata/aweyuki/wifi.conf";
const WIFI_WRITING: &str = "/metadata/aweyuki/wifi.conf.new";

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hex_decode(s: &str) -> Option<String> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        bytes.push(u8::from_str_radix(&s[i..i + 2], 16).ok()?);
    }
    String::from_utf8(bytes).ok()
}

/// Read remembered `(ssid, password)` pairs from `/metadata/aweyuki/wifi.conf`.
pub fn read_wifi() -> Vec<(String, String)> {
    let Ok(text) = with_metadata(|| match fs::read_to_string(WIFI_FILE) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("read {WIFI_FILE}")),
    }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((s_hex, p_hex)) = line.split_once(':') else { continue };
        if let (Some(ssid), Some(pass)) = (hex_decode(s_hex), hex_decode(p_hex)) {
            out.push((ssid, pass));
        }
    }
    out
}

/// Persist `(ssid, password)` in `/metadata/aweyuki/wifi.conf` so recovery
/// auto-joins known networks on the next boot.
pub fn save_wifi(ssid: &str, password: &str) -> Result<()> {
    let mut entries = read_wifi();
    entries.retain(|(s, _)| s != ssid);
    entries.insert(0, (ssid.to_string(), password.to_string()));
    entries.truncate(16);
    let mut text = String::new();
    for (s, p) in &entries {
        text.push_str(&hex_encode(s.as_bytes()));
        text.push(':');
        text.push_str(&hex_encode(p.as_bytes()));
        text.push('\n');
    }
    with_metadata(|| {
        aweyuki_vab::metadata_writable(true)?;
        let wrote = (|| -> Result<()> {
            fs::create_dir_all(FOLDER).with_context(|| format!("make {FOLDER}"))?;
            let mut file = File::create(WIFI_WRITING).with_context(|| format!("make {WIFI_WRITING}"))?;
            file.write_all(text.as_bytes()).with_context(|| format!("write {WIFI_WRITING}"))?;
            file.sync_all().with_context(|| format!("write {WIFI_WRITING}"))?;
            fs::rename(WIFI_WRITING, WIFI_FILE).with_context(|| format!("move {WIFI_WRITING} over {WIFI_FILE}"))?;
            File::open(FOLDER).and_then(|folder| folder.sync_all()).with_context(|| format!("write {FOLDER}"))
        })();
        let back = aweyuki_vab::metadata_writable(false);
        wrote?;
        back
    })
}

/// Do `work` on /metadata, mounted read-only for the moment where it is not
/// mounted, as in fastboot, and taken away again after.
fn with_metadata<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    let at = Path::new(METADATA);
    if mount::is_mount_point(at)? {
        return work();
    }
    mount::mount_ro(&Path::new(aweyuki_block::BY_NAME).join("metadata"), at)?;
    let done = work();
    mount::umount(at)?;
    done
}
