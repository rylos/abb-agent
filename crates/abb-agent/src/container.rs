//! Running in a container. The image says so with `ABB_AGENT_CONTAINER=1`: nothing is guessed,
//! and without the variable the agent does nothing differently.
//!
//! What is mounted in a container is not what is mounted on the host. With the host's /proc
//! mounted at /host/proc the agent reads the host's mount table, and opens the host's paths from
//! threads that join the host's mount namespace ([`on_host`]). It takes both or neither: names
//! from one place and files from another would freeze or restore the wrong thing.

use crate::backup::Selection;
use crate::disk::{self, Mount};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const VAR: &str = "ABB_AGENT_CONTAINER";

/// The host's /proc in the container. Through /proc/1/root it leads to the host's files too,
/// read-only or not.
const HOST_PROC: &str = "/host/proc";

/// The agent runs in a container.
pub fn inside() -> bool {
    static INSIDE: OnceLock<bool> = OnceLock::new();
    *INSIDE.get_or_init(|| is_set(std::env::var_os(VAR).as_deref()))
}

fn is_set(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0")
}

/// The host's mount namespace.
struct Host {
    ns: File,
}

impl Host {
    fn open(proc: &Path) -> Result<Host, String> {
        if !is_procfs(proc) {
            return Err(format!("the host's /proc is not mounted at {}", proc.display()));
        }
        let err = |what: &str, e: io::Error| format!("{}/1/{what}: {e}", proc.display());
        let table = fs::read_to_string(proc.join("1/mountinfo")).map_err(|e| err("mountinfo", e))?;
        if !disk::parse_mountinfo(&table).iter().any(|m| m.target == "/") {
            return Err("the host's mount table has no /".into());
        }
        // Not in every container: it takes CAP_SYS_PTRACE, CAP_SYS_ADMIN and CAP_SYS_CHROOT, and
        // no AppArmor profile in the way.
        let host = Host { ns: File::open(proc.join("1/ns/mnt")).map_err(|e| err("ns/mnt", e))? };
        let id = |m: fs::Metadata| (m.dev(), m.ino());
        let joined = host.enter(|| fs::metadata("/")).map(id).map_err(|e| format!("joining the host's mount namespace: {e}"))?;
        // The table is relative to the root of process 1.
        let root = fs::metadata(proc.join("1/root/.")).map(id).map_err(|e| err("root", e))?;
        if joined != root {
            return Err("process 1 of the host has a root of its own".into());
        }
        Ok(host)
    }

    fn enter<T: Send>(&self, f: impl FnOnce() -> io::Result<T> + Send) -> io::Result<T> {
        let cvt = |r: libc::c_int| if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) };
        std::thread::scope(|s| {
            let t = std::thread::Builder::new().spawn_scoped(s, || {
                // A thread shares its root and working directory with the others until it says
                // otherwise, and cannot change namespace before.
                cvt(unsafe { libc::unshare(libc::CLONE_FS) })?;
                cvt(unsafe { libc::setns(self.ns.as_raw_fd(), libc::CLONE_NEWNS) })?;
                f()
            })?;
            t.join().unwrap_or_else(|p| std::panic::resume_unwind(p))
        })
    }
}

fn is_procfs(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    unsafe { libc::statfs(c.as_ptr(), &mut st) == 0 && st.f_type == libc::PROC_SUPER_MAGIC }
}

fn host() -> Option<&'static Host> {
    static HOST: OnceLock<Option<Host>> = OnceLock::new();
    HOST.get_or_init(|| {
        let proc = Path::new(HOST_PROC);
        if !inside() {
            if is_procfs(proc) {
                eprintln!("{HOST_PROC} is mounted but {VAR} is not set: volumes get the names they have in this container");
            }
            return None;
        }
        match Host::open(proc) {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!(
                    "{e}: volumes get the names they have in this container, not the host's, and the system volumes \
                     are not recognised. Mount the host's /proc there (/proc:{HOST_PROC}:ro) in a privileged container"
                );
                None
            }
        }
    })
    .as_ref()
}

/// The agent runs in a container and works with the host's mounts.
pub fn sees_host() -> bool {
    host().is_some()
}

