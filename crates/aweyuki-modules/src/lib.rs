use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub mod modprobe;

/// Where a module source's files are in the recovery: the vendor_boot
/// ramdisk's modules under /lib/modules, the vendor_dlkm and vendor
/// partitions where they are mounted, and the kernel's own modules in
/// system_dlkm, either flattened or under `lib/modules/<kver>`.
pub fn source_dir(source: &str) -> Result<PathBuf> {
    Ok(match source {
        "vendor_boot" => PathBuf::from("/lib/modules"),
        "vendor_dlkm" => PathBuf::from("/vendor_dlkm/lib/modules"),
        "vendor" => PathBuf::from("/vendor/lib/modules"),
        "system_dlkm" => system_dlkm_dir(Path::new("/system_dlkm")),
        _ => bail!("unknown module source {source:?}"),
    })
}

fn system_dlkm_dir(root: &Path) -> PathBuf {
    let flattened = root.join("flatten/lib/modules");
    if flattened.is_dir() {
        return flattened;
    }
    let lib_modules = root.join("lib/modules");
    if lib_modules.join("modules.dep").is_file() {
        return lib_modules;
    }
    if let Ok(rd) = fs::read_dir(&lib_modules) {
        let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        children.sort();
        if let Some(found) = children.into_iter().find(|p| p.join("modules.dep").is_file()) {
            return found;
        }
    }
    flattened
}

/// What became of the modules [`load`] was given.
#[derive(Debug, Default)]
pub struct Loaded {
    /// The modules the kernel took, dependencies first.
    pub taken: Vec<PathBuf>,
    /// The ones it would not take, with what it said. A phone's own
    /// modules.load names the drivers of both chip revisions of a part,
    /// only one of which binds to the one fitted; init takes the one that
    /// refuses as a line in its log and goes on to the next, and so does
    /// this, or a recovery would leave a phone that names two drivers
    /// without the one that works.
    pub refused: Vec<(PathBuf, String)>,
}

/// Load `names` (module names without `.ko`) with their dependencies. Each
/// comes from the first of `dirs` that holds it, and its dependencies from
/// whichever directory holds them: a phone keeps one driver in the vendor
/// partition and the parts of the kernel it is built on in the ramdisk, so a
/// single directory holds neither the whole of a driver nor everything it
/// needs. A module the kernel already has counts as loaded.
pub fn load(dirs: &[PathBuf], names: &[String]) -> Result<Loaded> {
    let mut out = Loaded::default();
    let mut done = BTreeSet::new();
    for name in names {
        let file = format!("{name}.ko");
        let Some(dir) = dirs.iter().find(|d| d.join(&file).is_file() || find_file(d, &file).is_some()) else { continue };
        let graph = parse_dep(dir)?;
        for m in graph.load_order(std::slice::from_ref(&file)) {
            if !done.insert(m.clone()) {
                continue;
            }
            // The graph knows where the module it named lists its own parts,
            // which is not always where this one came from.
            let path = graph.resolve_path(&m).or_else(|| elsewhere(dirs, &m));
            let path = path.with_context(|| format!("{m} is listed in {}/modules.dep but is in no source", dir.display()))?;
            match insmod(&path, "") {
                Ok(()) => out.taken.push(path),
                Err(e) => out.refused.push((path, format!("{e:#}"))),
            }
        }
    }
    Ok(out)
}

/// A module file in any of `dirs`, for one a directory's own graph names but
/// does not hold.
fn elsewhere(dirs: &[PathBuf], file: &str) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(file)).find(|p| p.is_file())
}

/// A `modules.dep` graph: each module file mapped to the module files it
/// depends on. Keys and values are reduced to bare file names so the graph is
/// independent of where the modules were sourced from (GKI devices keep them
/// in several places: vendor_boot ramdisk, vendor_dlkm, vendor).
#[derive(Debug, Default)]
pub struct ModuleGraph {
    pub base: PathBuf,
    pub deps: BTreeMap<String, Vec<String>>,
}

