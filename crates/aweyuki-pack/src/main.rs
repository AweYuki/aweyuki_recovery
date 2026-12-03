use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use sha2::{Digest, Sha256};
use aweyuki_config::ramdisk as paths;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

mod avb;
mod described;
mod sepolicy;

use aweyuki_bootimg::{BootImage, Image, Ramdisk};

/// Builds Aweyuki recovery images from a device's own stock images.
#[derive(Parser)]
#[command(name = "aweyuki-pack")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print an image's header and the files in its ramdisk.
    List { image: PathBuf },
    /// Write one ramdisk file to stdout.
    Cat { image: PathBuf, path: String },
    /// Unpack and pack an image's ramdisk unchanged, to check that a rebuilt
    /// archive keeps every entry.
    Repack { image: PathBuf, out: PathBuf },
    /// Join a kernel and another image's ramdisk into one boot image.
    Boot {
        /// Image holding the kernel (the device's boot partition).
        #[arg(long)]
        kernel: PathBuf,
        /// Image holding the ramdisk.
        #[arg(long)]
        ramdisk: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Build a Aweyuki recovery image on top of the device's stock recovery:
    /// its init, adbd, SELinux policy and libraries stay, the recovery
    /// service becomes Aweyuki. The image fills the whole partition and ends
    /// in an unsigned AVB footer of its own.
    Recovery {
        /// The device's stock recovery image: the whole partition, as the
        /// phone or a full update package holds it, ending in its AVB footer.
        #[arg(long)]
        stock: PathBuf,
        /// Aweyuki built for the device (aarch64-linux-android).
        #[arg(long)]
        binary: PathBuf,
        /// The first program of a system installed beside the installed
        /// one, aweyuki-system-init built for the device and linked
        /// statically.
        #[arg(long)]
        system_init: PathBuf,
        /// The device configuration, devices/<codename>.toml.
        #[arg(long)]
        config: PathBuf,
        /// The UI typeface.
        #[arg(long)]
        font: PathBuf,
        /// The terminal's monospaced typeface.
        #[arg(long)]
        mono: PathBuf,
        /// The monospaced typeface's licence, which goes with it.
        #[arg(long)]
        mono_license: PathBuf,
        /// A folder whose whole tree is added to the ramdisk, each file at
        /// the place its name gives under the ramdisk's own root, and a
        /// file the ramdisk already holds replaced by it. This is for what
        /// the stock ramdisk lacks and one device's own programs need: the
        /// recovery's linker searches nothing but its own system folder, so
        /// a library the vendor partition's programs ask for has to be put
        /// there, and no device description can say that by itself.
        #[arg(long)]
        extra: Option<PathBuf>,
        /// Firmware file(s) to bundle into /etc/firmware (system/etc/firmware/<name>)
        /// in the recovery ramdisk for drivers that load firmware before /vendor mounts.
        #[arg(long)]
        firmware: Vec<PathBuf>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Print the stock build a device's recovery is made on, as lines of
    /// name=value: its version, where its full update package is, and the
    /// SHA-256 of the recovery partition in that package. Given somewhere
    /// to write it, also take that partition out of the package on its
    /// server, reading only what the partition takes, and write it there
    /// once its SHA-256 is that one.
    Stock {
        /// The device configuration, devices/<codename>.toml.
        #[arg(long, required_unless_present = "url")]
        config: Option<PathBuf>,
        /// Direct HTTPS URL of a stock A/B full OTA zip containing payload.bin.
        #[arg(long, conflicts_with = "config")]
        url: Option<String>,
        /// Partition name in payload.bin to extract (with --url).
        #[arg(long, default_value = "recovery")]
        partition: String,
        /// Where to write the stock recovery image.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Take what a device's own partitions say of the programs they carry
    /// out of its stock build's full update package on its server: the
    /// init scripts, the service descriptions, the accounts and the build
    /// properties of each partition that carries such programs, written
    /// under `out` as the partition and then the path in it. Only the
    /// parts of the package that hold these files are downloaded, each
    /// checked against the package's own sum of it.
    Described {
        /// The device configuration, devices/<codename>.toml.
        #[arg(long)]
        config: PathBuf,
        /// A partition to take them out of; vendor, odm and system_ext
        /// when none is named.
        #[arg(long = "partition")]
        partitions: Vec<String>,
        /// The folder to write the files under, which is not there yet.
        #[arg(long)]
        out: PathBuf,
    },
}

/// Older stock recoveries may have no AIDL service directory. Keep the
/// fallback disabled until the recovery has mounted the installed system.
fn add_service_bootstrap(rd: &mut Ramdisk) -> Result<()> {
    if rd.find("system/bin/servicemanager").is_none() {
        rd.add("system/etc/init/aweyuki-binder.rc", 0o644, include_bytes!("binder.rc").to_vec())?;
        rd.add("system/etc/init/aweyuki-servicemanager.rc", 0o644, include_bytes!("servicemanager.rc").to_vec())?;
    }
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::List { image } => list(&image),
        Cmd::Cat { image, path } => {
            let rd = Ramdisk::decode(Image::read(&image)?.ramdisk())?;
            let e = rd.find(&path).with_context(|| format!("{path} is not in the ramdisk"))?;
            std::io::stdout().write_all(&e.data)?;
            Ok(())
        }
        Cmd::Repack { image, out } => {
            let mut img = Image::read(&image)?;
            let ramdisk = Ramdisk::decode(img.ramdisk())?.encode()?;
            img.set_ramdisk(ramdisk);
            write(&out, &img, &img.to_bytes()?)
        }
        Cmd::Boot { kernel, ramdisk, out } => {
            let img = match Image::read(&ramdisk)? {
                Image::Boot(mut b) => {
                    b.kernel = BootImage::read(&kernel)?.kernel;
                    b
                }
                Image::Vendor(v) => {
                    let mut b = BootImage::read(&kernel)?;
                    let mut rd = Ramdisk::decode(&v.ramdisk)?;
                    vendor_boot_overlay(&mut rd)?;
                    b.ramdisk = rd.encode()?;
                    b
                }
            };
            let bytes = img.to_bytes()?;
            write(&out, &Image::Boot(img), &bytes)
        }
        Cmd::Recovery { stock, binary, system_init, config, font, mono, mono_license, extra, firmware, out } => {
            let size = partition_size(&stock)?;
            let mut img = Image::read(&stock)?;
            let mut rd = Ramdisk::decode(img.ramdisk())?;
            // A stock recovery ramdisk has no third-party tree; refuse to build
            // on top of another custom recovery.
            if let Some(e) = rd.entries.iter().find(|e| e.name == "FFiles" || e.name.starts_with("twres")) {
                anyhow::bail!("{} holds {}, which is not a stock recovery", stock.display(), e.name);
            }
            let read = |p: &PathBuf| std::fs::read(p).with_context(|| format!("read {}", p.display()));
            aweyuki_config::DeviceConfig::load(&config)?;
            rd.replace(paths::RECOVERY, read(&binary)?)?;
            // Install scripts look for the commands a stock recovery lacks
            // among its programs, and its unzip there too, a link to ziptool
            // until it points here; the recovery binary is each of them.
            let (_, recovery) = paths::RECOVERY.rsplit_once('/').expect("the recovery binary is in a folder");
            for command in paths::COMMANDS {
                rd.link(command, recovery)?;
            }
            rd.add(paths::SYSTEM_INIT, 0o755, read(&system_init)?)?;
            add_service_bootstrap(&mut rd)?;
            rd.add(paths::CONFIG, 0o644, read(&config)?)?;
            rd.add(paths::FONT, 0o644, read(&font)?)?;
            rd.add(paths::MONO, 0o644, read(&mono)?)?;
            rd.add(paths::MONO_LICENSE, 0o644, read(&mono_license)?)?;
            // A stock ramdisk may run logd without any scheduling profiles,
            // and logd stops as soon as it cannot find the one it asks for.
            if rd.find(paths::TASK_PROFILES).is_none() {
                rd.add(paths::TASK_PROFILES, 0o644, TASK_PROFILES.to_vec())?;
            }
            rd.add(paths::MTP_RC, 0o644, MTP_RC.to_vec())?;
            if let Some(root) = &extra {
                add_tree(&mut rd, root, root)?;
            }
            for fw in &firmware {
                let name = fw
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|n| !n.is_empty())
                    .with_context(|| format!("firmware path {} has no valid file name", fw.display()))?;
                let dest = format!("system/etc/firmware/{name}");
                let data = read(fw)?;
                if rd.find(&dest).is_some() {
                    rd.replace(&dest, data)?;
                } else {
                    rd.add(&dest, 0o644, data)?;
                }
            }
            if let Some(entry) = rd.find("sepolicy") {
                let patched = sepolicy::make_permissive(
                    &entry.data,
                    &["recovery", "su", "adbd", "kernel", "init", "servicemanager", "ueventd", "fastbootd"],
                )?;
                rd.replace("sepolicy", patched)?;
>>>>>>> theirs
            }
            // On an unlocked device adbd keeps root when ro.secure is 0 and
            // lets any computer in without authorization when ro.adb.secure is
            // 0; init lets a later line of a property file override an earlier
            // one. update_engine refuses a package built before the recovery
            // itself unless both of the last two are set; the recovery checks
            // packages against the installed system instead.
            let stock_props = &rd
                .find(paths::PROP_DEFAULT)
                .with_context(|| format!("{} is not in the ramdisk", paths::PROP_DEFAULT))?
                .data;
            let mut props = without(stock_props, &BUILD_VERSION);
            props.extend_from_slice(b"\nro.secure=0\nro.adb.secure=0\nro.debuggable=1\nro.ota.allow_downgrade=true\n");
            rd.replace(paths::PROP_DEFAULT, props)?;
            if let Some(policy) = rd.find(paths::SEPOLICY) {
                let patched = sepolicy::make_permissive(&policy.data, &["kernel"])?;
                rd.replace(paths::SEPOLICY, patched)?;
            }
            let ramdisk = rd.encode()?;
            img.set_ramdisk(ramdisk);
            let bytes = img.to_bytes()?;
            // The bootloader holds the rollback index of each partition
            // against the one stored on the phone: the stock recovery set
            // the bar the built recovery has to keep up with, as an index
            // below it is refused as a rollback even unlocked.
            let rollback_index = avb::stock_rollback_index(&std::fs::read(&stock).with_context(|| format!("read {}", stock.display()))?).unwrap_or(0);
            write(&out, &img, &avb::footed(&bytes, img.partition_name(), size, &Sha256::digest(&bytes), rollback_index)?)
        }
        Cmd::Stock { config, url, partition, out } => match (config, url) {
            (Some(config), None) => {
                let cfg = aweyuki_config::DeviceConfig::load(&config)?;
                let stock = cfg.stock.with_context(|| format!("{} names no stock build", config.display()))?;
                let part = stock.partition.as_deref().unwrap_or_else(|| cfg.device.recovery_partition.partition());
                println!("version={}\npackage={}\nrecovery={}", stock.version, stock.package, stock.recovery);
                match out {
                    Some(out) => {
                        take_stock_recovery(&stock.package, part, Some(&stock.recovery), &out)?;
                        Ok(())
                    }
                    None => Ok(()),
                }
            }
            (None, Some(url)) => {
                ensure!(url.starts_with("https://"), "--url must be an HTTPS address");
                let out = out.context("--out is required with --url")?;
                let sum = take_stock_recovery(&url, &partition, None, &out)?;
                println!("package={url}\npartition={partition}\nrecovery={sum}");
                Ok(())
            }
            _ => unreachable!("clap enforces exactly one of --config or --url"),
        },
        Cmd::Described { config, partitions, out } => {
            let stock = aweyuki_config::DeviceConfig::load(&config)?.stock.with_context(|| format!("{} names no stock build", config.display()))?;
            let partitions = if partitions.is_empty() { aweyuki_programs::phone::PARTITIONS.map(str::to_string).to_vec() } else { partitions };
            described::take(&stock.package, &partitions, &out)
        }
    }
}