/// Runs `f` where the host's paths are: in a container, in a thread that has joined the host's
/// mount namespace. There a symlink leads where it does on the host, and a mount point of the host
/// cannot be removed or replaced (from the container the kernel would detach it). What `f` opens
/// can be used anywhere. It must not touch the agent's own files (state, configuration, /run):
/// they would be the host's.
pub fn on_host<T: Send>(f: impl FnOnce() -> io::Result<T> + Send) -> io::Result<T> {
    match host() {
        Some(h) => h.enter(f),
        None => f(),
    }
}

/// The mount table that names the volumes: the host's if the agent sees it.
pub fn mountinfo() -> io::Result<String> {
    match host() {
        Some(_) => fs::read_to_string(Path::new(HOST_PROC).join("1/mountinfo")),
        None => fs::read_to_string("/proc/self/mountinfo"),
    }
}

/// Without the host's mounts the volumes have no right names: the container's own / may even be a
/// disk of Docker's.
pub fn blind() -> bool {
    inside() && !sees_host()
}

/// Names of volumes, with the filesystem of each ([`identity`]).
pub type Names = BTreeMap<String, String>;

/// The names the volumes have had in this container, in the state directory.
fn names_file() -> PathBuf {
    Path::new(crate::state::STATE_DIR).join("container-names.json")
}

/// Records the names the volumes have in this container: versions and tasks made while the agent does
/// not see the host's mounts carry them, and they must be known later, when the container may no
/// longer have the mounts they come from. Once the host is seen no more are added.
pub fn remember_names() {
    if !inside() {
        return;
    }
    let old = saved_names();
    if sees_host() && old.is_some() {
        return;
    }
    let mut names = old.clone().unwrap_or_default();
    // A new installation that has seen the host from the start has nothing to remember.
    if (!sees_host() || crate::state::LastRun::load().start > 0)
        && let Ok(own) = disk::own_mounts()
    {
        names.extend(names_from(&own, &identity));
    }
    if old.as_ref() != Some(&names) {
        let json = serde_json::to_vec_pretty(&names).unwrap_or_default();
        let saved = fs::create_dir_all(crate::state::STATE_DIR).and_then(|_| crate::state::write_atomic(&names_file(), &json, 0o644));
        if let Err(e) = saved {
            eprintln!("saving {}: {e}", names_file().display());
        }
    }
}

fn saved_names() -> Option<Names> {
    serde_json::from_slice(&fs::read(names_file()).ok()?).ok()
}

/// The recorded names that mean something else, or nothing, on the host.
pub fn old_names() -> Names {
    match disk::mounts() {
        Ok(host) if sees_host() => not_on_host(saved_names().unwrap_or_default(), &host, &identity),
        _ => Names::new(),
    }
}

/// What tells a mounted filesystem for good, given the source of its mount: its UUID, or without one
/// the source itself. Disks may get other device names at the next boot.
fn identity(source: &str) -> String {
    disk::uuid_of(source).unwrap_or_else(|| source.to_string())
}

/// The name each filesystem gets from the mounts `own` (as `disk::scan` chooses it).
fn names_from(own: &[Mount], id: &dyn Fn(&str) -> String) -> Names {
    let same = |a: &Mount, b: &Mount| a.dev == b.dev || a.source == b.source;
    // An overlay is no volume.
    let volumes: Vec<&Mount> = own.iter().filter(|m| m.source.starts_with('/')).collect();
    volumes
        .iter()
        .filter_map(|m| volumes.iter().filter(|o| same(m, o)).min_by_key(|o| (o.target != "/", o.target.len())))
        .map(|m| (m.target.clone(), id(&m.source)))
        .collect()
}

fn not_on_host(mut names: Names, host: &[Mount], id: &dyn Fn(&str) -> String) -> Names {
    names.retain(|name, fs| !host.iter().any(|h| h.target == *name && id(&h.source) == *fs));
    names
}

/// What a task selects, in terms of the host's mounts. The task may still have the names the volumes
/// had in this container. `true`: something is missing or has to be picked again, the backup is
/// partial.
pub fn selection(sel: Selection) -> (Selection, bool) {
    remember_names();
    if blind() {
        let system = match &sel {
            Selection::WholeDevice => crate::config::get().disks.iter().any(|d| d == "system"),
            Selection::System => true,
            Selection::Custom(list) => list.iter().any(|m| m == "/"),
        };
        if system {
            eprintln!("the system volumes cannot be recognised without the host's mounts: partial backup");
        }
        return (sel, system);
    }
    match (sel, disk::mounts()) {
        (Selection::Custom(list), Ok(host)) if inside() => {
            let (list, renamed) = translate(list, &old_names(), &host, &identity);
            (Selection::Custom(list), renamed)
        }
        (sel, _) => (sel, false),
    }
}

