use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(target_os = "macos")]
use std::ffi::CString;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;
#[cfg(target_os = "macos")]
use std::time::{Duration, UNIX_EPOCH};

use rayon::prelude::*;

use crate::ext::{ext_key, HIDDEN_KEY};
use crate::extents::ExtentLedger;

/// One file or folder in the expandable tree.
#[derive(Clone, Debug)]
pub struct Node {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    /// Allocated bytes. Directory size is the sum of children, not the inode.
    pub size: u64,
    /// `st_size` for a leaf. Directory logical size is the sum of children.
    pub logical: u64,
    /// File leaves under this node, including zero-allocated clones.
    pub files: u64,
    /// Canonical extension key with no dot. Empty means none. Directories store the dominant key.
    pub color_ext: String,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub percent_of_disk: f64,
    pub children: Vec<Node>,
}

/// APFS clone accounting shared by the scan workers.
#[derive(Default)]
struct CloneBook {
    /// Clone ids already counted, per device. A pure clone shares every
    /// extent with the first file of its id, so it counts zero.
    ids: Mutex<HashSet<(u64, u64)>>,
    /// Files with more than one name already counted, by device and inode.
    links: Mutex<HashSet<(u64, u64)>>,
    /// Physical ranges counted for files that share some extents. A clone
    /// rewritten in part gets a new id but keeps most of its blocks shared.
    extents: Mutex<ExtentLedger>,
}

impl CloneBook {
    /// True when `id` is new to the scan on device `dev`.
    fn first_of_id(&self, dev: u64, id: u64) -> bool {
        self.ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((dev, id))
    }

    /// True the first time a hard-linked file is met; its other names then
    /// count zero, as `du` counts them.
    fn first_link(&self, dev: u64, ino: u64) -> bool {
        self.links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((dev, ino))
    }
}

#[derive(Clone)]
struct ExtSum {
    physical: u64,
    files: u64,
}

/// Result of walking a path on this machine.
#[derive(Clone, Debug)]
pub struct ScanResult {
    pub root: Node,
    pub volume_total: u64,
    /// Used bytes as System Settings shows them, only for a scan of a local
    /// macOS volume root: capacity minus `volume_available`. Without an
    /// Available figure from macOS this is `volume_on_disk`.
    pub volume_used: Option<u64>,
    /// Bytes the volume holds on disk, as `df` prints in its Used column. For
    /// `/` this is the System volume plus its Data volume. Purgeable space is
    /// part of it, so it can exceed `volume_used`.
    pub volume_on_disk: Option<u64>,
    /// Bytes not allocated right now (`f_bavail`), shared by every volume in
    /// an APFS container.
    pub volume_free: u64,
    /// What macOS calls Available: `volume_free` plus the purgeable space it
    /// expects to clear on demand. `None` when macOS gives no such figure or
    /// it adds nothing to `volume_free`, and for folder scans.
    pub volume_available: Option<u64>,
    /// Part of `volume_used` that no file in the walk accounts for. Also
    /// present as the root's `Hidden space` child. It is
    /// [`ScanResult::hidden_outside`] plus what the volume itself holds in no
    /// file the walk read (unreadable folders, snapshots, file system
    /// metadata), less purgeable files the walk counted.
    pub hidden: u64,
    /// Part of `hidden` outside this volume's own used figure: `volume_used`
    /// minus `volume_on_disk`. On APFS that is the other volumes of the same
    /// container (VM swap, Preboot, Recovery, Update, any other volume) net
    /// of purgeable space. No permission opens it to a walk.
    pub hidden_outside: u64,
    /// Failed directory reads or entry metadata reads. Zero means none were observed.
    pub error_count: u64,
    /// How many of those were folders the system refused to open. Each one
    /// is one of the [`Refusal`] kinds counted below or plain permissions.
    pub blocked_count: u64,
    /// Operation denied while the privacy database probe was denied too.
    pub privacy_count: u64,
    /// Operation denied while the privacy probe was inconclusive.
    pub unknown_count: u64,
    /// Refused by macOS (`EPERM`) although Full Disk Access was in effect:
    /// The specific protection is unknown.
    pub protected_count: u64,
    /// Folders a system account (root, `_spotlight`, `_postfix`, ...) owns
    /// for which an ordinary permission check failed.
    pub system_count: u64,
    /// The first [`BLOCKED_SAMPLE`] refused folders, sorted by path.
    pub blocked: Vec<Blocked>,
    /// Whether macOS let this process read what privacy protection guards
    /// when a relevant operation was refused.
    pub disk_access: DiskAccess,
}

/// How many refused folders a scan keeps by path.
pub const BLOCKED_SAMPLE: usize = 64;

impl ScanResult {
    /// Bytes macOS counts as both in use on disk and available.
    pub fn volume_purgeable(&self) -> Option<u64> {
        Some(self.volume_available?.saturating_sub(self.volume_free))
    }

    /// Refused folders that are neither privacy, protected, nor system ones:
    /// file permissions or an ACL on a folder of a user account.
    pub fn permission_count(&self) -> u64 {
        self.blocked_count
            .saturating_sub(self.unknown_count)
            .saturating_sub(self.privacy_count)
            .saturating_sub(self.protected_count)
            .saturating_sub(self.system_count)
    }
}

/// A folder the system refused to open, and why.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Blocked {
    pub path: PathBuf,
    pub kind: Refusal,
}

/// Why a folder could not be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Refusal {
    Unknown,
    /// macOS privacy protection, and Full Disk Access was not in effect.
    Privacy,
    /// macOS refused although Full Disk Access was in effect.
    Protected,
    /// Owned by a system account and closed to others.
    System,
    /// File permissions or an ACL on a user account's folder.
    Permissions,
}

impl Refusal {
    /// Short tag for lists of refused folders.
    pub fn label(self) -> &'static str {
        match self {
            Refusal::Unknown => "cause unknown",
            Refusal::Privacy => "possible privacy protection",
            Refusal::Protected => "protected by macOS",
            Refusal::System => "system-owned, access denied",
            Refusal::Permissions => "permissions",
        }
    }
}

/// Whether this process can read files macOS privacy protection guards,
/// which is what Full Disk Access grants.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiskAccess {
    Granted,
    Denied,
    /// Not macOS, or no guarded file to try.
    #[default]
    Unknown,
}

/// User ids below this belong to system accounts: macOS starts user
/// accounts at 501, most Linux distributions at 1000.
const FIRST_USER_UID: u32 = if cfg!(target_os = "macos") { 500 } else { 1000 };

/// Why a folder was refused, from the error, the folder's owner, this
/// process's effective user, and whether Full Disk Access is in effect.
pub(crate) fn refusal_kind(
    err: &io::Error,
    owner: Option<u32>,
    me: u32,
    access: DiskAccess,
) -> Refusal {
    // macOS answers EPERM for privacy protection, SIP, and data vaults, and
    // EACCES for permission bits or an ACL.
    if cfg!(target_os = "macos") && err.raw_os_error() == Some(libc::EPERM) {
        return match access {
            DiskAccess::Granted => Refusal::Protected,
            DiskAccess::Denied => Refusal::Privacy,
            DiskAccess::Unknown => Refusal::Unknown,
        };
    }
    // `nobody` is a system account at the top of the range: -2 on macOS,
    // 65534 on Linux.
    let system = |uid: u32| uid < FIRST_USER_UID || uid == 65534 || uid >= 0xFFFF_FFFE;
    match owner {
        Some(uid) if uid != me && system(uid) => Refusal::System,
        _ => Refusal::Permissions,
    }
}

/// Files only macOS privacy protection guards; one opens with Full Disk
/// Access in effect and fails with `EPERM` without it. Opened read-only and
/// closed at once; nothing is read.
#[cfg(target_os = "macos")]
fn access_probes() -> Vec<PathBuf> {
    let mut probes = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        probes.push(Path::new(&home).join("Library/Application Support/com.apple.TCC/TCC.db"));
    }
    probes.push(PathBuf::from(
        "/Library/Application Support/com.apple.TCC/TCC.db",
    ));
    probes
}

/// Whether Full Disk Access is in effect for this process now. macOS keeps
/// the grant per signed copy of an app, and it counts every ad-hoc signed
/// build as a new one, so an app shown as allowed in System Settings can
/// still be denied after an update.
pub fn full_disk_access() -> DiskAccess {
    #[cfg(target_os = "macos")]
    {
        for probe in access_probes() {
            match fs::File::open(&probe) {
                Ok(_) => return DiskAccess::Granted,
                Err(e) if e.raw_os_error() == Some(libc::EPERM) => return DiskAccess::Denied,
                Err(_) => continue,
            }
        }
        DiskAccess::Unknown
    }
    #[cfg(not(target_os = "macos"))]
    {
        DiskAccess::Unknown
    }
}

/// Refused folders seen by the scan workers.
#[derive(Default)]
struct Refusals {
    total: AtomicU64,
    privacy: AtomicU64,
    unknown: AtomicU64,
    protected: AtomicU64,
    system: AtomicU64,
    sample: Mutex<Vec<Blocked>>,
}

/// Walk `path`. Follow a symlink-to-dir only at this user-chosen root (so `/tmp`
/// scans as a tree). Child symlink directories are not followed.
///
/// Size is allocated bytes (`st_blocks * 512`) for real files so `% of disk`
/// tracks used storage. Symlink leaves keep `lstat` length.
pub fn scan(path: &Path) -> io::Result<ScanResult> {
    scan_with_volume(path, volume_space(path))
}

/// Reuse the metadata already sent to the UI before the directory walk starts.
pub(crate) fn scan_with_volume(path: &Path, volume: VolumeSpace) -> io::Result<ScanResult> {
    // A whole-volume scan stays on that volume: other disks under /Volumes,
    // devfs, and disk images mounted inside it are not part of its used space.
    let skip = if volume.root_used.is_some() {
        foreign_mounts(path)?
    } else {
        HashSet::new()
    };
    let mut result = scan_inner(path, volume, &skip)?;
    // A whole-disk walk takes minutes and the disk changes meanwhile. Compare
    // the walk with the volume's figures as they are when it ends.
    let volume = if volume.root_used.is_some() {
        let after = volume_space(path);
        if after.root_used.is_some() {
            after
        } else {
            volume
        }
    } else {
        volume
    };
    result.volume_used = volume.shown_used();
    result.volume_on_disk = volume.root_used;
    result.volume_free = volume.free;
    result.volume_available = volume.available;
    if let (Some(used), Some(on_disk)) = (volume.shown_used(), volume.root_used) {
        add_hidden_space(&mut result, used, on_disk);
    }
    Ok(result)
}