/// Take `partition` out of the stock full update package on its server,
/// reading only what that partition takes of it, verify its SHA-256 when
/// `expected_sha256` is given, and write it to `out`, returning its hex SHA-256.
fn take_stock_recovery(package_url: &str, partition: &str, expected_sha256: Option<&str>, out: &Path) -> Result<String> {
    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| format!("make {}", parent.display()))?;
    // Taken out beside where it goes, so it is moved there whole.
    let work = tempfile::Builder::new().prefix(".stock").tempdir_in(parent).with_context(|| format!("make a folder in {}", parent.display()))?;
    let payload = unpayload::Payload::open_url(package_url).with_context(|| format!("open {package_url}"))?;
    let options = unpayload::ExtractOptions { output_dir: work.path().to_path_buf(), partitions: vec![partition.into()], ..Default::default() };
    let report = |event: unpayload::Event<'_>| match event {
        unpayload::Event::Started { partitions } => {
            for (name, bytes) in partitions {
                println!("taking {name} out of the package: {bytes} bytes");
            }
        }
        unpayload::Event::Extracted(image) => println!("took {} out: {} bytes", image.partition, image.size),
        unpayload::Event::Progress { .. } => {}
    };
    let taken = payload.extract(&options, &report).with_context(|| format!("take {partition} out of {package_url}"))?;
    let image = taken.iter().find(|i| i.partition == partition).with_context(|| format!("{package_url} holds no {partition} partition"))?;
    let sum = hex::encode(image.sha256.as_deref().context("the package's own sum of the image was not checked")?);
    if let Some(expected) = expected_sha256 {
        ensure!(sum == expected, "the {partition} partition in {package_url} has the SHA-256 {sum}, where the configuration names {expected}");
    }
    std::fs::rename(&image.path, out).with_context(|| format!("move {} to {}", image.path.display(), out.display()))?;
    println!("wrote {} ({} bytes), sha256={sum}", out.display(), image.size);
    Ok(sum)
}