fn translate(list: Vec<String>, old: &Names, host: &[Mount], id: &dyn Fn(&str) -> String) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let mut renamed = false;
    for path in list {
        let name = old
            .get(&path)
            .and_then(|fs| host.iter().filter(|m| m.source.starts_with('/') && id(&m.source) == *fs).map(|m| &m.target).min_by_key(|t| (*t != "/", t.len())));
        match name {
            // Two volumes with this name, and no telling which one was meant: both.
            Some(name) if host.iter().any(|m| m.target == path) => {
                eprintln!("selected volume {path}: also taking {name}, which had this name before ({})", forget("no task means it"));
                out.extend([path, name.clone()]);
            }
            Some(name) => {
                eprintln!("selected volume {path} is now called {name}: pick it again in the console, partial backup until then");
                out.push(name.clone());
                renamed = true;
            }
            None => out.push(path),
        }
    }
    (out, renamed)
}

/// How the user ends what the recorded names cause.
fn forget(when: &str) -> String {
    format!("once {when}, replace the content of {} with {{}}", names_file().display())
}

/// Something that must stay writable while the agent works is on the filesystem with device number
/// `dev`, besides what the agent's own paths tell: one of the `live` paths on the host, the
/// container's own files, or whatever else the container has only a part of (the runtime's files and
/// the log beside them, volumes, the host's os-release).
pub fn keeps_files_on(dev: u64, live: &[&str]) -> bool {
    if !inside() {
        return false;
    }
    let Ok(own) = disk::own_mounts() else { return true };
    if has_part_of(&own, dev) {
        return true;
    }
    sees_host()
        && live.iter().map(PathBuf::from).chain(upper_dir(&own)).any(|p| match on_host(|| fs::metadata(&p)) {
            Ok(m) => m.dev() == dev,
            // It cannot be told: no risk taken.
            Err(e) => e.kind() != io::ErrorKind::NotFound,
        })
}

/// Only a part of the filesystem `dev` is mounted: a file or a folder of it.
fn has_part_of(own: &[Mount], dev: u64) -> bool {
    let dev = format!("{}:{}", libc::major(dev), libc::minor(dev));
    own.iter().any(|m| m.root != "/" && m.dev == dev)
}

/// Where, on the host, the runtime keeps what the container writes.
fn upper_dir(own: &[Mount]) -> Option<PathBuf> {
    let root = own.iter().rev().find(|m| m.target == "/")?;
    root.super_options.split(',').find_map(|o| o.strip_prefix("upperdir=")).map(PathBuf::from)
}

/// Why files cannot be restored onto the device from the portal, if they cannot.
pub fn restore_refusal() -> Option<&'static str> {
    blind().then_some("the agent runs in a container and does not see the host's files: nothing is restored, use Download in the portal")
}

/// The old name under which `path` lies, if any: a version made with it means another place, and the
/// request does not say which version it comes from. A file with that very name (the host's own
/// /etc/hosts) is not concerned, a folder in its place is.
pub fn under_old_name<'a>(path: &Path, dir: bool, old: &'a Names) -> Option<&'a str> {
    old.keys().find(|n| path.starts_with(n) && (dir || path != Path::new(n))).map(String::as_str)
}

pub fn old_name_error(name: &str) -> String {
    let elsewhere = if name == "/" { "use Download" } else { "use Download, or restore to another folder" };
    format!(
        "not restored, {name} was the name of another volume before the agent saw the host's mounts: {elsewhere}; {}",
        forget("no version from then is left")
    )
}

/// Why no backup can be made with this configuration, if none can: `exclude_subvolumes` is set in
/// a container. The subvolumes left out do not exist in a restored system; on a host
/// abb-agent-fixup.service recreates them early at boot, in a container nothing does.
pub fn refusal() -> Option<String> {
    refuses(inside(), &crate::config::get().btrfs.exclude_subvolumes)
}