fn scan_inner(path: &Path, volume: VolumeSpace, skip: &HashSet<PathBuf>) -> io::Result<ScanResult> {
    let lmeta = fs::symlink_metadata(path)?;
    let volume_total = volume.total;
    let seen = Mutex::new(HashSet::new());
    let clones = CloneBook::default();
    let shared = SharedBook::default();
    let errors = AtomicU64::new(0);
    let refusals = Refusals::default();
    let disk_access = std::sync::OnceLock::new();
    // The skip set holds real paths. A root reached through a symlink
    // (/Volumes/Macintosh HD for /) walks other names for the same folders.
    let real_root = if skip.is_empty() {
        None
    } else {
        fs::canonicalize(path).ok().filter(|real| real != path)
    };
    let walk = Walk {
        volume_total,
        scan_root: path,
        real_root: real_root.as_deref(),
        skip,
        seen: &seen,
        clones: &clones,
        shared: &shared,
        errors: &errors,
        refusals: &refusals,
        access: &disk_access,
        me: effective_uid(),
        twin: None,
        phase: 0,
    };
    let t_walk = std::time::Instant::now();
    let mut root = if lmeta.file_type().is_dir() {
        walk.dir(path, &lmeta)?.0
    } else if lmeta.file_type().is_symlink() {
        let followed = fs::metadata(path)?;
        if followed.is_dir() {
            walk.dir(path, &followed)?.0
        } else {
            leaf(path, &lmeta, volume_total, &clones)
        }
    } else {
        leaf(path, &lmeta, volume_total, &clones)
    };
    // The boot volume is two volumes: `/` shows the Data volume only through
    // firmlinks (/Users, /Applications, ...). What the Data volume holds
    // outside them is used space too, reachable under its own mount point.
    diag::dump("walk0", t_walk.elapsed().as_millis());
    let boot_root = real_root.as_deref().unwrap_or(path) == Path::new("/");
    // Both walks share one claim book. Settle only after the Data-only walk
    // has recorded its candidates, so phase 0 keeps bytes that a path sort
    // would hand to `/System/Volumes/Data/...`.
    let mut data_root = None;
    if volume.root_used.is_some() && boot_root && root.is_dir {
        let data = Walk {
            scan_root: Path::new(DATA_VOLUME),
            real_root: None,
            twin: Some((Path::new(DATA_VOLUME), Path::new("/"))),
            phase: 1,
            ..walk
        };
        data_root = diag::time("walk1", || data.twin_root());
    }
    diag::time("settle", || {
        shared.settle(&mut root, data_root.as_mut(), volume_total, &clones)
    });
    if let Some(extra) = data_root.and_then(|node| present_data_only(node, volume_total)) {
        adopt(&mut root, extra, volume_total);
    }
    Ok(ScanResult {
        root,
        volume_total,
        volume_used: volume.shown_used(),
        volume_on_disk: volume.root_used,
        volume_free: volume.free,
        volume_available: volume.available,
        hidden: 0,
        hidden_outside: 0,
        error_count: errors.into_inner(),
        blocked_count: refusals.total.into_inner(),
        unknown_count: refusals.unknown.into_inner(),
        privacy_count: refusals.privacy.into_inner(),
        protected_count: refusals.protected.into_inner(),
        system_count: refusals.system.into_inner(),
        blocked: {
            let mut paths = refusals
                .sample
                .into_inner()
                .unwrap_or_else(|e| e.into_inner());
            paths.sort();
            paths
        },
        disk_access: disk_access.get().copied().unwrap_or_default(),
    })
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Mount point of the boot volume group's Data volume.
const DATA_VOLUME: &str = "/System/Volumes/Data";

/// Name of the row that holds what the Data volume keeps outside the
/// firmlinks; its path is [`DATA_VOLUME`].
pub const DATA_ONLY_NAME: &str = "System/Volumes/Data";

/// Keep the Data volume rows the main walk did not already reach.
///
/// Call this after shared bytes are settled. A folder whose files lost the
/// claim still has a file count, so it stays; a folder with nothing in it
/// does not.
fn present_data_only(mut node: Node, volume_total: u64) -> Option<Node> {
    node.children.retain(|c| c.size > 0 || c.files > 0);
    if node.children.is_empty() {
        return None;
    }
    let sum = |f: fn(&Node) -> u64| {
        node.children
            .iter()
            .fold(0u64, |acc, c| acc.saturating_add(f(c)))
    };
    node.size = sum(|c| c.size);
    node.logical = sum(|c| c.logical);
    node.files = sum(|c| c.files);
    node.percent_of_disk = percent_of_disk(node.size, volume_total);
    node.name = DATA_ONLY_NAME.to_string();
    Some(node)
}

/// Add `extra` as one more child of `root` and to its totals.
fn adopt(root: &mut Node, extra: Node, volume_total: u64) {
    root.size = root.size.saturating_add(extra.size);
    root.logical = root.logical.saturating_add(extra.logical);
    root.files = root.files.saturating_add(extra.files);
    root.percent_of_disk = percent_of_disk(root.size, volume_total);
    root.children.push(extra);
}

/// Name and path leaf of the synthetic row that carries [`ScanResult::hidden`].
pub const HIDDEN_NAME: &str = "Hidden space";

/// Add the used bytes the walk could not see as one child of the root, so the
/// root's total equals the used space macOS shows. A walk that found more than
/// the volume reports (unreadable clone extents counted in full) adds nothing.
/// `on_disk` is the volume's own used figure; what `used` holds beyond it is
/// recorded as [`ScanResult::hidden_outside`].
fn add_hidden_space(result: &mut ScanResult, used: u64, on_disk: u64) {
    let root = &mut result.root;
    if !root.is_dir {
        return;
    }
    let hidden = used.saturating_sub(root.size);
    if hidden == 0 {
        return;
    }
    result.hidden = hidden;
    result.hidden_outside = used.saturating_sub(on_disk).min(hidden);
    root.children.push(Node {
        name: HIDDEN_NAME.to_string(),
        // A NUL component cannot collide with a real filesystem entry.
        path: root.path.join("\0hidden"),
        is_dir: false,
        size: hidden,
        logical: 0,
        files: 0,
        color_ext: HIDDEN_KEY.to_string(),
        modified: None,
        created: None,
        percent_of_disk: percent_of_disk(hidden, result.volume_total),
        children: Vec::new(),
    });
    root.size = root.size.saturating_add(hidden);
    root.percent_of_disk = percent_of_disk(root.size, result.volume_total);
}

/// Mount points other than the scan root's own volume, as both their mount
/// path and, for the boot Data volume, the firmlinked path a walk of `/` uses.
fn foreign_mounts(scan_root: &Path) -> io::Result<HashSet<PathBuf>> {
    Ok(skip_set(&fs::canonicalize(scan_root)?, mount_points()?))
}

fn skip_set(root: &Path, mounts: Vec<PathBuf>) -> HashSet<PathBuf> {
    let data = Path::new("/System/Volumes/Data");
    let mut out = HashSet::new();
    for mount in mounts {
        if mount == root {
            continue;
        }
        // /System/Volumes/Data/Volumes/X is reached as /Volumes/X through the
        // firmlink when the scan root is `/`.
        if root == Path::new("/") {
            if let Ok(rel) = mount.strip_prefix(data) {
                if !rel.as_os_str().is_empty() {
                    out.insert(Path::new("/").join(rel));
                }
            }
        }
        out.insert(mount);
    }
    out
}

#[cfg(target_os = "macos")]
fn mount_points() -> io::Result<Vec<PathBuf>> {
    Ok(crate::volumes::mount_snapshot()?
        .iter()
        .map(mount_path)
        .collect())
}

#[cfg(not(target_os = "macos"))]
fn mount_points() -> io::Result<Vec<PathBuf>> {
    Ok(Vec::new())
}

#[cfg(target_os = "macos")]
pub(crate) fn mount_path(s: &libc::statfs) -> PathBuf {
    let bytes: Vec<u8> = s
        .f_mntonname
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as u8)
        .collect();
    PathBuf::from(OsString::from_vec(bytes))
}

pub(crate) fn percent_of_disk(size: u64, volume_total: u64) -> f64 {
    if volume_total == 0 {
        0.0
    } else {
        (size as f64) / (volume_total as f64) * 100.0
    }
}

/// Capacity, free space, and used space of the volume that holds `path`.
///
/// macOS uses `statfs`: its block count is 64-bit. Darwin's `statvfs` stores
/// `f_blocks` in a 32-bit `fsblkcnt_t`, which cannot describe a volume of
/// 2^32 blocks or more (16 TiB at 4 KiB blocks).
#[derive(Clone, Copy, Default)]
pub(crate) struct VolumeSpace {
    pub(crate) total: u64,
    /// Bytes available to a non-root process now (`f_bavail`).
    pub(crate) free: u64,
    /// See [`ScanResult::volume_available`].
    pub(crate) available: Option<u64>,
    /// See [`ScanResult::volume_on_disk`].
    pub(crate) root_used: Option<u64>,
}

impl VolumeSpace {
    /// See [`ScanResult::volume_used`].
    pub(crate) fn shown_used(&self) -> Option<u64> {
        let on_disk = self.root_used?;
        Some(match self.available {
            Some(available) => self.total.saturating_sub(available),
            None => on_disk,
        })
    }
}

/// macOS's Available figure, kept only when it says more than `free` does. A
/// volume the system keeps no purgeable estimate for answers 0 or plain free
/// space; neither is a purgeable figure to show.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn known_available(raw: Option<u64>, free: u64, total: u64) -> Option<u64> {
    raw.filter(|&bytes| bytes > free && bytes <= total)
}

pub(crate) fn volume_space(path: &Path) -> VolumeSpace {
    try_volume_space(path).unwrap_or_default()
}