/// Add every file under `dir` to the ramdisk, at the path the file's name
/// gives under `root`.
fn add_tree(rd: &mut Ramdisk, root: &Path, dir: &Path) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("read {}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).with_context(|| format!("stat {}", path.display()))?;
        if meta.file_type().is_dir() {
            add_tree(rd, root, &path)?;
            continue;
        }
        let name = path.strip_prefix(root).with_context(|| format!("{} is not under {}", path.display(), root.display()))?;
        let name = name.to_string_lossy().replace('\\', "/");
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&path).with_context(|| format!("read link {}", path.display()))?;
            rd.link(&name, &target.to_string_lossy().replace('\\', "/"))?;
            continue;
        }
        let mode: u32 = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o7777
            }
            #[cfg(not(unix))]
            {
                if name.starts_with("system/bin/") || name.contains("/bin/") { 0o755 } else { 0o644 }
            }
        };
        let data = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        rd.put(&name, mode, data)?;
    }
    Ok(())
}

/// Add every file under `dir` to the ramdisk, at the path the file's name
/// gives from `root`. Directories are walked in order, so that the same tree
/// gives the same archive every time. A file the ramdisk already holds is
/// replaced: the folder is the one that knows best what a device needs.
fn add_tree(rd: &mut Ramdisk, root: &Path, dir: &Path) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("read {}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).with_context(|| format!("stat {}", path.display()))?;
        if meta.is_dir() {
            add_tree(rd, root, &path)?;
            continue;
        }
        let name = path.strip_prefix(root).with_context(|| format!("{} is not under {}", path.display(), root.display()))?;
        let name = name.to_string_lossy().replace('\\', "/");
        // A link goes in as the link it is, so that what follows it finds
        // what the phone's own partition would give it.
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&path).with_context(|| format!("read link {}", path.display()))?;
            rd.link(&name, &target.to_string_lossy().replace('\\', "/"))?;
            continue;
        }
        let mode = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o7777
            }
            #[cfg(not(unix))]
            {
                // A host that keeps no Unix mode still has to part a program
                // from a plain file, or a program arrives that cannot be
                // started at all. Under bin a file is a program.
                if name.starts_with("system/bin/") || name.contains("/bin/") { 0o755 } else { 0o644 }
            }
        };
        let data = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        rd.put(&name, mode as u32, data)?;
    }
    Ok(())
}