fn refuses(inside: bool, exclude: &[String]) -> Option<String> {
    (inside && !exclude.is_empty()).then(|| {
        format!(
            "exclude_subvolumes is set, which does not work in a container: nothing would recreate those subvolumes \
             after a restore, and the restored system may not boot. Remove it from {} and restart the container (they \
             are then backed up), or run the agent on the host",
            crate::config::path()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_variable_says_it_is_a_container() {
        let set = |v: &str| is_set(Some(OsStr::new(v)));
        assert!(set("1") && set("true"));
        assert!(!set("") && !set("0") && !is_set(None));
    }

    #[test]
    fn excluded_subvolumes_are_refused_only_in_a_container() {
        let games = ["@games".to_string()];
        let why = refuses(true, &games).unwrap();
        assert!(why.contains("exclude_subvolumes") && why.contains("Remove it") && why.contains("on the host"), "{why}");
        assert_eq!(refuses(true, &[]), None);
        assert_eq!(refuses(false, &games), None);
        assert_eq!(refuses(false, &[]), None);
    }

    /// A container's mount table: the host's root btrfs and an ext seen through Docker's files, an ext
    /// mounted whole, a volume under another name.
    const OWN: &str = "\
500 400 0:55 / / rw,relatime - overlay overlay rw,lowerdir=/x/l/A,upperdir=/var/lib/docker/overlay2/ab/diff,workdir=/x/w
501 500 0:6 / /dev rw - devtmpfs udev rw
506 500 0:31 /@/var/lib/docker/containers/ab/resolv.conf /etc/resolv.conf rw - btrfs /dev/sda2 rw,subvol=/@
502 500 0:31 /@/var/lib/docker/containers/ab/hosts /etc/hosts rw - btrfs /dev/sda2 rw,subvol=/@
503 500 8:3 / /mnt/data ro,relatime - ext4 /dev/sda3 rw
504 500 8:4 /usr/lib/os-release /usr/lib/os-release ro - ext4 /dev/sda4 rw
505 500 8:5 / /data rw - ext4 /dev/sda5 rw
";
    const HOST: &str = "\
22 1 0:31 /@ / rw,relatime shared:1 - btrfs /dev/sda2 rw,subvol=/@
23 22 0:32 /@home /home rw - btrfs /dev/sda2 rw,subvol=/@home
24 22 8:1 / /boot/efi rw - vfat /dev/sda1 rw
25 22 8:3 / /mnt/data rw - ext4 /dev/sda3 rw
26 22 8:5 / /srv/files rw - ext4 /dev/sda5 rw
27 22 8:6 / /data rw - ext4 /dev/sda6 rw
28 22 0:55 / /var/lib/docker/overlay2/ab/merged rw - overlay overlay rw
";

    fn table(t: &str) -> Vec<Mount> {
        disk::parse_mountinfo(t)
    }

    fn names(l: &[(&str, &str)]) -> Names {
        l.iter().map(|(n, s)| (n.to_string(), s.to_string())).collect()
    }

    /// Filesystems named after their devices in the fixtures.
    fn id(source: &str) -> String {
        source.replace("/dev/sd", "fs-")
    }

    #[test]
    fn names_of_the_container_that_the_host_does_not_have() {
        let own = names_from(&table(OWN), &id);
        // One for each filesystem; the overlay is none.
        assert_eq!(
            own,
            names(&[("/data", "fs-a5"), ("/etc/hosts", "fs-a2"), ("/mnt/data", "fs-a3"), ("/usr/lib/os-release", "fs-a4")])
        );
        // /mnt/data is the same volume there, /data another one.
        let old = not_on_host(own.clone(), &table(HOST), &id);
        assert_eq!(old.keys().collect::<Vec<_>>(), ["/data", "/etc/hosts", "/usr/lib/os-release"]);
        // After a reboot the disk is sdb and another one is sda: the same volumes, the same names.
        let moved = HOST.replace("/dev/sda", "/dev/sdb");
        let id = |s: &str| s.replace("/dev/sdb", "fs-a").replace("/dev/sda", "fs-other");
        assert_eq!(not_on_host(own, &table(&moved), &id), old);
        assert_eq!(translate(vec!["/etc/hosts".into(), "/mnt/data".into()], &old, &table(&moved), &id), (vec!["/".into(), "/mnt/data".into()], true));
    }

    #[test]
    fn selections_made_with_the_names_of_the_container() {
        let old = not_on_host(names_from(&table(OWN), &id), &table(HOST), &id);
        let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let sel = |l: &[&str], old: &Names| translate(v(l), old, &table(HOST), &id);
        // The root btrfs was called after a file of Docker's.
        assert_eq!(sel(&["/etc/hosts"], &old), (v(&["/"]), true));
        // Same volume under the same name, and names that only the host has.
        assert_eq!(sel(&["/mnt/data", "/home", "/"], &old), (v(&["/mnt/data", "/home", "/"]), false));
        // Two volumes have been called /data: none is dropped, until the user says so.
        assert_eq!(sel(&["/data"], &old), (v(&["/data", "/srv/files"]), false));
        assert_eq!(sel(&["/data"], &Names::new()), (v(&["/data"]), false));
        // Docker's btrfs driver: only a task that may be older than the host's names takes its disk.
        assert_eq!(sel(&["/"], &names(&[("/", "fs-a5")])), (v(&["/", "/srv/files"]), false));
        assert_eq!(sel(&["/"], &Names::new()), (v(&["/"]), false));
        // Not mounted on the host, or gone: left for the backup to report as not found.
        assert_eq!(sel(&["/usr/lib/os-release", "/gone"], &old), (v(&["/usr/lib/os-release", "/gone"]), false));
        // Outside a container nothing is looked at.
        let custom = Selection::Custom(v(&["/etc/hosts"]));
        assert_eq!(selection(custom.clone()), (custom, false));
        assert_eq!(selection(Selection::System), (Selection::System, false));
    }

    #[test]
    fn old_names_are_not_taken_for_paths_of_the_host() {
        let old = names(&[("/data", "/dev/sda5"), ("/etc/hosts", "/dev/sda2")]);
        let under = |p: &str, dir: bool| under_old_name(Path::new(p), dir, &old);
        assert_eq!(under("/etc/hosts/home/u/f", false), Some("/etc/hosts"));
        assert_eq!(under("/data/x", false), Some("/data"));
        // The host's own file, but never a folder in its place.
        assert_eq!(under("/etc/hosts", false), None);
        assert_eq!(under("/etc/hosts", true), Some("/etc/hosts"));
        assert_eq!(under("/etc/hostsfile", false), None);
        assert_eq!(under("/mnt/data/x", false), None);
        // Docker's btrfs driver: its disk was "/", no path is safe until the user says so.
        assert_eq!(under_old_name(Path::new("/home/x"), false, &names(&[("/", "/dev/sda5")])), Some("/"));
        assert!(!old_name_error("/").contains("another folder") && old_name_error("/data").contains("another folder"));
    }

    #[test]
    fn what_the_container_has_a_part_of_is_not_frozen_for_long() {
        let own = table(OWN);
        assert!(has_part_of(&own, libc::makedev(8, 4)), "the host's root, by its os-release");
        assert!(!has_part_of(&own, libc::makedev(8, 3)), "a volume mounted whole");
        assert!(!has_part_of(&own, libc::makedev(8, 9)));
        assert_eq!(upper_dir(&own), Some(PathBuf::from("/var/lib/docker/overlay2/ab/diff")));
        assert_eq!(upper_dir(&table(HOST)), None);
        assert!(!keeps_files_on(libc::makedev(8, 4), &["/"]), "outside a container");
    }

    #[test]
    fn outside_a_container_paths_are_the_agents_own() {
        assert!(!inside() && !sees_host() && restore_refusal().is_none());
        assert_eq!(on_host(|| fs::metadata("/")).unwrap().ino(), fs::metadata("/").unwrap().ino());
        assert_eq!(on_host::<()>(|| Err(io::ErrorKind::NotFound.into())).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(mountinfo().unwrap().lines().count(), fs::read_to_string("/proc/self/mountinfo").unwrap().lines().count());
    }

    #[test]
    fn an_incomplete_view_of_the_host_is_none() {
        assert!(Host::open(Path::new("/nonexistent")).is_err_and(|e| e.contains("not mounted")));
        assert!(Host::open(Path::new("/tmp")).is_err_and(|e| e.contains("not mounted")));
        assert!(is_procfs(Path::new("/proc")) && !is_procfs(Path::new("/")));
    }
}