pub fn parse_dep(base: impl AsRef<Path>) -> Result<ModuleGraph> {
    let base = base.as_ref().to_path_buf();
    let dep_path = base.join("modules.dep");
    let text = fs::read_to_string(&dep_path)
        .with_context(|| format!("read {}", dep_path.display()))?;
    let mut deps = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once(':') else {
            continue;
        };
        let name = basename(lhs.trim());
        let ds = rhs.split_whitespace().map(basename).collect();
        deps.insert(name, ds);
    }
    Ok(ModuleGraph { base, deps })
}

fn basename(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

impl ModuleGraph {
    /// Topologically ordered load list. With an empty `requested`, every module
    /// in the graph is scheduled; otherwise only the requested modules and
    /// their transitive dependencies, dependencies first.
    pub fn load_order(&self, requested: &[String]) -> Vec<String> {
        let mut order = Vec::new();
        let mut seen = BTreeSet::new();
        let list: Vec<String> = if requested.is_empty() {
            self.deps.keys().cloned().collect()
        } else {
            requested.to_vec()
        };
        for m in list {
            self.visit(&m, &mut seen, &mut order);
        }
        order
    }

    fn visit(&self, m: &str, seen: &mut BTreeSet<String>, order: &mut Vec<String>) {
        if !seen.insert(m.to_string()) {
            return;
        }
        if let Some(ds) = self.deps.get(m) {
            for d in ds {
                self.visit(d, seen, order);
            }
        }
        order.push(m.to_string());
    }

    pub fn resolve_path(&self, module: &str) -> Option<PathBuf> {
        let direct = self.base.join(module);
        if direct.exists() {
            return Some(direct);
        }
        find_file(&self.base, module)
    }
}

fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let rd = fs::read_dir(dir).ok()?;
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_file(&p, name) {
                return Some(f);
            }
        } else if p.file_name().map(|s| s == name).unwrap_or(false) {
            return Some(p);
        }
    }
    None
}

/// Hand the open module `file`, whose path is `path`, to the kernel with the
/// settings `params`.
#[cfg(target_os = "android")]
fn finit_module(file: &fs::File, path: &Path, params: &str) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // The phone's modules in vendor_dlkm are built with a different compiler
    // stamp than the recovery kernel -- 6.6.57 where the kernel is 6.6.118 --
    // and this kernel has no CONFIG_MODULE_FORCE_LOAD, so the
    // MODULE_INIT_IGNORE_* flags mean nothing to it. The phone's own init
    // loads them all the same, and /proc/modules marks them (O).
    //
    // init_module is the call that does load them: the toybox insmod on this
    // phone uses it, and loading the touchscreen's drivers through it
    // succeeded where finit_module answered ENOEXEC. It takes the module's
    // bytes rather than the open file; finit_module stays as the fallback for
    // a module it might take and this one refuse.
    let bytes = fs::read(path).map_err(|e| std::io::Error::new(e.kind(), format!("read {}: {e}", path.display())))?;
    let cparams = std::ffi::CString::new(params)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let rc = unsafe { libc::syscall(libc::SYS_init_module, bytes.as_ptr(), bytes.len(), cparams.as_ptr()) };
    if rc == 0 {
        return Ok(());
    }
    let first = std::io::Error::last_os_error();
    if first.raw_os_error() == Some(libc::EEXIST) {
        return Ok(());
    }
    let rc = unsafe { libc::syscall(libc::SYS_finit_module, file.as_raw_fd(), cparams.as_ptr(), 0 as libc::c_int) };
    if rc != 0 {
        let second = std::io::Error::last_os_error();
        if second.raw_os_error() == Some(libc::EEXIST) {
            return Ok(());
        }
        return Err(std::io::Error::new(
            second.kind(),
            format!("load {} (init_module said {first}, finit_module said otherwise)", path.display()),
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
fn finit_module(_file: &fs::File, _path: &Path, _params: &str) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "modules are loaded only on the phone"))
}