/// The size of the partition `stock` fills: all of it, as the phone and a
/// full update package hold it, which its AVB footer ends.
fn partition_size(stock: &Path) -> Result<usize> {
    let mut file = File::open(stock).with_context(|| format!("open {}", stock.display()))?;
    let size = file.metadata().with_context(|| format!("stat {}", stock.display()))?.len();
    let mut magic = [0u8; 4];
    if size >= 64 {
        file.seek(SeekFrom::Start(size - 64)).with_context(|| format!("seek in {}", stock.display()))?;
        file.read_exact(&mut magic).with_context(|| format!("read {}", stock.display()))?;
    }
    // 老机型的 fastboot 包只放裁掉尾部填充的镜像：没有 AVB 尾，镜像本身即整块分区内容，
    // 就按它的大小当分区大小（写回时照样补上自己的尾）。
    if &magic != b"AVBf" {
        eprintln!("{} 没有 AVB 尾，按镜像自身大小当分区大小", stock.display());
    }
    Ok(usize::try_from(size)?)
}

/// What a recovery image says about the build it is: the version and patch
/// levels of its own ramdisk's system and vendor partition, which are older
/// than those installed beside it whenever the phone has taken an update.
/// The phone's secure services read these to tell the secure world which
/// build is running, and keys the installed system made are refused when
/// they say the wrong one, so they are left out here for the recovery to
/// fill in from the installed system once it has that mounted.
const BUILD_VERSION: [&str; 3] = ["ro.build.version.release", "ro.build.version.security_patch", "ro.vendor.build.security_patch"];