pub(crate) fn try_volume_space(path: &Path) -> io::Result<VolumeSpace> {
    #[cfg(target_os = "macos")]
    {
        let s = statfs_of(path)?;
        // The boot volume group: `/` is the sealed System volume, and the
        // firmlinks under it (/Users, /Applications, ...) lead into the Data
        // volume. Macintosh HD's used space counts both.
        let data = (mount_path(&s) == Path::new("/"))
            .then(|| statfs_of(Path::new("/System/Volumes/Data")).ok())
            .flatten()
            .filter(|d| mount_path(d) == Path::new("/System/Volumes/Data"));
        let total = s.f_blocks.saturating_mul(u64::from(s.f_bsize));
        let free = s.f_bavail.saturating_mul(u64::from(s.f_bsize));
        let root_used = local_volume_used(
            path,
            &s,
            own_used(&s).saturating_add(data.as_ref().map_or(0, own_used)),
        );
        // Asked only for volume roots: the answer comes from a system
        // service, and a folder scan shows no volume figures.
        let raw = root_used.and_then(|_| important_available(&mount_path(&s)));
        Ok(VolumeSpace {
            total,
            free,
            available: known_available(raw, free, total),
            root_used,
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: `c` is a NUL-terminated path; `s` is a valid statvfs out-param.
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(VolumeSpace {
            total: (s.f_blocks as u64).saturating_mul(s.f_frsize as u64),
            free: (s.f_bavail as u64).saturating_mul(s.f_frsize as u64),
            available: None,
            root_used: None,
        })
    }
}

#[cfg(target_os = "macos")]
fn statfs_of(path: &Path) -> io::Result<libc::statfs> {
    let c = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: all fields of statfs accept zero; statfs fills it.
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a NUL-terminated path; `s` is a valid statfs out-param.
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(s)
}

/// Bytes allocated to this volume alone, as `df` shows in its Used column.
///
/// On APFS `statfs` cannot give this: `f_bfree` and `f_bavail` both hold the
/// container's shared free space, so `f_blocks - f_bfree` is the whole
/// container's usage for every volume in it. The volume's own figure is the
/// `ATTR_VOL_SPACEUSED` attribute. File systems without it (HFS+, exFAT)
/// keep one volume per partition, where `f_blocks - f_bfree` is correct.
#[cfg(target_os = "macos")]
fn own_used(s: &libc::statfs) -> u64 {
    vol_space_used(&mount_path(s)).unwrap_or_else(|| {
        s.f_blocks
            .saturating_sub(s.f_bfree)
            .saturating_mul(u64::from(s.f_bsize))
    })
}

#[cfg(target_os = "macos")]
fn vol_space_used(mount: &Path) -> Option<u64> {
    const ATTR_VOL_SPACEUSED: u32 = 0x0080_0000;
    const ATTR_VOL_INFO: u32 = 0x8000_0000;
    let c = CString::new(mount.as_os_str().as_bytes()).ok()?;
    let mut alist = AttrList {
        bitmapcount: 5,
        reserved: 0,
        commonattr: 0,
        volattr: ATTR_VOL_INFO | ATTR_VOL_SPACEUSED,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    // u_int32_t length, then the off_t value.
    let mut buf = [0u8; 16];
    extern "C" {
        fn getattrlist(
            path: *const libc::c_char,
            attr_list: *mut libc::c_void,
            attr_buf: *mut libc::c_void,
            attr_buf_size: libc::size_t,
            options: libc::c_ulong,
        ) -> libc::c_int;
    }
    // SAFETY: `c` is NUL-terminated; `alist`/`buf` are valid out-params.
    let rc = unsafe {
        getattrlist(
            c.as_ptr(),
            (&mut alist as *mut AttrList).cast(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let len = u32::from_ne_bytes(buf[0..4].try_into().ok()?) as usize;
    if len < 12 {
        return None;
    }
    u64::try_from(i64::from_ne_bytes(buf[4..12].try_into().ok()?)).ok()
}

/// Bytes macOS reports as available on the volume mounted at `mount` for data
/// the user asked to store: free space plus the purgeable space it expects to
/// clear on demand (local snapshots, caches, files iCloud also holds). This is
/// the Available that Finder and System Settings show; `statfs` and
/// `getattrlist` carry no purgeable figure. `None` when there is no answer.
#[cfg(target_os = "macos")]
pub(crate) fn important_available(mount: &Path) -> Option<u64> {
    use std::ffi::c_void;

    type CFTypeRef = *const c_void; // CFURLRef, CFStringRef, CFNumberRef, CFAllocatorRef
    type CFIndex = isize; // signed long
    type CFTypeID = usize; // unsigned long
    type Boolean = u8; // unsigned char
    const CF_NUMBER_SINT64_TYPE: CFIndex = 4; // kCFNumberSInt64Type

    #[link(name = "CoreFoundation", kind = "framework")]
    #[allow(non_upper_case_globals, non_snake_case)]
    extern "C" {
        // const CFStringRef, macOS 10.13 and later.
        static kCFURLVolumeAvailableCapacityForImportantUsageKey: CFTypeRef;
        fn CFURLCreateFromFileSystemRepresentation(
            allocator: CFTypeRef,
            buffer: *const u8,
            buf_len: CFIndex,
            is_directory: Boolean,
        ) -> CFTypeRef;
        fn CFURLCopyResourcePropertyForKey(
            url: CFTypeRef,
            key: CFTypeRef,
            property_value_type_ref_ptr: *mut c_void,
            error: *mut CFTypeRef,
        ) -> Boolean;
        fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
        fn CFNumberGetTypeID() -> CFTypeID;
        fn CFNumberGetValue(
            number: CFTypeRef,
            the_type: CFIndex,
            value_ptr: *mut c_void,
        ) -> Boolean;
        fn CFRelease(cf: CFTypeRef);
    }

    let bytes = mount.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.contains(&0) {
        return None;
    }
    let len = CFIndex::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes` is valid for `len` bytes; a null allocator means the
    // default one. The result is null or a URL this function owns.
    let url = unsafe {
        CFURLCreateFromFileSystemRepresentation(std::ptr::null(), bytes.as_ptr(), len, 1)
    };
    if url.is_null() {
        return None;
    }
    let mut value: CFTypeRef = std::ptr::null();
    // SAFETY: `url` is a live CFURL, the key is a constant CFString exported
    // by CoreFoundation, and `value` is a valid out-param for one CFTypeRef.
    // A null error pointer asks for no CFError, so there is none to release.
    // A CFURL caches resource values; this one is new, so nothing is stale.
    let ok = unsafe {
        CFURLCopyResourcePropertyForKey(
            url,
            kCFURLVolumeAvailableCapacityForImportantUsageKey,
            (&mut value as *mut CFTypeRef).cast(),
            std::ptr::null_mut(),
        )
    };
    let mut available: i64 = 0;
    // Success with a null value means the volume has no such property.
    // SAFETY: `value` is non-null and checked to be a CFNumber before it is
    // read as one; `available` is a valid SInt64 out-param.
    let got = ok != 0
        && !value.is_null()
        && unsafe {
            CFGetTypeID(value) == CFNumberGetTypeID()
                && CFNumberGetValue(
                    value,
                    CF_NUMBER_SINT64_TYPE,
                    (&mut available as *mut i64).cast(),
                ) != 0
        };
    // SAFETY: both are owned here and released once; CFRelease rejects null.
    unsafe {
        if !value.is_null() {
            CFRelease(value);
        }
        CFRelease(url);
    }
    if !got {
        return None;
    }
    u64::try_from(available).ok()
}

/// The unfiltered [`important_available`] answer for the volume that holds
/// `path` and, for the boot volume, for its Data volume: what `--volume`
/// prints so the figure can be compared with macOS's own windows.
pub(crate) fn raw_available(path: &Path) -> Vec<(PathBuf, Option<u64>)> {
    #[cfg(target_os = "macos")]
    {
        let Ok(s) = statfs_of(path) else {
            return Vec::new();
        };
        let mut mounts = vec![mount_path(&s)];
        if mounts[0] == Path::new("/") {
            mounts.push(PathBuf::from("/System/Volumes/Data"));
        }
        mounts
            .into_iter()
            .map(|mount| {
                let raw = important_available(&mount);
                (mount, raw)
            })
            .collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Vec::new()
    }
}

/// Used bytes of the local volume mounted at `path`, given `group_used`: its
/// own used bytes plus, for `/`, its Data volume's. `None` unless `path` is a
/// local mount root.
#[cfg(target_os = "macos")]
fn local_volume_used(path: &Path, space: &libc::statfs, group_used: u64) -> Option<u64> {
    if space.f_flags & libc::MNT_LOCAL as u32 == 0 || space.f_blocks == 0 || space.f_bsize == 0 {
        return None;
    }
    if fs::canonicalize(path).ok()? != fs::canonicalize(mount_path(space)).ok()? {
        return None;
    }
    // Everything not free is the most a volume group can use: other APFS
    // volumes (VM, Preboot, Recovery) share the container but are not part
    // of this volume's used space.
    let container_used = space
        .f_blocks
        .saturating_sub(space.f_bavail)
        .saturating_mul(u64::from(space.f_bsize));
    Some(group_used.min(container_used))
}

/// `st_dev` as the bulk reader reports it. Darwin's `dev_t` is a signed
/// 32-bit value; `MetadataExt::dev` sign-extends it while `ATTR_CMN_DEVID`
/// is read as unsigned, so normalize both to the same 32 bits.
fn dev_id(meta: &Metadata) -> u64 {
    if cfg!(target_os = "macos") {
        u64::from(meta.dev() as u32)
    } else {
        meta.dev()
    }
}

fn node_name(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn allocated_bytes(meta: &Metadata) -> u64 {
    if meta.file_type().is_symlink() {
        meta.len()
    } else {
        meta.blocks().saturating_mul(512)
    }
}

fn leaf(path: &Path, meta: &Metadata, volume_total: u64, clones: &CloneBook) -> Node {
    let mut size = allocated_bytes(meta);
    if !meta.file_type().is_symlink() {
        if let Some(id) = apfs_clone_id(path) {
            if !clones.first_of_id(dev_id(meta), id) {
                size = 0;
            }
        }
    }
    let name = node_name(path);
    let color_ext = ext_key(&name);
    Node {
        name,
        path: path.to_path_buf(),
        is_dir: false,
        size,
        logical: meta.len(),
        files: 1,
        color_ext,
        modified: meta.modified().ok(),
        created: meta.created().ok(),
        percent_of_disk: percent_of_disk(size, volume_total),
        children: Vec::new(),
    }
}

fn is_hidden_data_mount(scan_root: &Path, path: &Path) -> bool {
    cfg!(target_os = "macos")
        && !scan_root.starts_with("/System/Volumes")
        && path == Path::new("/System/Volumes")
}

/// APFS clone group id (0 = unknown). Same id means shared extents. Count once.
fn apfs_clone_id(path: &Path) -> Option<u64> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        None
    }
    #[cfg(target_os = "macos")]
    {
        let c = CString::new(path.as_os_str().as_bytes()).ok()?;
        #[repr(C)]
        struct AttrList {
            bitmapcount: u16,
            reserved: u16,
            commonattr: u32,
            volattr: u32,
            dirattr: u32,
            fileattr: u32,
            forkattr: u32,
        }
        let mut alist = AttrList {
            bitmapcount: 5,
            reserved: 0,
            commonattr: 0,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0x0000_0100, // ATTR_CMNEXT_CLONEID
        };
        let mut buf = [0u8; 32];
        const FSOPT_NOFOLLOW: libc::c_ulong = 0x1;
        const FSOPT_ATTR_CMN_EXTENDED: libc::c_ulong = 0x20;
        extern "C" {
            fn getattrlist(
                path: *const libc::c_char,
                attr_list: *mut libc::c_void,
                attr_buf: *mut libc::c_void,
                attr_buf_size: libc::size_t,
                options: libc::c_ulong,
            ) -> libc::c_int;
        }
        let rc = unsafe {
            // SAFETY: `c` is NUL-terminated; `alist`/`buf` are valid out-params.
            getattrlist(
                c.as_ptr(),
                (&mut alist as *mut AttrList).cast(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED,
            )
        };
        if rc != 0 {
            return None;
        }
        let len = u32::from_le_bytes(buf[0..4].try_into().ok()?) as usize;
        if len < 12 {
            return None;
        }
        let id = u64::from_le_bytes(buf[4..12].try_into().ok()?);
        if id == 0 {
            None
        } else {
            Some(id)
        }
    }
}

#[cfg(target_os = "macos")]
const ATTR_CMN_NAME: u32 = 0x0000_0001;
#[cfg(target_os = "macos")]
const ATTR_CMN_DEVID: u32 = 0x0000_0002;
#[cfg(target_os = "macos")]
const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
#[cfg(target_os = "macos")]
const ATTR_CMN_CRTIME: u32 = 0x0000_0200;
#[cfg(target_os = "macos")]
const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
#[cfg(target_os = "macos")]
const ATTR_CMN_FILEID: u32 = 0x0200_0000;
#[cfg(target_os = "macos")]
const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
#[cfg(target_os = "macos")]
const ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
#[cfg(target_os = "macos")]
const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
#[cfg(target_os = "macos")]
const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;
#[cfg(target_os = "macos")]
const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
#[cfg(target_os = "macos")]
const ATTR_CMNEXT_CLONEID: u32 = 0x0000_0100;
/// `ATTR_CMNEXT_EXT_FLAGS`: `u_int64_t` of `EF_*` flags.
#[cfg(target_os = "macos")]
const ATTR_CMNEXT_EXT_FLAGS: u32 = 0x0000_0200;
/// `EF_MAY_SHARE_BLOCKS`: APFS set this file's was-cloned flag, so some of its
/// blocks may belong to another file too.
#[cfg(target_os = "macos")]
const EF_MAY_SHARE_BLOCKS: u64 = 0x0000_0001;
#[cfg(target_os = "macos")]
const FSOPT_NOFOLLOW: u64 = 0x1;
#[cfg(target_os = "macos")]
const FSOPT_ATTR_CMN_EXTENDED: u64 = 0x20;
const VDIR: u32 = 2;
const VLNK: u32 = 5;

#[cfg(target_os = "macos")]
#[repr(C)]
struct AttrList {
    bitmapcount: u16,
    reserved: u16,
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

struct BulkEnt {
    name: OsString,
    objtype: u32,
    dev: u64,
    ino: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    data_length: u64,
    alloc_size: u64,
    has_sizes: bool,
    /// Names this file has (`st_nlink`); 0 when unknown.
    nlink: u32,
    clone_id: Option<u64>,
    /// Bytes that deleting the file would free (`ATTR_CMNEXT_PRIVATESIZE`).
    /// Blocks a snapshot holds are not among them, so on a sealed System
    /// volume or under a local snapshot this is below the allocation for
    /// files that share nothing with another file.
    private_size: Option<u64>,
    /// `EF_MAY_SHARE_BLOCKS`; `None` when the file system did not say.
    may_share_blocks: Option<bool>,
}

#[cfg(target_os = "macos")]
struct DirFd(libc::c_int);

#[cfg(target_os = "macos")]
impl Drop for DirFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

fn open_dir(path: &Path, dev: u64, ino: u64) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)?;
    let meta = dir.metadata()?;
    if dev_id(&meta) == dev && meta.ino() == ino {
        return Ok(dir);
    }
    // A firmlink (`/Users`, `/Library`, ... in a scan of `/`) is listed with
    // its System volume placeholder's inode and opens as the Data volume
    // folder, on the same device number. The name itself is a directory
    // with the opened identity. A symlink swapped in after the listing is
    // not, and neither is a folder that changed again since the open.
    let firmlink = fs::symlink_metadata(path).is_ok_and(|now| {
        now.file_type().is_dir() && dev_id(&now) == dev_id(&meta) && now.ino() == meta.ino()
    });
    if !firmlink {
        return Err(io::Error::other("directory changed during scan"));
    }
    Ok(dir)
}

#[cfg(target_os = "macos")]
fn list_bulk(dir: &fs::File, errors: &AtomicU64) -> io::Result<Vec<BulkEnt>> {
    use std::os::fd::AsRawFd;
    list_bulk_fd(dir.as_raw_fd(), errors)
}

#[cfg(target_os = "macos")]
fn list_bulk_fd(fd: libc::c_int, errors: &AtomicU64) -> io::Result<Vec<BulkEnt>> {
    let mut alist = AttrList {
        bitmapcount: 5,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_NAME
            | ATTR_CMN_DEVID
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_CRTIME
            | ATTR_CMN_MODTIME
            | ATTR_CMN_FILEID,
        volattr: 0,
        dirattr: 0,
        fileattr: ATTR_FILE_DATALENGTH | ATTR_FILE_ALLOCSIZE | ATTR_FILE_LINKCOUNT,
        forkattr: ATTR_CMNEXT_PRIVATESIZE | ATTR_CMNEXT_CLONEID | ATTR_CMNEXT_EXT_FLAGS,
    };
    let mut buf = vec![0u8; 256 * 1024];
    let mut out = Vec::new();
    let mut got_batch = false;
    unsafe extern "C" {
        fn getattrlistbulk(
            dirfd: libc::c_int,
            attr_list: *mut libc::c_void,
            attr_buf: *mut libc::c_void,
            attr_buf_size: libc::size_t,
            options: u64,
        ) -> libc::c_int;
    }
    loop {
        let n = unsafe {
            getattrlistbulk(
                fd,
                (&mut alist as *mut AttrList).cast(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ERANGE) && buf.len() < 8 * 1024 * 1024 {
                buf.resize(buf.len() * 2, 0);
                continue;
            }
            if got_batch {
                errors.fetch_add(1, Ordering::Relaxed);
                break;
            }
            return Err(err);
        }
        if n == 0 {
            break;
        }
        got_batch = true;
        let mut off = 0usize;
        for _ in 0..n {
            // A record whose length is unusable ends the batch; one that is
            // well framed but does not parse costs only itself.
            let Some(end) = bulk_record_end(&buf, off) else {
                errors.fetch_add(1, Ordering::Relaxed);
                break;
            };
            let parsed = parse_bulk_entry(&buf, off);
            off = end;
            let Some((_, ent)) = parsed else {
                errors.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            if ent.name == "." || ent.name == ".." {
                continue;
            }
            out.push(ent);
        }
    }
    Ok(out)
}

#[cfg(target_os = "macos")]
fn align4(off: usize) -> usize {
    off.div_ceil(4) * 4
}

/// Offset just past the record that starts at `start`, from its length field.
#[cfg(target_os = "macos")]
fn bulk_record_end(buf: &[u8], start: usize) -> Option<usize> {
    let head = buf.get(start..start.checked_add(4)?)?;
    let rec_len = u32::from_ne_bytes(head.try_into().ok()?) as usize;
    let end = start.checked_add(rec_len)?;
    (rec_len >= 4 && end <= buf.len()).then_some(end)
}

#[cfg(target_os = "macos")]
fn parse_bulk_entry(buf: &[u8], start: usize) -> Option<(usize, BulkEnt)> {
    if start + 4 > buf.len() {
        return None;
    }
    let rec_len = u32::from_ne_bytes(buf[start..start + 4].try_into().ok()?) as usize;
    if rec_len < 4 || start + rec_len > buf.len() {
        return None;
    }
    let rec = &buf[start..start + rec_len];
    let mut o = 4usize;
    if o + 20 > rec.len() {
        return None;
    }
    let common = u32::from_ne_bytes(rec[o..o + 4].try_into().ok()?);
    let file = u32::from_ne_bytes(rec[o + 12..o + 16].try_into().ok()?);
    let fork = u32::from_ne_bytes(rec[o + 16..o + 20].try_into().ok()?);
    o += 20;

    let mut name = OsString::new();
    if common & ATTR_CMN_NAME != 0 {
        o = align4(o);
        if o + 8 > rec.len() {
            return None;
        }
        let rel = i32::from_ne_bytes(rec[o..o + 4].try_into().ok()?) as isize;
        let len = u32::from_ne_bytes(rec[o + 4..o + 8].try_into().ok()?) as usize;
        let at = o.checked_add_signed(rel)?;
        if len == 0 || at.checked_add(len)? > rec.len() {
            return None;
        }
        let raw = &rec[at..at + len];
        let raw = raw.strip_suffix(&[0]).unwrap_or(raw);
        name = OsString::from_vec(raw.to_vec());
        o += 8;
    }
    if name.is_empty()
        || common & ATTR_CMN_OBJTYPE == 0
        || common & ATTR_CMN_DEVID == 0
        || common & ATTR_CMN_FILEID == 0
    {
        return None;
    }
    let mut dev = 0u64;
    if common & ATTR_CMN_DEVID != 0 {
        o = align4(o);
        if o + 4 > rec.len() {
            return None;
        }
        dev = u64::from(u32::from_ne_bytes(rec[o..o + 4].try_into().ok()?));
        o += 4;
    }
    let mut objtype = 0u32;
    if common & ATTR_CMN_OBJTYPE != 0 {
        o = align4(o);
        if o + 4 > rec.len() {
            return None;
        }
        objtype = u32::from_ne_bytes(rec[o..o + 4].try_into().ok()?);
        o += 4;
    }
    let created = read_time(rec, &mut o, common & ATTR_CMN_CRTIME != 0)?;
    let modified = read_time(rec, &mut o, common & ATTR_CMN_MODTIME != 0)?;
    let mut ino = 0u64;
    if common & ATTR_CMN_FILEID != 0 {
        o = align4(o);
        if o + 8 > rec.len() {
            return None;
        }
        ino = u64::from_ne_bytes(rec[o..o + 8].try_into().ok()?);
        o += 8;
    }
    let mut data_length = 0u64;
    let mut alloc_size = 0u64;
    let has_sizes = file & ATTR_FILE_ALLOCSIZE != 0 && file & ATTR_FILE_DATALENGTH != 0;
    // File attributes arrive in ascending bit order: LINKCOUNT (u32), then
    // ALLOCSIZE and DATALENGTH (off_t, signed).
    let mut nlink = 0u32;
    if file & ATTR_FILE_LINKCOUNT != 0 {
        o = align4(o);
        if o + 4 > rec.len() {
            return None;
        }
        nlink = u32::from_ne_bytes(rec[o..o + 4].try_into().ok()?);
        o += 4;
    }
    if file & ATTR_FILE_ALLOCSIZE != 0 {
        o = align4(o);
        if o + 8 > rec.len() {
            return None;
        }
        let bytes = i64::from_ne_bytes(rec[o..o + 8].try_into().ok()?);
        alloc_size = u64::try_from(bytes).unwrap_or(0);
        o += 8;
    }
    if file & ATTR_FILE_DATALENGTH != 0 {
        o = align4(o);
        if o + 8 > rec.len() {
            return None;
        }
        let bytes = i64::from_ne_bytes(rec[o..o + 8].try_into().ok()?);
        data_length = u64::try_from(bytes).unwrap_or(0);
        o += 8;
    }
    // Fork (extended common) attributes also arrive in ascending bit order.
    let mut private_size = None;
    if fork & ATTR_CMNEXT_PRIVATESIZE != 0 {
        o = align4(o);
        if o + 8 > rec.len() {
            return None;
        }
        let bytes = i64::from_ne_bytes(rec[o..o + 8].try_into().ok()?);
        private_size = u64::try_from(bytes).ok();
        o += 8;
    }
    let mut clone_id = None;
    if fork & ATTR_CMNEXT_CLONEID != 0 {
        o = align4(o);
        if o + 8 > rec.len() {
            return None;
        }
        let id = u64::from_ne_bytes(rec[o..o + 8].try_into().ok()?);
        if id != 0 {
            clone_id = Some(id);
        }
        o += 8;
    }
    let mut may_share_blocks = None;
    if fork & ATTR_CMNEXT_EXT_FLAGS != 0 {
        o = align4(o);
        if o + 8 > rec.len() {
            return None;
        }
        let flags = u64::from_ne_bytes(rec[o..o + 8].try_into().ok()?);
        may_share_blocks = Some(flags & EF_MAY_SHARE_BLOCKS != 0);
    }
    Some((
        start + rec_len,
        BulkEnt {
            name,
            objtype,
            dev,
            ino,
            modified,
            created,
            data_length,
            alloc_size,
            has_sizes,
            nlink,
            clone_id,
            private_size,
            may_share_blocks,
        },
    ))
}

#[cfg(target_os = "macos")]
fn read_time(rec: &[u8], o: &mut usize, present: bool) -> Option<Option<SystemTime>> {
    if !present {
        return Some(None);
    }
    *o = align4(*o);
    if *o + 16 > rec.len() {
        return None;
    }
    let sec = i64::from_ne_bytes(rec[*o..*o + 8].try_into().ok()?);
    let nsec = i64::from_ne_bytes(rec[*o + 8..*o + 16].try_into().ok()?);
    *o += 16;
    Some(system_time(sec, nsec))
}

#[cfg(target_os = "macos")]
fn system_time(sec: i64, nsec: i64) -> Option<SystemTime> {
    let nsec = u32::try_from(nsec).ok()?;
    if sec >= 0 {
        UNIX_EPOCH.checked_add(Duration::new(sec as u64, nsec))
    } else {
        let mag = sec.unsigned_abs();
        UNIX_EPOCH
            .checked_sub(Duration::new(mag, 0))?
            .checked_add(Duration::from_nanos(u64::from(nsec)))
    }
}

#[cfg(not(target_os = "macos"))]
fn list_bulk(dir: &fs::File, errors: &AtomicU64) -> io::Result<Vec<BulkEnt>> {
    use std::os::fd::AsRawFd;
    let path = format!("/proc/self/fd/{}", dir.as_raw_fd());
    let mut out = Vec::new();
    for ent in fs::read_dir(path)? {
        let ent = match ent {
            Ok(ent) => ent,
            Err(_) => {
                errors.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        let name = ent.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(ent.path()) else {
            errors.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let objtype = if meta.file_type().is_symlink() {
            VLNK
        } else if meta.is_dir() {
            VDIR
        } else {
            1
        };
        let alloc_size = if meta.file_type().is_symlink() {
            meta.len()
        } else {
            meta.blocks().saturating_mul(512)
        };
        out.push(BulkEnt {
            name,
            objtype,
            dev: meta.dev(),
            ino: meta.ino(),
            modified: meta.modified().ok(),
            created: meta.created().ok(),
            data_length: meta.len(),
            alloc_size,
            has_sizes: true,
            nlink: u32::try_from(meta.nlink()).unwrap_or(u32::MAX),
            clone_id: None,
            private_size: None,
            may_share_blocks: None,
        });
    }
    Ok(out)
}

/// Physical `(device offset, length)` ranges of a file's data, from
/// `F_LOG2PHYS_EXT`. Holes are skipped. `None` when the file cannot be read.
#[cfg(target_os = "macos")]
fn physical_extents(path: &Path) -> Option<Vec<(u64, u64)>> {
    let t = std::time::Instant::now();
    diag::add(&diag::EXT_CALLS, 1);
    let out = physical_extents_inner(path);
    diag::since(&diag::EXT_US, t);
    out
}

#[cfg(target_os = "macos")]
fn physical_extents_inner(path: &Path) -> Option<Vec<(u64, u64)>> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let fd = unsafe {
        // SAFETY: `c` is a NUL-terminated path.
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    let fd = DirFd(fd);
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open; `st` is a valid out-param.
    if unsafe { libc::fstat(fd.0, &mut st) } != 0 {
        return None;
    }
    let size = u64::try_from(st.st_size).ok()?;
    let mut out = Vec::new();
    let mut off = 0u64;
    // A file with more extents than this is counted at its full allocation.
    for _ in 0..65_536 {
        if off >= size {
            return Some(out);
        }
        let mut l2p = libc::log2phys {
            l2p_flags: 0,
            l2p_contigbytes: i64::try_from(size - off).ok()?,
            l2p_devoffset: i64::try_from(off).ok()?,
        };
        // SAFETY: `fd` is open; `l2p` is a valid in/out struct for F_LOG2PHYS_EXT.
        if unsafe { libc::fcntl(fd.0, libc::F_LOG2PHYS_EXT, &mut l2p) } == -1 {
            return None;
        }
        let len = u64::try_from(l2p.l2p_contigbytes).ok().filter(|&n| n > 0)?;
        // A hole reports a negative device offset.
        if let Ok(dev_off) = u64::try_from(l2p.l2p_devoffset) {
            out.push((dev_off, len));
        }
        off = off.saturating_add(len);
    }
    None
}

#[cfg(not(target_os = "macos"))]
fn physical_extents(_path: &Path) -> Option<Vec<(u64, u64)>> {
    None
}

struct Subdir {
    path: PathBuf,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    dev: u64,
    ino: u64,
}

/// A file whose allocated bytes may belong to another name. The walk records
/// it with size 0; [`SharedBook::settle`] assigns the bytes later.
struct SharedLeaf {
    /// 0 is the scan the user asked for. 1 is the Data-only walk of `/`.
    phase: u8,
    path: PathBuf,
    /// Child indexes from the walk root down to this file.
    at: Vec<u32>,
    dev: u64,
    ino: u64,
    nlink: u32,
    clone_id: Option<u64>,
    alloc: u64,
    private_size: Option<u64>,
    /// Extents prefetched while walking, for a file that [`partly_shared`]
    /// picks. `None` means none were read or the map could not be read.
    extents: Option<Vec<(u64, u64)>>,
    ext: String,
}

/// Shared-inode claims collected during the parallel walk.
///
/// Rayon visits sibling directories concurrently, so claiming inside the walk
/// moves bytes between folders from run to run. The walk only records
/// candidates. Afterwards [`Self::settle`] runs the same `nlink`, then clone
/// id, then private-size chain in `(phase, path)` order. Phase comes first so
/// the Data-only walk cannot take bytes from the main walk: `/System/...`
/// sorts ahead of `/Users/...` by path alone.
#[derive(Default)]
struct SharedBook {
    leaves: Mutex<Vec<SharedLeaf>>,
    /// Extension totals for directories that contain a candidate, per phase,
    /// keyed by the folder's child indexes from its walk root. Candidate
    /// bytes are not in the totals yet.
    exts: Mutex<[ExtBook; 2]>,
}

/// Extension totals of folders that hold a candidate, and whether settling
/// added bytes to them.
type ExtBook = HashMap<Vec<u32>, (BTreeMap<String, ExtSum>, bool)>;

struct Since<'a>(&'a AtomicU64, std::time::Instant);
impl Drop for Since<'_> {
    fn drop(&mut self) {
        diag::since(self.0, self.1);
    }
}

/// Where a leaf sits, and the books that account for it.
struct LeafPlace<'a> {
    volume_total: u64,
    clones: &'a CloneBook,
    errors: &'a AtomicU64,
    phase: u8,
    /// Child indexes from the walk root down to this leaf's parent.
    at: &'a [u32],
    index: u32,
}

impl SharedBook {
    /// One lock per folder, not per file: on `/` most files can be candidates.
    fn record(&self, leaves: &mut Vec<SharedLeaf>) {
        if leaves.is_empty() {
            return;
        }
        let t = std::time::Instant::now();
        let _g = Since(&diag::RECORD_US, t);
        self.leaves
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append(leaves);
    }

    fn store_ext(&self, phase: u8, at: Vec<u32>, totals: BTreeMap<String, ExtSum>) {
        diag::add(&diag::STORE_EXT_CALLS, 1);
        let _g = Since(&diag::STORE_EXT_US, std::time::Instant::now());
        self.exts.lock().unwrap_or_else(|e| e.into_inner())[usize::from(phase.min(1))]
            .insert(at, (totals, false));
    }

    /// Assign shared bytes onto `main` (phase 0) and `data` (phase 1).
    ///
    /// `data` is the Data volume walk before empty children are removed.
    /// Index paths are the child positions from that walk.
    fn settle(
        &self,
        main: &mut Node,
        data: Option<&mut Node>,
        volume_total: u64,
        clones: &CloneBook,
    ) {
        let mut leaves = {
            let mut guard = self.leaves.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        if leaves.is_empty() {
            return;
        }
        let t_sort = std::time::Instant::now();
        // Keys are unique: no two leaves of one phase share a path.
        leaves.par_sort_unstable_by(|a, b| {
            a.phase
                .cmp(&b.phase)
                .then_with(|| {
                    a.path
                        .as_os_str()
                        .as_bytes()
                        .cmp(b.path.as_os_str().as_bytes())
                })
                .then_with(|| a.at.cmp(&b.at))
        });
        diag::add(&diag::SORT_MS, t_sort.elapsed().as_millis() as u64);
        let [mut main_exts, mut data_exts] = {
            let mut guard = self.exts.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        diag::add(
            &diag::EXT_BOOK_ENTRIES,
            (main_exts.len() + data_exts.len()) as u64,
        );
        let t_credit = std::time::Instant::now();
        let split = leaves
            .iter()
            .position(|leaf| leaf.phase > 0)
            .unwrap_or(leaves.len());
        for leaf in &leaves[..split] {
            credit(
                main,
                leaf,
                accounted_size(leaf, clones),
                volume_total,
                &mut main_exts,
            );
        }
        diag::add(&diag::CREDIT_MS, t_credit.elapsed().as_millis() as u64);
        let t_recolor = std::time::Instant::now();
        recolor(main, &main_exts);
        diag::add(&diag::RECOLOR_MS, t_recolor.elapsed().as_millis() as u64);
        if let Some(data) = data {
            for leaf in &leaves[split..] {
                if leaf.phase != 1 {
                    continue;
                }
                credit(
                    data,
                    leaf,
                    accounted_size(leaf, clones),
                    volume_total,
                    &mut data_exts,
                );
            }
            recolor(data, &data_exts);
        }
    }
}

/// True when this file can share allocated bytes with another name.
///
/// Fully private files stay on the walk even if they carry a clone id, so a
/// unique id on every file does not defer the whole tree. A missing private
/// size falls back to the clone id, which is how a pure clone is recognized
/// when the bulk listing did not return one.
fn shared_candidate(
    nlink: u32,
    partly_shared: bool,
    private_size: Option<u64>,
    clone_id: Option<u64>,
) -> bool {
    nlink > 1 || partly_shared || (private_size.is_none() && clone_id.is_some())
}

/// True when some of the file's blocks may also belong to another file, so
/// its physical extents decide how many bytes it keeps.
///
/// A private size below the allocation alone is not enough: blocks that a
/// snapshot holds are not private either, which on `/` is every file of the
/// sealed System volume. Reading extents for those finds nothing shared and
/// costs an open and an `fcntl` loop per file. APFS flags a file that was
/// ever cloned; a file system that does not report flags keeps the old test.
fn partly_shared(alloc: u64, private_size: Option<u64>, may_share_blocks: Option<bool>) -> bool {
    private_size.is_some_and(|private| private < alloc)
        && (diag::all_extents() || may_share_blocks != Some(false))
}

fn accounted_size(leaf: &SharedLeaf, clones: &CloneBook) -> u64 {
    if leaf.nlink > 1 && !clones.first_link(leaf.dev, leaf.ino) {
        return 0;
    }
    if leaf
        .clone_id
        .is_some_and(|id| !clones.first_of_id(leaf.dev, id))
    {
        return 0;
    }
    let mut size = leaf.alloc;
    if leaf.private_size.is_some_and(|private| private < size) {
        // No extents: not partly shared, or unreadable. Keep the allocation.
        let Some(ranges) = &leaf.extents else {
            return size;
        };
        let counted = clones
            .extents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .claim(leaf.dev, ranges);
        size = size.saturating_sub(counted);
    }
    size
}

fn credit(tree: &mut Node, leaf: &SharedLeaf, size: u64, volume_total: u64, exts: &mut ExtBook) {
    if size == 0 {
        return;
    }
    // `at` is empty only for a walk root, which is a directory. The last
    // index is the file itself; every node above it is a directory whose
    // extension totals gain these bytes.
    add_size(tree, size, volume_total);
    add_ext(exts, &[], &leaf.ext, size);
    let mut node = tree;
    for (depth, &index) in leaf.at.iter().enumerate() {
        node = &mut node.children[index as usize];
        add_size(node, size, volume_total);
        if depth + 1 != leaf.at.len() {
            add_ext(exts, &leaf.at[..=depth], &leaf.ext, size);
        }
    }
}

fn add_size(node: &mut Node, size: u64, volume_total: u64) {
    node.size = node.size.saturating_add(size);
    node.percent_of_disk = percent_of_disk(node.size, volume_total);
}

/// Count `size` more bytes of `ext` in the folder at `at`. Its dominant
/// extension is picked once, in [`recolor`], not once per file.
fn add_ext(exts: &mut ExtBook, at: &[u32], ext: &str, size: u64) {
    let Some((map, touched)) = exts.get_mut(at) else {
        return;
    };
    *touched = true;
    if let Some(entry) = map.get_mut(ext) {
        entry.physical = entry.physical.saturating_add(size);
    } else {
        map.insert(
            ext.to_string(),
            ExtSum {
                physical: size,
                files: 0,
            },
        );
    }
}

/// Set the dominant extension of every folder that settling added bytes to.
fn recolor(tree: &mut Node, exts: &ExtBook) {
    for (at, (map, touched)) in exts {
        if !touched {
            continue;
        }
        let mut node = &mut *tree;
        for &index in at {
            node = &mut node.children[index as usize];
        }
        node.color_ext = dominant_ext(map);
    }
}

fn note_file(map: &mut BTreeMap<String, ExtSum>, name: &str, physical: u64) -> String {
    let key = ext_key(name);
    let entry = map.entry(key.clone()).or_insert(ExtSum {
        physical: 0,
        files: 0,
    });
    entry.physical = entry.physical.saturating_add(physical);
    entry.files = entry.files.saturating_add(1);
    key
}

fn leaf_from_bulk(
    path: PathBuf,
    ent: &BulkEnt,
    by_ext: &mut BTreeMap<String, ExtSum>,
    place: &LeafPlace<'_>,
) -> (Node, Option<SharedLeaf>) {
    let name = ent.name.to_string_lossy().into_owned();
    let symlink = ent.objtype == VLNK;
    let (logical, mut size, clone_id) = if ent.has_sizes && !symlink {
        (ent.data_length, ent.alloc_size, ent.clone_id)
    } else if let Ok(meta) = fs::symlink_metadata(&path) {
        let clone = if meta.file_type().is_symlink() {
            None
        } else {
            apfs_clone_id(&path)
        };
        (meta.len(), allocated_bytes(&meta), clone)
    } else {
        place.errors.fetch_add(1, Ordering::Relaxed);
        (0, 0, None)
    };
    let mut deferred = None;
    diag::add(&diag::FILES, 1);
    if !symlink {
        if ent.nlink > 1 {
            diag::add(&diag::CAND_NLINK, 1);
        } else if ent.private_size.is_some_and(|private| private < size) {
            diag::add(&diag::CAND_PRIVATE, 1);
        } else if ent.private_size.is_none() && clone_id.is_some() {
            diag::add(&diag::CAND_NOPRIV_CLONE, 1);
        }
    }
    let t_cand = std::time::Instant::now();
    let partly = partly_shared(size, ent.private_size, ent.may_share_blocks);
    if !symlink && ent.may_share_blocks == Some(true) {
        diag::add(&diag::MAY_SHARE, 1);
    }
    if !symlink && shared_candidate(ent.nlink, partly, ent.private_size, clone_id) {
        let extents = if partly {
            physical_extents(&path)
        } else {
            None
        };
        let mut at = place.at.to_vec();
        at.push(place.index);
        deferred = Some(SharedLeaf {
            phase: place.phase,
            path: path.clone(),
            at,
            dev: ent.dev,
            ino: ent.ino,
            nlink: ent.nlink,
            clone_id,
            alloc: size,
            private_size: ent.private_size,
            extents,
            ext: ext_key(&name),
        });
        size = 0;
        diag::since(&diag::CAND_US, t_cand);
    } else if !symlink && clone_id.is_some_and(|id| !place.clones.first_of_id(ent.dev, id)) {
        // Not shared. A repeated clone id on a fully private file still counts
        // once; hard links and partial clones were deferred above.
        size = 0;
    }
    let color_ext = note_file(by_ext, &name, size);
    (
        Node {
            name,
            path,
            is_dir: false,
            size,
            logical,
            files: 1,
            color_ext,
            modified: ent.modified,
            created: ent.created,
            percent_of_disk: percent_of_disk(size, place.volume_total),
            children: Vec::new(),
        },
        deferred,
    )
}

fn insert_seen(seen: &Mutex<HashSet<(u64, u64)>>, dev: u64, ino: u64) -> bool {
    seen.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((dev, ino))
}

/// Shared state and settings of one scan.
struct Walk<'a> {
    volume_total: u64,
    scan_root: &'a Path,
    /// Directories not to enter: mount points of other filesystems.
    skip: &'a HashSet<PathBuf>,
    seen: &'a Mutex<HashSet<(u64, u64)>>,
    clones: &'a CloneBook,
    shared: &'a SharedBook,
    errors: &'a AtomicU64,
    /// The scan root's real path, when it differs from `scan_root`.
    real_root: Option<&'a Path>,
    refusals: &'a Refusals,
    /// Probe lazily on the first relevant refusal.
    access: &'a std::sync::OnceLock<DiskAccess>,
    /// This process's effective user id.
    me: u32,
    /// Set for the walk of the Data volume's own root: a folder that is the
    /// same folder under the second path was already walked from there.
    twin: Option<(&'a Path, &'a Path)>,
    /// 0 for the requested scan, 1 for the Data-only walk. Lower wins a tie.
    phase: u8,
}

impl Walk<'_> {
    /// `child` under the scan root's real path, which is what mount points
    /// and `/System/Volumes` are compared with.
    fn real_path<'p>(&self, child: &'p Path) -> std::borrow::Cow<'p, Path> {
        match (self.real_root, child.strip_prefix(self.scan_root)) {
            (Some(real), Ok(rel)) => real.join(rel).into(),
            _ => child.into(),
        }
    }

    /// True when `child`, met in the walk of the first `twin` path, is the
    /// same folder as its counterpart under the second.
    fn twin_covers(&self, child: &Path) -> bool {
        let Some((own_root, twin_root)) = self.twin else {
            return false;
        };
        let Ok(rel) = child.strip_prefix(own_root) else {
            return false;
        };
        match (fs::metadata(child), fs::metadata(twin_root.join(rel))) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }

    /// Walk the first `twin` path. `None` when it cannot be listed.
    ///
    /// The node still has every child, including empty ones. Shared bytes are
    /// not settled yet: index paths have to stay valid until then.
    fn twin_root(&self) -> Option<Node> {
        let (own_root, _) = self.twin?;
        let (node, _) = fs::metadata(own_root)
            .and_then(|meta| self.dir(own_root, &meta))
            .map_err(|err| self.unreadable(own_root, &err))
            .ok()?;
        Some(node)
    }

    /// Count a folder that could not be listed, and keep its path and the
    /// kind of refusal when the system refused access.
    fn unreadable(&self, path: &Path, err: &io::Error) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        if err.kind() != io::ErrorKind::PermissionDenied {
            return;
        }
        let r = self.refusals;
        r.total.fetch_add(1, Ordering::Relaxed);
        // The parent was listed, so the folder itself can still be stat'ed.
        let owner = fs::symlink_metadata(path).ok().map(|m| m.uid());
        let access = if cfg!(target_os = "macos") && err.raw_os_error() == Some(libc::EPERM) {
            *self.access.get_or_init(full_disk_access)
        } else {
            DiskAccess::Unknown
        };
        let kind = refusal_kind(err, owner, self.me, access);
        let counter = match kind {
            Refusal::Unknown => Some(&r.unknown),
            Refusal::Privacy => Some(&r.privacy),
            Refusal::Protected => Some(&r.protected),
            Refusal::System => Some(&r.system),
            Refusal::Permissions => None,
        };
        if let Some(counter) = counter {
            counter.fetch_add(1, Ordering::Relaxed);
        }
        let mut sample = r.sample.lock().unwrap_or_else(|e| e.into_inner());
        if sample.len() < BLOCKED_SAMPLE {
            sample.push(Blocked {
                path: path.to_path_buf(),
                kind,
            });
        }
    }

    fn dir(&self, path: &Path, meta: &Metadata) -> io::Result<(Node, BTreeMap<String, ExtSum>)> {
        insert_seen(self.seen, dev_id(meta), meta.ino());
        let (node, totals, deferred) = self.dir_known(
            path,
            meta.modified().ok(),
            meta.created().ok(),
            dev_id(meta),
            meta.ino(),
            &[],
        )?;
        if deferred {
            self.shared
                .store_ext(self.phase, Vec::new(), totals.clone());
        }
        Ok((node, totals))
    }

    fn dir_known(
        &self,
        path: &Path,
        modified: Option<SystemTime>,
        created: Option<SystemTime>,
        dev: u64,
        ino: u64,
        at: &[u32],
    ) -> io::Result<(Node, BTreeMap<String, ExtSum>, bool)> {
        let mut children = Vec::new();
        let mut by_ext: BTreeMap<String, ExtSum> = BTreeMap::new();
        let mut subdirs = Vec::new();
        let mut deferred = false;
        let mut shared_leaves = Vec::new();
        diag::add(&diag::DIRS, 1);
        let entries = match open_dir(path, dev, ino).and_then(|dir| list_bulk(&dir, self.errors)) {
            Ok(entries) => entries,
            Err(err) if path == self.scan_root => return Err(err),
            Err(err) => {
                self.unreadable(path, &err);
                Vec::new()
            }
        };
        let real_scan_root = self.real_root.unwrap_or(self.scan_root);
        for ent in entries {
            let child = path.join(&ent.name);
            let real_child = self.real_path(&child);
            if is_hidden_data_mount(real_scan_root, &real_child) {
                continue;
            }
            if ent.objtype == VDIR {
                // A mount may be listed by the path walked or by its real path.
                if self.skip.contains(&child)
                    || self.skip.contains(real_child.as_ref())
                    || self.twin_covers(&child)
                    || !insert_seen(self.seen, ent.dev, ent.ino)
                {
                    continue;
                }
                subdirs.push(Subdir {
                    path: child,
                    modified: ent.modified,
                    created: ent.created,
                    dev: ent.dev,
                    ino: ent.ino,
                });
            } else {
                let index = u32::try_from(children.len()).unwrap_or(u32::MAX);
                let place = LeafPlace {
                    volume_total: self.volume_total,
                    clones: self.clones,
                    errors: self.errors,
                    phase: self.phase,
                    at,
                    index,
                };
                let (node, shared_leaf) = leaf_from_bulk(child, &ent, &mut by_ext, &place);
                if let Some(leaf) = shared_leaf {
                    shared_leaves.push(leaf);
                    deferred = true;
                }
                children.push(node);
            }
        }
        self.shared.record(&mut shared_leaves);
        let base = u32::try_from(children.len()).unwrap_or(u32::MAX);
        let nested: Vec<(Node, BTreeMap<String, ExtSum>, bool)> = subdirs
            .into_par_iter()
            .enumerate()
            .map(|(i, sub)| {
                let mut child_at = at.to_vec();
                child_at.push(base.saturating_add(u32::try_from(i).unwrap_or(u32::MAX)));
                self.dir_known(
                    &sub.path,
                    sub.modified,
                    sub.created,
                    sub.dev,
                    sub.ino,
                    &child_at,
                )
            })
            .collect::<io::Result<_>>()?;
        for (i, (node, totals, child_deferred)) in nested.into_iter().enumerate() {
            merge_ext(&mut by_ext, &totals);
            if child_deferred {
                // The parent keeps the child's totals for settling: moved,
                // not cloned, since the parent no longer needs them.
                let mut child_at = at.to_vec();
                child_at.push(base.saturating_add(u32::try_from(i).unwrap_or(u32::MAX)));
                self.shared.store_ext(self.phase, child_at, totals);
                deferred = true;
            }
            children.push(node);
        }
        let size = children
            .iter()
            .fold(0u64, |acc, c| acc.saturating_add(c.size));
        let logical = children
            .iter()
            .fold(0u64, |acc, c| acc.saturating_add(c.logical));
        let files = children
            .iter()
            .fold(0u64, |acc, c| acc.saturating_add(c.files));
        Ok((
            Node {
                name: node_name(path),
                path: path.to_path_buf(),
                is_dir: true,
                size,
                logical,
                files,
                color_ext: dominant_ext(&by_ext),
                modified,
                created,
                percent_of_disk: percent_of_disk(size, self.volume_total),
                children,
            },
            by_ext,
            deferred,
        ))
    }
}

fn merge_ext(into: &mut BTreeMap<String, ExtSum>, from: &BTreeMap<String, ExtSum>) {
    for (key, sum) in from {
        if let Some(entry) = into.get_mut(key) {
            entry.physical = entry.physical.saturating_add(sum.physical);
            entry.files = entry.files.saturating_add(sum.files);
        } else {
            into.insert(key.clone(), sum.clone());
        }
    }
}

fn dominant_ext(totals: &BTreeMap<String, ExtSum>) -> String {
    totals
        .iter()
        .max_by_key(|(key, sum)| (sum.physical, sum.files, std::cmp::Reverse(key.as_str())))
        .map(|(key, _)| key.clone())
        .unwrap_or_default()
}

#[cfg(all(test, target_os = "macos"))]
mod volume_tests {
    use super::*;

    fn root_stats() -> libc::statfs {
        // SAFETY: all fields of statfs accept zero; fill the fields under test.
        let mut stats: libc::statfs = unsafe { std::mem::zeroed() };
        stats.f_mntonname[0] = b'/' as libc::c_char;
        stats.f_flags = libc::MNT_LOCAL as u32;
        stats.f_blocks = 1000;
        stats.f_bsize = 4096;
        stats.f_bavail = 400;
        stats.f_bfree = 900;
        stats
    }

    #[test]
    fn volume_used_is_the_group_figure_capped_at_container_usage() {
        let stats = root_stats();
        assert_eq!(
            local_volume_used(Path::new("/"), &stats, 450 * 4096),
            Some(450 * 4096)
        );
        // Never more than the container has in use (1000 - 400 available).
        assert_eq!(
            local_volume_used(Path::new("/"), &stats, 900 * 4096),
            Some(600 * 4096)
        );
    }

    #[test]
    fn volume_fullness_requires_a_local_mount_root_and_valid_capacity() {
        let mut stats = root_stats();
        assert_eq!(local_volume_used(&std::env::temp_dir(), &stats, 0), None);
        assert_eq!(local_volume_used(Path::new("/dev/null"), &stats, 0), None);
        stats.f_flags = 0;
        assert_eq!(local_volume_used(Path::new("/"), &stats, 0), None);
        stats.f_flags = libc::MNT_LOCAL as u32;
        stats.f_blocks = 0;
        assert_eq!(local_volume_used(Path::new("/"), &stats, 0), None);
        stats.f_blocks = 1000;
        stats.f_bsize = 0;
        assert_eq!(local_volume_used(Path::new("/"), &stats, 0), None);
    }

    /// `df -k` prints each volume's Used in KiB from `ATTR_VOL_SPACEUSED`.
    fn df_used_kib(path: &str) -> u64 {
        let out = std::process::Command::new("/bin/df")
            .args(["-k", path])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let line = text.lines().nth(1).unwrap();
        line.split_whitespace().nth(2).unwrap().parse().unwrap()
    }

    #[test]
    fn boot_volume_used_matches_df_for_system_plus_data() {
        let volume = volume_space(Path::new("/"));
        let used = volume.root_used.unwrap();
        let want = (df_used_kib("/") + df_used_kib("/System/Volumes/Data")) * 1024;
        // Each df figure is rounded to KiB, and the disk changes between calls.
        let slack = 256 * 1024 * 1024;
        let fields = |p: &str| {
            let s = statfs_of(Path::new(p)).unwrap();
            format!(
                "{p}: mnt={} bsize={} blocks={} bfree={} bavail={} own_used={} spaceused={:?}",
                mount_path(&s).display(),
                s.f_bsize,
                s.f_blocks,
                s.f_bfree,
                s.f_bavail,
                own_used(&s),
                vol_space_used(Path::new(p))
            )
        };
        let df = std::process::Command::new("/bin/df")
            .args(["-k", "/", "/System/Volumes/Data"])
            .output()
            .unwrap();
        assert!(
            used.abs_diff(want) <= slack,
            "used {used} want df System+Data {want}\n{}\n{}\n{}",
            fields("/"),
            fields("/System/Volumes/Data"),
            String::from_utf8_lossy(&df.stdout)
        );
        assert!(used + volume.free <= volume.total);
    }

    #[test]
    fn boot_volume_available_is_free_space_plus_purgeable_or_unknown() {
        let volume = volume_space(Path::new("/"));
        let raw = important_available(Path::new("/"));
        eprintln!(
            "total={} free={} important_available={raw:?} kept={:?}",
            volume.total, volume.free, volume.available
        );
        if let Some(available) = volume.available {
            assert!(available > volume.free && available <= volume.total);
        }
        // A folder is not a volume root, so it gets no volume figures.
        assert_eq!(volume_space(&std::env::temp_dir()).available, None);
        assert_eq!(important_available(Path::new("")), None);
    }

    #[test]
    fn volume_fullness_recognizes_live_boot_data_and_root_aliases() {
        for path in ["/", "/System/Volumes/Data"] {
            let volume = volume_space(Path::new(path));
            assert!(volume.total > 0, "{path}");
            assert!(
                volume.root_used.is_some_and(|used| used <= volume.total),
                "{path}"
            );
        }
        let dir = std::env::temp_dir().join(format!("spacetree-volume-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let alias = dir.join("disk");
        std::os::unix::fs::symlink("/", &alias).unwrap();
        let used = local_volume_used(&alias, &root_stats(), 100 * 4096);
        fs::remove_file(alias).unwrap();
        fs::remove_dir(dir).unwrap();
        assert_eq!(used, Some(100 * 4096));
    }
}

#[cfg(test)]
mod whole_volume_tests {
    use super::*;

    #[test]
    fn open_dir_refuses_a_folder_swapped_for_a_symlink() {
        let dir = temp_tree();
        let (listed, other) = (dir.join("listed"), dir.join("other"));
        fs::create_dir_all(&listed).unwrap();
        fs::create_dir_all(&other).unwrap();
        let meta = fs::metadata(&listed).unwrap();
        assert!(open_dir(&listed, dev_id(&meta), meta.ino()).is_ok());
        // After the listing, the name becomes a symlink to another folder on
        // the same volume. Following it must not walk that folder instead.
        fs::remove_dir(&listed).unwrap();
        std::os::unix::fs::symlink(&other, &listed).unwrap();
        let swapped = open_dir(&listed, dev_id(&meta), meta.ino());
        fs::remove_dir_all(&dir).unwrap();
        assert!(swapped.is_err());
    }

    fn temp_tree() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spacetree-whole-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("mnt/ext")).unwrap();
        fs::write(dir.join("keep.bin"), vec![7u8; 8192]).unwrap();
        fs::write(dir.join("mnt/ext/other_disk.bin"), vec![7u8; 65536]).unwrap();
        dir
    }

    #[test]
    fn skip_set_drops_the_root_and_maps_data_mounts_through_firmlinks() {
        let mounts = vec![
            PathBuf::from("/"),
            PathBuf::from("/dev"),
            PathBuf::from("/System/Volumes/Data"),
            PathBuf::from("/System/Volumes/Data/Volumes/Ext"),
        ];
        let set = skip_set(Path::new("/"), mounts.clone());
        assert!(!set.contains(Path::new("/")));
        assert!(set.contains(Path::new("/dev")));
        assert!(set.contains(Path::new("/Volumes/Ext")));
        assert!(set.contains(Path::new("/System/Volumes/Data/Volumes/Ext")));
        let set = skip_set(Path::new("/System/Volumes/Data"), mounts);
        assert!(!set.contains(Path::new("/System/Volumes/Data")));
        assert!(!set.contains(Path::new("/Volumes/Ext")));
    }

    #[test]
    fn whole_volume_walk_skips_other_mounts_and_shows_hidden_space() {
        let dir = temp_tree();
        let skip: HashSet<PathBuf> = [dir.join("mnt/ext")].into_iter().collect();
        let volume = VolumeSpace {
            total: 1 << 30,
            free: 1 << 29,
            available: Some(3 << 28),
            root_used: Some(1 << 20),
        };
        let mut result = scan_inner(&dir, volume, &skip).unwrap();
        let walked = result.root.size;
        let keep = fs::metadata(dir.join("keep.bin")).unwrap().blocks() * 512;
        assert_eq!(walked, keep, "a skipped mount adds nothing");
        // Used 1 MiB, of which the volume itself holds 768 KiB on disk.
        add_hidden_space(&mut result, 1 << 20, 3 << 18);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(result.root.size, 1 << 20, "root matches the volume's used");
        assert_eq!(result.hidden, (1 << 20) - walked);
        assert_eq!(
            result.hidden_outside,
            1 << 18,
            "used beyond the volume's own"
        );
        let hidden = result
            .root
            .children
            .iter()
            .find(|c| c.name == HIDDEN_NAME)
            .unwrap();
        assert_eq!(hidden.size, result.hidden);
        assert_eq!(hidden.color_ext, HIDDEN_KEY);
        assert_eq!(hidden.files, 0);
        assert_eq!(result.volume_purgeable(), Some(1 << 28));
        assert_eq!(result.volume_on_disk, Some(1 << 20));
        assert_eq!(result.volume_used, Some(1 << 28), "capacity - available");
        let unknown = VolumeSpace {
            available: None,
            ..volume
        };
        assert_eq!(unknown.shown_used(), Some(1 << 20), "falls back to on disk");
    }

    #[test]
    fn a_root_reached_through_a_symlink_still_skips_other_mounts() {
        let dir = temp_tree();
        let alias = dir.with_extension("alias");
        let _ = fs::remove_file(&alias);
        std::os::unix::fs::symlink(&dir, &alias).unwrap();
        let real = fs::canonicalize(&dir).unwrap();
        let skip: HashSet<PathBuf> = [real.join("mnt/ext")].into_iter().collect();
        let result = scan_inner(&alias, VolumeSpace::default(), &skip).unwrap();
        fs::remove_file(&alias).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        let keep = result.root.children.iter().find(|c| c.name == "keep.bin");
        assert_eq!(Some(result.root.size), keep.map(|c| c.size));
    }

    #[test]
    fn a_second_root_adds_only_folders_the_first_walk_did_not_reach() {
        // data/ stands for the Data volume, twin/ for `/`: `shared` and
        // `part/linked` are the same folders under both (a firmlink), `own`
        // and `part/apart` exist only under data/.
        let dir = temp_tree().with_extension("twin");
        let _ = fs::remove_dir_all(&dir);
        let (data, twin) = (dir.join("data"), dir.join("twin"));
        for sub in ["shared", "own", "part/linked", "part/apart", "empty"] {
            fs::create_dir_all(data.join(sub)).unwrap();
        }
        fs::create_dir_all(twin.join("part")).unwrap();
        fs::write(data.join("shared/s.bin"), vec![1u8; 8192]).unwrap();
        fs::write(data.join("own/o.bin"), vec![1u8; 4096]).unwrap();
        fs::write(data.join("part/linked/l.bin"), vec![1u8; 8192]).unwrap();
        fs::write(data.join("part/apart/a.bin"), vec![1u8; 4096]).unwrap();
        std::os::unix::fs::symlink(data.join("shared"), twin.join("shared")).unwrap();
        std::os::unix::fs::symlink(data.join("part/linked"), twin.join("part/linked")).unwrap();

        let (seen, clones) = (Mutex::new(HashSet::new()), CloneBook::default());
        let shared = SharedBook::default();
        let (errors, refusals, skip) = (AtomicU64::new(0), Refusals::default(), HashSet::new());
        let walk = Walk {
            volume_total: 1 << 30,
            scan_root: &data,
            real_root: None,
            skip: &skip,
            seen: &seen,
            clones: &clones,
            shared: &shared,
            errors: &errors,
            refusals: &refusals,
            access: &std::sync::OnceLock::new(),
            me: effective_uid(),
            twin: Some((&data, &twin)),
            phase: 0,
        };
        let mut extra = walk.twin_root().unwrap();
        shared.settle(&mut extra, None, 1 << 30, &clones);
        let extra = present_data_only(extra, 1 << 30).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(extra.name, DATA_ONLY_NAME);
        let names: Vec<&str> = extra.children.iter().map(|c| c.name.as_str()).collect();
        assert!(
            names.contains(&"own") && names.contains(&"part"),
            "{names:?}"
        );
        assert!(
            !names.contains(&"shared"),
            "the same folder is not walked twice"
        );
        assert!(
            !names.contains(&"empty"),
            "nothing to show for an empty folder"
        );
        assert_eq!(extra.files, 2, "o.bin and a.bin only");
        let part = extra.children.iter().find(|c| c.name == "part").unwrap();
        assert_eq!(part.children.len(), 1);
        assert_eq!(part.children[0].name, "apart");

        let mut root = extra.clone();
        let before = root.size;
        adopt(&mut root, extra, 1 << 30);
        assert_eq!(root.size, before * 2);
    }

    #[test]
    fn a_file_with_two_names_counts_once() {
        let dir = temp_tree().with_extension("links");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("first.bin"), vec![3u8; 65536]).unwrap();
        fs::hard_link(dir.join("first.bin"), dir.join("second.bin")).unwrap();
        let one = fs::metadata(dir.join("first.bin")).unwrap().blocks() * 512;
        let result = scan_inner(&dir, VolumeSpace::default(), &HashSet::new()).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(result.root.size, one);
        assert_eq!(result.root.files, 2);
        assert_eq!(result.root.logical, 65536 * 2);
        let first = result
            .root
            .children
            .iter()
            .find(|c| c.name == "first.bin")
            .unwrap();
        let second = result
            .root
            .children
            .iter()
            .find(|c| c.name == "second.bin")
            .unwrap();
        // `first.bin` sorts ahead of `second.bin`, so it keeps the bytes.
        assert_eq!(first.size, one);
        assert_eq!(second.size, 0);
        assert_eq!(first.logical, 65536);
        assert_eq!(second.logical, 65536);
    }

    #[test]
    fn data_only_phase_keeps_shared_bytes_in_the_main_walk() {
        // `data/aaa/...` sorts ahead of `main/zzz/...`. A path-only order would
        // move the hard link into the Data-only row. Phase 0 must keep it.
        let dir = std::env::temp_dir().join(format!(
            "spacetree-phase-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        let (main, data) = (dir.join("main"), dir.join("data"));
        fs::create_dir_all(main.join("zzz")).unwrap();
        fs::create_dir_all(data.join("aaa")).unwrap();
        let keep = main.join("zzz/keep.bin");
        fs::write(&keep, vec![9u8; 65536]).unwrap();
        fs::hard_link(&keep, data.join("aaa/keep.bin")).unwrap();
        fs::write(main.join("zzz/own.bin"), vec![1u8; 4096]).unwrap();
        fs::write(data.join("aaa/own.bin"), vec![2u8; 4096]).unwrap();
        let shared_bytes = fs::metadata(&keep).unwrap().blocks() * 512;
        let main_own = fs::metadata(main.join("zzz/own.bin")).unwrap().blocks() * 512;
        let data_own = fs::metadata(data.join("aaa/own.bin")).unwrap().blocks() * 512;

        let seen = Mutex::new(HashSet::new());
        let clones = CloneBook::default();
        let shared = SharedBook::default();
        let errors = AtomicU64::new(0);
        let refusals = Refusals::default();
        let skip = HashSet::new();
        let access = std::sync::OnceLock::new();
        let main_meta = fs::symlink_metadata(&main).unwrap();
        let (mut main_node, _) = Walk {
            volume_total: 1 << 30,
            scan_root: &main,
            real_root: None,
            skip: &skip,
            seen: &seen,
            clones: &clones,
            shared: &shared,
            errors: &errors,
            refusals: &refusals,
            access: &access,
            me: effective_uid(),
            twin: None,
            phase: 0,
        }
        .dir(&main, &main_meta)
        .unwrap();
        let mut data_node = Walk {
            volume_total: 1 << 30,
            scan_root: &data,
            real_root: None,
            skip: &skip,
            seen: &seen,
            clones: &clones,
            shared: &shared,
            errors: &errors,
            refusals: &refusals,
            access: &access,
            me: effective_uid(),
            twin: Some((&data, &main)),
            phase: 1,
        }
        .twin_root()
        .unwrap();
        shared.settle(&mut main_node, Some(&mut data_node), 1 << 30, &clones);
        let data_node = present_data_only(data_node, 1 << 30).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        let main_zzz = main_node.children.iter().find(|c| c.name == "zzz").unwrap();
        let data_aaa = data_node.children.iter().find(|c| c.name == "aaa").unwrap();
        let size_of =
            |node: &Node, name: &str| node.children.iter().find(|c| c.name == name).unwrap().size;
        assert_eq!(size_of(main_zzz, "keep.bin"), shared_bytes);
        assert_eq!(size_of(data_aaa, "keep.bin"), 0);
        assert_eq!(size_of(main_zzz, "own.bin"), main_own);
        assert_eq!(size_of(data_aaa, "own.bin"), data_own);
        assert_eq!(main_node.size, shared_bytes + main_own);
        assert_eq!(data_node.size, data_own);
        assert_eq!(
            main_node.size + data_node.size,
            shared_bytes + main_own + data_own
        );
        assert_eq!(main_zzz.files, 2);
        assert_eq!(data_aaa.files, 2);
        assert_eq!(data_node.name, DATA_ONLY_NAME);
        let logical = |node: &Node, name: &str| {
            node.children
                .iter()
                .find(|c| c.name == name)
                .unwrap()
                .logical
        };
        assert_eq!(logical(main_zzz, "keep.bin"), 65536);
        assert_eq!(logical(data_aaa, "keep.bin"), 65536);
    }

    #[test]
    fn available_is_kept_only_when_it_adds_purgeable_space_to_free() {
        assert_eq!(known_available(Some(300), 200, 1000), Some(300));
        // No answer, zero, plain free space, or more than the volume holds.
        assert_eq!(known_available(None, 200, 1000), None);
        assert_eq!(known_available(Some(0), 200, 1000), None);
        assert_eq!(known_available(Some(200), 200, 1000), None);
        assert_eq!(known_available(Some(1001), 200, 1000), None);
    }

    #[test]
    fn walk_larger_than_used_adds_no_hidden_space() {
        let dir = temp_tree();
        let mut result = scan_inner(&dir, VolumeSpace::default(), &HashSet::new()).unwrap();
        let walked = result.root.size;
        add_hidden_space(&mut result, walked / 2, walked / 2);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(result.root.size, walked);
        assert_eq!(result.hidden, 0);
        assert!(result.root.children.iter().all(|c| c.name != HIDDEN_NAME));
    }

    #[test]
    fn hidden_outside_never_exceeds_hidden_or_goes_negative() {
        let dir = temp_tree();
        let mut result = scan_inner(&dir, VolumeSpace::default(), &HashSet::new()).unwrap();
        let walked = result.root.size;
        // Used beyond on-disk larger than the gap itself: all of it is outside.
        add_hidden_space(&mut result, walked + 1000, 0);
        assert_eq!((result.hidden, result.hidden_outside), (1000, 1000));
        let mut result = scan_inner(&dir, VolumeSpace::default(), &HashSet::new()).unwrap();
        // More purgeable than other volumes: used is below on-disk.
        add_hidden_space(&mut result, walked + 1000, walked + 5000);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!((result.hidden, result.hidden_outside), (1000, 0));
    }

    #[test]
    fn refusals_name_what_could_open_them() {
        let eacces = io::Error::from_raw_os_error(libc::EACCES);
        let me = 501;
        let kind = |owner| refusal_kind(&eacces, owner, me, DiskAccess::Granted);
        assert_eq!(kind(Some(0)), Refusal::System, "root's folder");
        assert_eq!(kind(Some(89)), Refusal::System, "a daemon account's folder");
        assert_eq!(kind(Some(0xFFFF_FFFE)), Refusal::System, "nobody on macOS");
        assert_eq!(
            kind(Some(FIRST_USER_UID + 2)),
            Refusal::Permissions,
            "another user"
        );
        assert_eq!(kind(Some(me)), Refusal::Permissions, "own folder without r");
        assert_eq!(kind(None), Refusal::Permissions, "owner unknown");
        let eperm = io::Error::from_raw_os_error(libc::EPERM);
        let by_access = |access| refusal_kind(&eperm, Some(me), me, access);
        if cfg!(target_os = "macos") {
            assert_eq!(by_access(DiskAccess::Denied), Refusal::Privacy);
            assert_eq!(by_access(DiskAccess::Unknown), Refusal::Unknown);
            assert_eq!(by_access(DiskAccess::Granted), Refusal::Protected);
        } else {
            assert_eq!(by_access(DiskAccess::Denied), Refusal::Permissions);
        }
    }
}

/// TEMPORARY scan diagnostics (SPACETREE_SCAN_STATS=1). Not for merge.
pub(crate) mod diag {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::OnceLock;
    macro_rules! counters { ($($n:ident),*) => { $(pub static $n: AtomicU64 = AtomicU64::new(0);)* pub fn dump(label: &str, ms: u128) { if !on() { return; } let mut line = format!("STATS {label} ms={ms}"); $( line.push_str(&format!(" {}={}", stringify!($n).to_lowercase(), $n.load(Relaxed))); )* eprintln!("{line}"); } } }
    counters!(
        FILES,
        DIRS,
        MAY_SHARE,
        CAND_NLINK,
        CAND_PRIVATE,
        CAND_NOPRIV_CLONE,
        CAND_US,
        EXT_CALLS,
        EXT_US,
        RECORD_US,
        STORE_EXT_CALLS,
        STORE_EXT_US,
        SORT_MS,
        CREDIT_MS,
        RECOLOR_MS,
        EXT_BOOK_ENTRIES
    );
    pub fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("SPACETREE_SCAN_STATS").is_some())
    }
    pub fn all_extents() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("SPACETREE_ALL_EXTENTS").is_some())
    }
    pub fn add(c: &AtomicU64, n: u64) {
        c.fetch_add(n, Relaxed);
    }
    pub fn since(c: &AtomicU64, t: std::time::Instant) {
        c.fetch_add(t.elapsed().as_micros() as u64, Relaxed);
    }
    pub fn time<T>(label: &str, f: impl FnOnce() -> T) -> T {
        let t = std::time::Instant::now();
        let out = f();
        dump(label, t.elapsed().as_millis());
        out
    }
}