pub fn insmod(path: impl AsRef<Path>, params: &str) -> Result<()> {
    let path = path.as_ref();
    let f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    match finit_module(&f, path, params) {
        Ok(()) => Ok(()),
        // Already loaded is success for our purposes.
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Ok(()),
        Err(e) => Err(e).with_context(|| format!("finit_module {}", path.display())),
    }
}

/// Take `names` out of the kernel again, the last loaded first: a module does
/// not go while another is built on it. A module the kernel does not have is
/// not an error, as two starts of the recovery service share one kernel and
/// the driver is only taken out once. Returns the modules that came out.
pub fn unload(names: &[String]) -> Result<Vec<String>> {
    let mut gone = Vec::new();
    for name in names.iter().rev() {
        if removed(name)? {
            gone.push(name.clone());
        }
    }
    Ok(gone)
}

/// Have the kernel drop the module `name`.
#[cfg(target_os = "android")]
fn removed(name: &str) -> Result<bool> {
    let cname = std::ffi::CString::new(name).map_err(|e| anyhow::anyhow!("{name} is no module's name: {e}"))?;
    // Not waited on: a module still in use then answers at once instead of
    // holding the caller until its user lets go, which is a recovery that
    // never restarts.
    let rc = unsafe { libc::syscall(libc::SYS_delete_module, cname.as_ptr(), libc::O_NONBLOCK as libc::c_int) };
    if rc == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ENOENT) {
        return Ok(false);
    }
    Err(anyhow::anyhow!("{name} is still in the kernel: {e}"))
}

#[cfg(not(target_os = "android"))]
fn removed(_name: &str) -> Result<bool> {
    bail!("modules are loaded only on the phone")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_dependencies_first() {
        let mut deps = BTreeMap::new();
        deps.insert("a.ko".to_string(), vec!["b.ko".to_string()]);
        deps.insert("b.ko".to_string(), vec!["c.ko".to_string()]);
        deps.insert("c.ko".to_string(), vec![]);
        let g = ModuleGraph { base: PathBuf::new(), deps };
        let order = g.load_order(&["a.ko".to_string()]);
        assert_eq!(order, vec!["c.ko", "b.ko", "a.ko"]);
    }

    #[test]
    fn strips_paths_to_basenames() {
        assert_eq!(basename("kernel/drivers/foo/bar.ko"), "bar.ko");
    }

    #[test]
    fn system_dlkm_prefers_flattened_then_versioned_modules() {
        let base = std::env::temp_dir().join(format!("aweyuki-mod-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        // Versioned GKI layout without flatten/
        let ver_dir = base.join("v/lib/modules/6.1.157-android14-11");
        fs::create_dir_all(&ver_dir).unwrap();
        fs::write(ver_dir.join("modules.dep"), "kernel/net/rfkill/rfkill.ko:\n").unwrap();
        assert_eq!(system_dlkm_dir(&base.join("v")), ver_dir);

        // Flattened layout takes precedence when present
        let flat = base.join("f/flatten/lib/modules");
        fs::create_dir_all(&flat).unwrap();
        assert_eq!(system_dlkm_dir(&base.join("f")), flat);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn finds_nested_module_paths() {
        let base = std::env::temp_dir().join(format!("aweyuki-mod-nested-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let nested = base.join("kernel/net/rfkill");
        fs::create_dir_all(&nested).unwrap();
        let ko = nested.join("rfkill.ko");
        fs::write(&ko, b"").unwrap();
        fs::write(base.join("modules.dep"), "kernel/net/rfkill/rfkill.ko:\n").unwrap();

        assert!(find_file(&base, "rfkill.ko").is_some());
        let g = parse_dep(&base).unwrap();
        assert_eq!(g.resolve_path("rfkill.ko"), Some(ko));

        let _ = fs::remove_dir_all(&base);
    }
}