/// The scheduling profiles a recovery's programs look up by name. A
/// recovery's cgroup setup mounts no controllers, so of all a system's
/// profiles do, only the timer slack applies here.
const TASK_PROFILES: &[u8] = include_bytes!("task_profiles.json");

/// The init rules that give the USB port file transfer beside adb, which a
/// stock recovery does not offer.
const MTP_RC: &[u8] = include_bytes!("mtp.rc");

/// Reduces a `vendor_boot` recovery ramdisk to the overlay entries needed for
/// `fastboot boot`, keeping boot image size well below bootloader limits while
/// letting unchanged stock files come from the device's `vendor_boot` partition.
fn vendor_boot_overlay(rd: &mut Ramdisk) -> Result<()> {
    neutralize_force_normal_boot(rd)?;
    rd.entries.retain(|e| {
        e.is_dir()
            || e.name.starts_with("aweyuki/")
            || e.name == paths::RECOVERY
            || paths::COMMANDS.contains(&e.name.as_str())
            || matches!(
                e.name.as_str(),
                paths::TASK_PROFILES
                    | paths::MTP_RC
                    | paths::PROP_DEFAULT
                    | paths::SEPOLICY
                    | "system/bin/init"
                    | "init"
                    | "system/bin/adbd"
            )
    });
    Ok(())
}

/// Neutralizes `force_normal_boot` checks inside init binaries of a
/// `fastboot boot` overlay built from `vendor_boot`, where the bootloader
/// injects `androidboot.force_normal_boot=1`.
fn neutralize_force_normal_boot(rd: &mut Ramdisk) -> Result<()> {
    const FROM: &[u8] = b"force_normal_boot";
    const TO: &[u8] = b"force_norma1_boot";
    for path in ["system/bin/init", "init"] {
        let Some(entry) = rd.find(path) else { continue };
        if !entry.data.windows(FROM.len()).any(|w| w == FROM) {
            continue;
        }
        let mut data = entry.data.clone();
        let mut i = 0;
        while i + FROM.len() <= data.len() {
            if &data[i..i + FROM.len()] == FROM {
                data[i..i + TO.len()].copy_from_slice(TO);
                i += TO.len();
            } else {
                i += 1;
            }
        }
        rd.replace(path, data)?;
    }
    Ok(())
}

/// A property file without the lines that set any of `names`.
fn without(props: &[u8], names: &[&str]) -> Vec<u8> {
    let mut out = Vec::with_capacity(props.len());
    for line in props.split_inclusive(|b| *b == b'\n') {
        let key = line.split(|b| *b == b'=').next().unwrap_or_default();
        if !names.iter().any(|n| n.as_bytes() == key) {
            out.extend_from_slice(line);
        }
    }
    out
}

/// Write `bytes`, the image `img` makes, to `out`.
fn write(out: &Path, img: &Image, bytes: &[u8]) -> Result<()> {
    std::fs::write(out, bytes).with_context(|| format!("write {}", out.display()))?;
    println!(
        "wrote {} ({} bytes kernel, {} bytes ramdisk, {} bytes in all)",
        out.display(),
        img.kernel_len(),
        img.ramdisk().len(),
        bytes.len()
    );
    Ok(())
}

fn list(image: &Path) -> Result<()> {
    let img = Image::read(image)?;
    let (extra, info) = match &img {
        Image::Boot(b) => (format!("kernel {} bytes", b.kernel.len()), format!("{:?}", b.header.osversionpatch)),
        Image::Vendor(v) => (
            format!("dtb {} bytes", v.dtb.len()),
            String::from_utf8_lossy(&v.header.board_name).trim_end_matches('\0').to_string(),
        ),
    };
    println!(
        "header v{}  {extra}  ramdisk {} bytes  {info}",
        img.header_version(),
        img.ramdisk().len(),
    );
    if img.ramdisk().is_empty() {
        return Ok(());
    }
    let rd = Ramdisk::decode(img.ramdisk())?;
    for e in &rd.entries {
        println!("{:06o} {:>5}:{:<5} {:>10}  {}", e.mode, e.uid, e.gid, e.data.len(), e.name);
    }
    println!("{} entries", rd.entries.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_stock_without_a_service_directory_gets_the_disabled_fallback() {
        let mut old = Ramdisk { entries: Vec::new() };
        add_service_bootstrap(&mut old).unwrap();
        assert!(old.find("system/etc/init/aweyuki-binder.rc").is_some());
        let service = &old.find("system/etc/init/aweyuki-servicemanager.rc").unwrap().data;
        assert!(std::str::from_utf8(service).unwrap().lines().any(|line| line.trim() == "disabled"));
        let mut current = Ramdisk { entries: Vec::new() };
        current.add("system/bin/servicemanager", 0o755, Vec::new()).unwrap();
        add_service_bootstrap(&mut current).unwrap();
        assert!(current.find("system/etc/init/aweyuki-servicemanager.rc").is_none());
        assert!(current.find("system/etc/init/aweyuki-binder.rc").is_none());
    }

    #[test]
    fn the_lines_that_set_a_name_are_the_only_ones_left_out() {
        let props = b"ro.build.id=TQ\nro.build.version.release=13\nro.build.version.release_or_codename=13\nro.product.name=ishtar\n\
ro.vendor.build.security_patch=2026-10-01\nro.vendor.build.security_patch_level=1\n";
        let out = without(props, &BUILD_VERSION);
        let text = String::from_utf8(out).expect("property files are text");
        assert!(!text.contains("ro.build.version.release=13"));
        assert!(!text.contains("ro.vendor.build.security_patch=2026-10-01"), "the vendor partition's patch level is left out too");
        assert!(text.contains("ro.build.version.release_or_codename=13"), "a longer name is left alone");
        assert!(text.contains("ro.vendor.build.security_patch_level=1"), "a longer name is left alone");
        assert!(text.contains("ro.build.id=TQ") && text.contains("ro.product.name=ishtar"));
    }

    #[test]
    fn the_profiles_name_all_the_recovery_asks_for() {
        let profiles: serde_json::Value = serde_json::from_slice(TASK_PROFILES).expect("the profiles are JSON");
        let names = |key: &str| -> Vec<String> {
            profiles[key].as_array().expect("a list").iter().map(|p| p["Name"].as_str().expect("a name").to_string()).collect()
        };
        let (plain, aggregate) = (names("Profiles"), names("AggregateProfiles"));
        // What libprocessgroup asks for when a program sets its scheduling
        // policy, and what the recovery's own init scripts give logd.
        let asked = [
            "SCHED_SP_DEFAULT",
            "SCHED_SP_BACKGROUND",
            "SCHED_SP_FOREGROUND",
            "SCHED_SP_TOP_APP",
            "SCHED_SP_SYSTEM",
            "SCHED_SP_RT_APP",
            "CPUSET_SP_DEFAULT",
            "CPUSET_SP_BACKGROUND",
            "CPUSET_SP_FOREGROUND",
            "CPUSET_SP_TOP_APP",
            "CPUSET_SP_SYSTEM",
            "CPUSET_SP_RESTRICTED",
            "BlkIOBackground",
            "BlkIOForeground",
            "ServiceCapacityLow",
        ];
        for name in asked {
            assert!(plain.iter().chain(&aggregate).any(|n| n == name), "{name} is missing");
        }
        for a in profiles["AggregateProfiles"].as_array().expect("a list") {
            for part in a["Profiles"].as_array().expect("a list") {
                let part = part.as_str().expect("a name");
                assert!(plain.iter().any(|n| n == part), "{} is made of {part}, which is not a profile", a["Name"]);
            }
        }
    }

    #[test]
    fn the_partition_is_as_large_as_the_stock_image_or_its_footer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovery.img");
        let mut whole = vec![0u8; 8192];
        whole[8192 - 64..8192 - 60].copy_from_slice(b"AVBf");
        std::fs::write(&path, &whole).unwrap();
        assert_eq!(partition_size(&path).unwrap(), 8192);
        std::fs::write(&path, &whole[..8000]).unwrap();
        assert_eq!(partition_size(&path).unwrap(), 8000, "a trimmed image is the whole of its partition");
        std::fs::write(&path, b"AVBf").unwrap();
        assert_eq!(partition_size(&path).unwrap(), 4, "too short to end in a footer, so the whole file counts");
    }

    #[test]
    fn vendor_boot_image_reports_vendor_boot_partition_and_packs_footer() {
        let mut rd = Ramdisk { entries: Vec::new() };
        rd.add("first_stage_ramdisk/fstab", 0o644, b"test\n".to_vec()).unwrap();
        let ramdisk = rd.encode().unwrap();
        let mut raw = vec![0u8; 4096];
        raw[0..8].copy_from_slice(b"VNDRBOOT");
        raw[8..12].copy_from_slice(&3u32.to_le_bytes());
        raw[12..16].copy_from_slice(&4096u32.to_le_bytes());
        raw[24..28].copy_from_slice(&(ramdisk.len() as u32).to_le_bytes());
        raw[2096..2100].copy_from_slice(&2112u32.to_le_bytes());
        raw[2100..2104].copy_from_slice(&3u32.to_le_bytes());
        raw.extend_from_slice(&ramdisk);
        raw.resize(raw.len().div_ceil(4096) * 4096, 0);
        raw.extend_from_slice(b"fdt");
        raw.resize(raw.len().div_ceil(4096) * 4096, 0);

        let img = Image::parse(&raw).unwrap();
        assert_eq!(img.partition_name(), "vendor_boot");
        let bytes = img.to_bytes().unwrap();
        let footed = avb::footed(&bytes, img.partition_name(), 65536, &Sha256::digest(&bytes), 0).unwrap();
        assert_eq!(footed.len(), 65536);
        assert_eq!(&footed[65536 - 64..65536 - 60], b"AVBf");
        assert!(footed.windows(b"vendor_boot".len()).any(|w| w == b"vendor_boot"));
    }

    #[test]
    fn a_file_without_a_last_newline_keeps_its_last_line() {
        let out = without(b"a=1\nro.build.version.release=13", &BUILD_VERSION);
        assert_eq!(out, b"a=1\n");
        let kept = without(b"a=1\nb=2", &BUILD_VERSION);
        assert_eq!(kept, b"a=1\nb=2");
    }

    #[test]
    fn neutralizes_force_normal_boot_preserving_length() {
        let mut rd = Ramdisk { entries: Vec::new() };
        rd.add("system/bin/init", 0o755, b"\0androidboot.force_normal_boot=1\0ro.boot.force_normal_boot\0".to_vec()).unwrap();
        rd.add("system/bin/fastbootd", 0o755, b"stock".to_vec()).unwrap();
        rd.add("aweyuki/device.toml", 0o644, b"cfg".to_vec()).unwrap();
        rd.add("sepolicy", 0o644, b"pol".to_vec()).unwrap();
        vendor_boot_overlay(&mut rd).unwrap();
        let data = &rd.find("system/bin/init").unwrap().data;
        assert_eq!(data, b"\0androidboot.force_norma1_boot=1\0ro.boot.force_norma1_boot\0");
        assert!(rd.find("aweyuki/device.toml").is_some());
        assert!(rd.find("sepolicy").is_some());
        assert!(rd.find("system/bin/fastbootd").is_none());
    }
}
