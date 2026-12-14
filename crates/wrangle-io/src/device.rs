//! Physical device identity (plan §3.7).
//!
//! A card is SAFE TO FORMAT only when verified copies exist on N distinct
//! *physical* devices. A volume id (`st_dev`, volume serial) is not enough:
//! two partitions, two APFS volumes in one container, or two LVM volumes on
//! one disk all have different volume ids but die together.
//!
//! [`physical_devices`] maps a path to the set of physical devices that hold
//! it (an APFS container, LVM volume or md array can span several), and
//! [`same_physical`] decides whether two destinations share any of them. The
//! rule is conservative: when identity can't be established the result is
//! [`PhysicalDevice::Unknown`], and two sets that both contain `Unknown`
//! count as the same device.
//!
//! A mounted disk image (`hdiutil`, `diskutil image`, Linux loop devices)
//! resolves to the device that holds the image file, through any nesting. An
//! image that can't be followed (a VHD on Windows, a deleted or hidden image
//! file) is a [`PhysicalDevice::VirtualDisk`]: it counts as the same device
//! as every other one, because it can be on any of them.

use serde::Serialize;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

/// One physical device a path lives on.
#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PhysicalDevice {
    /// A local disk (whole disk, never a partition or volume).
    Disk {
        /// Stable identity: `serial:…`, `wwid:…`, `uuid:…`, or, when the
        /// device reports none, `bsd:…` / `dev:…` / `drive:…` (the OS name,
        /// only stable while the disk stays attached).
        id: String,
        /// macOS BSD name of the whole disk (`disk4`), Linux kernel name
        /// (`sda`, `nvme0n1`), Windows `PhysicalDriveN`.
        bsd_or_kernel_name: String,
        /// Spinning disk? `None` when the OS doesn't say.
        rotational: Option<bool>,
        /// Removable or ejectable media? `None` when the OS doesn't say.
        removable: Option<bool>,
    },
    /// A network share. Shares on the same server count as one device.
    Network { server: String, share: String },
    /// Identity could not be established. Conservative: same as any other
    /// `Unknown`.
    Unknown { hint: String },
    /// Storage that isn't a drive of its own: a disk image whose own drive
    /// could not be found (it can be on any of the others), or memory.
    /// Never a separate copy. Since API 1.1.
    VirtualDisk { hint: String },
}

impl PhysicalDevice {
    /// Is this a particular, known device?
    pub fn is_identified(&self) -> bool {
        matches!(
            self,
            PhysicalDevice::Disk { .. } | PhysicalDevice::Network { .. }
        )
    }
}

/// How many images inside images are followed.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const MAX_NESTED_IMAGES: u32 = 8;

/// The devices behind a mounted disk image: those of its image file.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn image_devices(file: Option<&Path>, nested: u32) -> DeviceSet {
    let hint = match file {
        Some(f) if nested < MAX_NESTED_IMAGES => match imp::devices_at(f, nested + 1) {
            Ok(set) => return set,
            Err(e) => format!("disk image {}: {e}", f.display()),
        },
        Some(f) => format!("disk image {}: nested too deep", f.display()),
        None => "disk image without an image file".into(),
    };
    DeviceSet::virtual_disk(hint)
}

/// The set of physical devices a path lives on.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(transparent)]
pub struct DeviceSet(BTreeSet<PhysicalDevice>);

impl DeviceSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, d: PhysicalDevice) -> bool {
        self.0.insert(d)
    }

    pub fn iter(&self) -> impl Iterator<Item = &PhysicalDevice> {
        self.0.iter()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// True if any member is [`PhysicalDevice::Unknown`] or
    /// [`PhysicalDevice::VirtualDisk`], or the set is empty (an empty set
    /// proves nothing, so it is treated as unknown).
    pub fn has_unknown(&self) -> bool {
        self.0.is_empty() || self.0.iter().any(|d| !d.is_identified())
    }

    fn unknown(hint: impl Into<String>) -> Self {
        let mut s = Self::new();
        s.insert(PhysicalDevice::Unknown { hint: hint.into() });
        s
    }
}

impl DeviceSet {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn virtual_disk(hint: impl Into<String>) -> Self {
        let mut s = Self::new();
        s.insert(PhysicalDevice::VirtualDisk { hint: hint.into() });
        s
    }
}

impl FromIterator<PhysicalDevice> for DeviceSet {
    fn from_iter<I: IntoIterator<Item = PhysicalDevice>>(iter: I) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl<'a> IntoIterator for &'a DeviceSet {
    type Item = &'a PhysicalDevice;
    type IntoIter = std::collections::btree_set::Iter<'a, PhysicalDevice>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// Filesystem of the volume a path lives on.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FsType {
    Apfs,
    Hfs,
    Exfat,
    /// FAT12/16/32 (`msdos` on macOS, `vfat` on Linux).
    Fat,
    Ntfs,
    Ext4,
    Smb,
    Nfs,
    Other(String),
}

impl FsType {
    /// Maps an OS filesystem name (macOS `f_fstypename`, Linux mountinfo
    /// type, Windows `GetVolumeInformationW` name) to an [`FsType`].
    pub fn from_os_name(name: &str) -> Self {
        match name.to_ascii_lowercase().as_str() {
            "apfs" => Self::Apfs,
            "hfs" | "hfsplus" => Self::Hfs,
            "exfat" => Self::Exfat,
            "msdos" | "vfat" | "fat" | "fat12" | "fat16" | "fat32" => Self::Fat,
            "ntfs" | "ntfs3" => Self::Ntfs,
            "ext4" => Self::Ext4,
            "smbfs" | "cifs" | "smb3" | "smb2" => Self::Smb,
            "nfs" | "nfs4" => Self::Nfs,
            _ => Self::Other(name.to_string()),
        }
    }
}

/// The physical devices that hold `path`. `path` must exist.
pub fn physical_devices(path: &Path) -> io::Result<DeviceSet> {
    imp::physical_devices(path)
}

/// The filesystem type of the volume that holds `path`. `path` must exist.
pub fn filesystem_type(path: &Path) -> io::Result<FsType> {
    imp::filesystem_type(path)
}

/// A mounted volume and the names a preset can use for it (plan §4, §5.4:
/// destinations by volume label or UUID, never by drive letter or mount
/// point).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Volume {
    pub mount: std::path::PathBuf,
    pub label: Option<String>,
    /// As the OS reports it: macOS DiskArbitration volume UUID, Linux
    /// `/dev/disk/by-uuid` (filesystem UUID or FAT/exFAT serial), Windows
    /// volume GUID.
    pub uuid: Option<String>,
    pub fs: FsType,
}

/// Every mounted volume a destination can be on: local drives, and on
/// macOS also network shares mounted in `/Volumes`.
pub fn volumes() -> io::Result<Vec<Volume>> {
    imp::volumes()
}

/// Picks the one volume a preset names, by UUID (case-insensitive, braces
/// ignored) or else by exact label. Errors say why: not mounted, or more
/// than one volume with that label (use the UUID).
pub fn find_volume<'a>(
    vols: &'a [Volume],
    label: Option<&str>,
    uuid: Option<&str>,
) -> Result<&'a Volume, String> {
    let norm = |u: &str| {
        u.trim_matches(|c| c == '{' || c == '}')
            .to_ascii_lowercase()
    };
    let hits: Vec<&Volume> = match (uuid, label) {
        (Some(u), _) => vols
            .iter()
            .filter(|v| v.uuid.as_deref().is_some_and(|x| norm(x) == norm(u)))
            .collect(),
        (None, Some(l)) => vols
            .iter()
            .filter(|v| v.label.as_deref() == Some(l))
            .collect(),
        (None, None) => return Err("a volume needs a label or a uuid".into()),
    };
    let what = match (uuid, label) {
        (Some(u), Some(l)) => format!("volume {l:?} (uuid {u})"),
        (Some(u), None) => format!("volume with uuid {u}"),
        (None, Some(l)) => format!("volume {l:?}"),
        (None, None) => unreachable!(),
    };
    match hits.as_slice() {
        [one] => Ok(one),
        [] => Err(format!("{what} is not mounted")),
        many => Err(format!(
            "{what} is ambiguous: mounted at {}. Name it by uuid instead",
            many.iter()
                .map(|v| v.mount.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// True if `a` and `b` may share a physical device. Unknown identity is
/// never proof of a distinct device: [`PhysicalDevice::Unknown`],
/// [`PhysicalDevice::VirtualDisk`] and an empty set overlap with everything.
/// Two network shares overlap when their servers are the same machine, or
/// when that can't be told (a name that doesn't resolve); a share served by
/// this machine itself overlaps with its disks.
pub fn same_physical(a: &DeviceSet, b: &DeviceSet) -> bool {
    if a.is_empty() || b.is_empty() {
        return true;
    }
    a.iter().any(|x| b.iter().any(|y| overlaps(x, y, false)))
}

/// Like [`same_physical`], for when someone signed off on counting devices
/// of unknown identity as separate: only positively identified devices are
/// compared, and network servers whose names don't resolve are taken to be
/// the machines they name.
pub fn same_physical_signed(a: &DeviceSet, b: &DeviceSet) -> bool {
    let known = |s: &DeviceSet| -> Vec<PhysicalDevice> {
        s.iter().filter(|d| d.is_identified()).cloned().collect()
    };
    let (ka, kb) = (known(a), known(b));
    ka.iter().any(|x| kb.iter().any(|y| overlaps(x, y, true)))
}

fn overlaps(x: &PhysicalDevice, y: &PhysicalDevice, signed: bool) -> bool {
    use PhysicalDevice::*;
    match (x, y) {
        (
            Disk {
                id: ia,
                bsd_or_kernel_name: na,
                ..
            },
            Disk {
                id: ib,
                bsd_or_kernel_name: nb,
                ..
            },
        ) => ia == ib || (!na.is_empty() && na == nb),
        (Network { server: sa, .. }, Network { server: sb, .. }) => {
            if sa.eq_ignore_ascii_case(sb) {
                return true;
            }
            match (resolve(sa), resolve(sb)) {
                (Some(a), Some(b)) => a.iter().any(|x| b.contains(x)),
                // Can't tell (a Bonjour service name, no network): the same
                // NAS may be mounted under two names.
                _ => !signed,
            }
        }
        (Network { server, .. }, Disk { .. }) | (Disk { .. }, Network { server, .. }) => {
            resolve(server).is_some_and(|ips| ips.iter().any(|ip| ip.is_loopback()))
        }
        (Unknown { .. }, _) | (_, Unknown { .. }) => true,
        (VirtualDisk { .. }, _) | (_, VirtualDisk { .. }) => true,
    }
}

/// The addresses a network server name resolves to, cached for the life of
/// the process. `None` when it doesn't resolve.
fn resolve(server: &str) -> Option<Vec<std::net::IpAddr>> {
    use std::collections::HashMap;
    use std::net::ToSocketAddrs;
    use std::sync::Mutex;
    static CACHE: Mutex<Option<HashMap<String, Option<Vec<std::net::IpAddr>>>>> = Mutex::new(None);
    let key = server.to_ascii_lowercase();
    let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hit) = g.get_or_insert_with(HashMap::new).get(&key) {
        return hit.clone();
    }
    let host = key.trim_start_matches('[').trim_end_matches(']');
    let found = (host, 0u16)
        .to_socket_addrs()
        .ok()
        .map(|a| a.map(|s| s.ip()).collect::<Vec<_>>())
        .filter(|v| !v.is_empty());
    g.as_mut().expect("set").insert(key, found.clone());
    found
}

/// Splits a network mount source into `(server, share)`.
///
/// Handles `//[domain;][user@]server[:port]/share/...` (SMB, AFP),
/// `\\server\share`, `scheme://[user@]server/share` (WebDAV, smb://) and
/// `server:/export` (NFS, including `[ipv6]:/export`).
#[cfg_attr(windows, allow(dead_code))]
fn parse_network_source(src: &str) -> (String, String) {
    let src = src.trim();
    let rest = if let Some(i) = src.find("://") {
        Some(&src[i + 3..])
    } else if src.starts_with("//") || src.starts_with("\\\\") {
        Some(src.trim_start_matches(['/', '\\']))
    } else {
        None
    };
    if let Some(rest) = rest {
        let (auth, share) = match rest.find(['/', '\\']) {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        let host = auth.rsplit('@').next().unwrap_or(auth);
        let host = strip_port(host);
        let share = share.split(['/', '\\']).next().unwrap_or("");
        return (host.to_ascii_lowercase(), share.to_string());
    }
    // NFS: server:/export, [v6addr]:/export
    if let Some(stripped) = src.strip_prefix('[') {
        if let Some(end) = stripped.find(']') {
            let host = &stripped[..end];
            let export = stripped[end + 1..].trim_start_matches(':');
            return (host.to_ascii_lowercase(), export.to_string());
        }
    }
    if let Some(i) = src.find(":/") {
        return (src[..i].to_ascii_lowercase(), src[i + 1..].to_string());
    }
    (src.to_ascii_lowercase(), String::new())
}

#[cfg_attr(windows, allow(dead_code))]
fn strip_port(host: &str) -> &str {
    match host.rfind(':') {
        Some(i)
            if host[i + 1..].bytes().all(|b| b.is_ascii_digit()) && !host[..i].contains(':') =>
        {
            &host[..i]
        }
        _ => host,
    }
}

/// The path in a `file://` URL, percent-decoded.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn file_url_path(url: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let rest = url.strip_prefix("file://")?;
    let raw = &rest.as_bytes()[rest.find('/')?..];
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' {
            let hex = std::str::from_utf8(raw.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    Some(std::ffi::OsString::from_vec(out).into())
}

// ---------------------------------------------------------------------------
// Linux mountinfo parsing (pure, so it is unit-tested on every platform)
// ---------------------------------------------------------------------------

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct MountInfo {
    major: u32,
    minor: u32,
    mount_point: String,
    fstype: String,
    source: String,
}

#[cfg(any(target_os = "linux", test))]
fn parse_mountinfo(text: &str) -> Vec<MountInfo> {
    text.lines()
        .filter_map(|line| {
            // id parent major:minor root mount_point opts [optional...] - fstype source superopts
            let (pre, post) = line.split_once(" - ")?;
            let pre: Vec<&str> = pre.split(' ').collect();
            let post: Vec<&str> = post.split(' ').collect();
            let (major, minor) = pre.get(2)?.split_once(':')?;
            Some(MountInfo {
                major: major.parse().ok()?,
                minor: minor.parse().ok()?,
                mount_point: unescape_mountinfo(pre.get(4)?),
                fstype: (*post.first()?).to_string(),
                source: unescape_mountinfo(post.get(1).copied().unwrap_or("")),
            })
        })
        .collect()
}

/// udev escapes characters in `/dev/disk/by-label` names as `\xNN`.
#[cfg(any(target_os = "linux", test))]
fn unescape_udev(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && b.get(i + 1) == Some(&b'x') && i + 4 <= b.len() {
            let hex = std::str::from_utf8(&b[i + 2..i + 4]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// mountinfo escapes space, tab, newline and backslash as `\ooo`.
#[cfg(any(target_os = "linux", test))]
fn unescape_mountinfo(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Picks the mount for a file: same device number and the longest mount
/// point that is a prefix of `path` (several mounts may share a device, e.g.
/// bind mounts). Falls back to the longest prefix on any device.
#[cfg(any(target_os = "linux", test))]
fn pick_mount<'a>(
    mounts: &'a [MountInfo],
    major: u32,
    minor: u32,
    path: &Path,
) -> Option<&'a MountInfo> {
    let is_prefix = |m: &MountInfo| path.starts_with(&m.mount_point);
    let longest =
        |it: &mut dyn Iterator<Item = &'a MountInfo>| it.max_by_key(|m| m.mount_point.len());
    longest(
        &mut mounts
            .iter()
            .filter(|m| m.major == major && m.minor == minor && is_prefix(m)),
    )
    .or_else(|| {
        longest(
            &mut mounts
                .iter()
                .filter(|m| m.major == major && m.minor == minor),
        )
    })
    .or_else(|| longest(&mut mounts.iter().filter(|m| is_prefix(m))))
}

// ---------------------------------------------------------------------------
// macOS: statfs -> BSD name -> IOKit registry walk
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::collections::HashSet;
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    type CFTypeRef = *const c_void;
    type CFIndex = isize;
    type IoObject = u32;

    const UTF8: u32 = 0x0800_0100;
    const ITERATE_RECURSIVELY: u32 = 1;
    const ITERATE_PARENTS: u32 = 2;
    const PLANE: &CStr = c"IOService";

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: CFTypeRef);
        fn CFGetTypeID(cf: CFTypeRef) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFDataGetTypeID() -> usize;
        fn CFDataGetBytePtr(d: CFTypeRef) -> *const u8;
        fn CFDataGetLength(d: CFTypeRef) -> CFIndex;
        fn CFDictionaryGetTypeID() -> usize;
        fn CFBooleanGetValue(b: CFTypeRef) -> u8;
        fn CFDictionaryGetValue(d: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
        fn CFStringCreateWithCString(alloc: CFTypeRef, s: *const c_char, enc: u32) -> CFTypeRef;
        fn CFStringGetLength(s: CFTypeRef) -> CFIndex;
        fn CFStringGetMaximumSizeForEncoding(len: CFIndex, enc: u32) -> CFIndex;
        fn CFStringGetCString(s: CFTypeRef, buf: *mut c_char, size: CFIndex, enc: u32) -> u8;
    }

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOBSDNameMatching(main_port: u32, options: u32, bsd_name: *const c_char) -> *mut c_void;
        fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> IoObject;
        fn IORegistryEntryGetParentIterator(
            entry: IoObject,
            plane: *const c_char,
            it: *mut IoObject,
        ) -> i32;
        fn IOIteratorNext(it: IoObject) -> IoObject;
        fn IOObjectRelease(o: IoObject) -> i32;
        fn IOObjectConformsTo(o: IoObject, class: *const c_char) -> i32;
        fn IORegistryEntryCreateCFProperty(
            entry: IoObject,
            key: CFTypeRef,
            alloc: CFTypeRef,
            options: u32,
        ) -> CFTypeRef;
        fn IORegistryEntrySearchCFProperty(
            entry: IoObject,
            plane: *const c_char,
            key: CFTypeRef,
            alloc: CFTypeRef,
            options: u32,
        ) -> CFTypeRef;
        fn IORegistryEntryGetRegistryEntryID(entry: IoObject, id: *mut u64) -> i32;
    }

    /// Owned IOKit object reference.
    struct Obj(IoObject);
    impl Drop for Obj {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: we own one reference.
                unsafe { IOObjectRelease(self.0) };
            }
        }
    }

    /// Owned CoreFoundation reference (create rule).
    struct Cf(CFTypeRef);
    impl Drop for Cf {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: we own one reference.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cfstr(s: &CStr) -> Cf {
        // SAFETY: valid NUL-terminated UTF-8.
        Cf(unsafe { CFStringCreateWithCString(std::ptr::null(), s.as_ptr(), UTF8) })
    }

    /// Reads a borrowed CFString. Returns None for other types.
    fn cf_string(v: CFTypeRef) -> Option<String> {
        // SAFETY: v is a valid CF object or null (checked).
        unsafe {
            if v.is_null() || CFGetTypeID(v) != CFStringGetTypeID() {
                return None;
            }
            let max = CFStringGetMaximumSizeForEncoding(CFStringGetLength(v), UTF8) + 1;
            let mut buf = vec![0 as c_char; max as usize];
            if CFStringGetCString(v, buf.as_mut_ptr(), max, UTF8) == 0 {
                return None;
            }
            Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
        }
    }

    /// Reads a borrowed CFData holding a path (NUL-terminated or not).
    fn cf_path(v: CFTypeRef) -> Option<PathBuf> {
        // SAFETY: v is a valid CF object or null (checked); the bytes live
        // as long as v.
        let bytes = unsafe {
            if v.is_null() || CFGetTypeID(v) != CFDataGetTypeID() {
                return None;
            }
            let (p, n) = (CFDataGetBytePtr(v), CFDataGetLength(v));
            if p.is_null() || n <= 0 {
                return None;
            }
            std::slice::from_raw_parts(p, n as usize)
        };
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..end])))
    }

    fn cf_bool(v: CFTypeRef) -> Option<bool> {
        // SAFETY: v is a valid CF object or null (checked).
        unsafe {
            if v.is_null() || CFGetTypeID(v) != CFBooleanGetTypeID() {
                return None;
            }
            Some(CFBooleanGetValue(v) != 0)
        }
    }

    /// Borrowed lookup in a CFDictionary.
    fn dict_get(dict: CFTypeRef, key: &CStr) -> CFTypeRef {
        // SAFETY: dict is valid (type checked), key lives for the call.
        unsafe {
            if dict.is_null() || CFGetTypeID(dict) != CFDictionaryGetTypeID() {
                return std::ptr::null();
            }
            let k = cfstr(key);
            CFDictionaryGetValue(dict, k.0)
        }
    }

    fn prop(o: &Obj, key: &CStr) -> Cf {
        let k = cfstr(key);
        // SAFETY: valid registry entry and key.
        Cf(unsafe { IORegistryEntryCreateCFProperty(o.0, k.0, std::ptr::null(), 0) })
    }

    /// Searches `key` on `o` and then its ancestors.
    fn search_up(o: &Obj, key: &CStr) -> Cf {
        let k = cfstr(key);
        // SAFETY: valid registry entry, plane and key.
        Cf(unsafe {
            IORegistryEntrySearchCFProperty(
                o.0,
                PLANE.as_ptr(),
                k.0,
                std::ptr::null(),
                ITERATE_RECURSIVELY | ITERATE_PARENTS,
            )
        })
    }

    fn is_media(o: &Obj) -> bool {
        // SAFETY: valid entry, valid class name.
        unsafe { IOObjectConformsTo(o.0, c"IOMedia".as_ptr()) != 0 }
    }

    fn entry_id(o: &Obj) -> u64 {
        let mut id = 0;
        // SAFETY: valid entry and out pointer.
        unsafe { IORegistryEntryGetRegistryEntryID(o.0, &mut id) };
        id
    }

    fn parents(o: &Obj) -> Vec<Obj> {
        let mut it: IoObject = 0;
        // SAFETY: valid entry, plane and out pointer.
        if unsafe { IORegistryEntryGetParentIterator(o.0, PLANE.as_ptr(), &mut it) } != 0 {
            return Vec::new();
        }
        let it = Obj(it);
        let mut out = Vec::new();
        loop {
            // SAFETY: valid iterator; returns an owned reference or 0.
            let p = unsafe { IOIteratorNext(it.0) };
            if p == 0 {
                break;
            }
            out.push(Obj(p));
        }
        out
    }

    /// The nearest IOMedia objects above `o` along every parent path.
    fn media_above(o: &Obj, seen: &mut HashSet<u64>) -> Vec<Obj> {
        let mut found = Vec::new();
        let mut stack = parents(o);
        while let Some(p) = stack.pop() {
            if !seen.insert(entry_id(&p)) {
                continue;
            }
            if is_media(&p) {
                found.push(p);
            } else {
                stack.extend(parents(&p));
            }
        }
        found
    }

    /// Topmost IOMedia objects (whole physical disks) under `o`. Walking up
    /// from an APFS volume passes its container and reaches every physical
    /// store's whole disk; a disk image's whole disk has no IOMedia above it.
    fn physical_wholes(start: Obj) -> Vec<Obj> {
        let mut seen = HashSet::new();
        seen.insert(entry_id(&start));
        let mut out = Vec::new();
        let mut work = vec![start];
        while let Some(m) = work.pop() {
            let above = media_above(&m, &mut seen);
            if above.is_empty() {
                out.push(m);
            } else {
                work.extend(above);
            }
        }
        out
    }

    fn describe(whole: &Obj) -> PhysicalDevice {
        let bsd = cf_string(prop(whole, c"BSD Name").0).unwrap_or_default();
        let removable = cf_bool(prop(whole, c"Removable").0);
        let ejectable = cf_bool(prop(whole, c"Ejectable").0);
        let removable = match (removable, ejectable) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(false) || b.unwrap_or(false)),
        };
        let chars = search_up(whole, c"Device Characteristics");
        let serial = cf_string(dict_get(chars.0, c"Serial Number"))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let rotational = match cf_string(dict_get(chars.0, c"Medium Type")).as_deref() {
            Some("Rotational") => Some(true),
            Some("Solid State") => Some(false),
            _ => None,
        };
        let uuid = cf_string(prop(whole, c"UUID").0).filter(|s| !s.is_empty());
        let id = match (serial, uuid) {
            (Some(s), _) => format!("serial:{s}"),
            (None, Some(u)) => format!("uuid:{u}"),
            (None, None) => format!("bsd:{bsd}"),
        };
        PhysicalDevice::Disk {
            id,
            bsd_or_kernel_name: bsd,
            rotational,
            removable,
        }
    }

    /// `None`: `whole` is a real disk. Otherwise it is a disk image, with
    /// its image file (a bundle is a folder) if there is one; a RAM disk has
    /// none. The two disk image drivers of macOS report it differently.
    fn image_file(whole: &Obj) -> Option<Option<PathBuf>> {
        let url = cf_string(search_up(whole, c"DiskImageURL").0);
        let path = cf_path(search_up(whole, c"image-path").0);
        let protocol = search_up(whole, c"Protocol Characteristics");
        let get = |k| cf_string(dict_get(protocol.0, k));
        // "Virtual Interface" alone can also be a virtual machine's disk.
        let is_virtual = get(c"Physical Interconnect").as_deref() == Some("Virtual Interface")
            && matches!(
                get(c"Physical Interconnect Location").as_deref(),
                Some("File" | "RAM")
            );
        if url.is_none() && path.is_none() && !is_virtual {
            return None;
        }
        Some(
            url.as_deref()
                .and_then(file_url_path)
                .or(path)
                .filter(|p| p.is_absolute()),
        )
    }

    struct Statfs {
        fstype: String,
        from: String,
    }

    fn statfs(path: &Path) -> io::Result<Statfs> {
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: valid C string and out pointer.
        if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the kernel NUL-terminates both fields.
        let s = |a: &[c_char]| {
            unsafe { CStr::from_ptr(a.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        };
        Ok(Statfs {
            fstype: s(&st.f_fstypename),
            from: s(&st.f_mntfromname),
        })
    }

    pub fn filesystem_type(path: &Path) -> io::Result<FsType> {
        Ok(FsType::from_os_name(&statfs(path)?.fstype))
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFUUIDCreateString(alloc: CFTypeRef, uuid: CFTypeRef) -> CFTypeRef;
        fn CFUUIDGetTypeID() -> usize;
    }

    #[link(name = "DiskArbitration", kind = "framework")]
    extern "C" {
        fn DASessionCreate(alloc: CFTypeRef) -> CFTypeRef;
        fn DADiskCreateFromBSDName(
            alloc: CFTypeRef,
            session: CFTypeRef,
            name: *const c_char,
        ) -> CFTypeRef;
        fn DADiskCopyDescription(disk: CFTypeRef) -> CFTypeRef;
        static kDADiskDescriptionVolumeNameKey: CFTypeRef;
        static kDADiskDescriptionVolumeUUIDKey: CFTypeRef;
    }

    /// (label, uuid) of a mounted volume from DiskArbitration.
    fn da_names(session: &Cf, bsd: &str) -> (Option<String>, Option<String>) {
        let Ok(c) = CString::new(bsd) else {
            return (None, None);
        };
        // SAFETY: valid session and C string; the results follow the create
        // rule and are released by `Cf`; dictionary values are borrowed.
        unsafe {
            let disk = Cf(DADiskCreateFromBSDName(
                std::ptr::null(),
                session.0,
                c.as_ptr(),
            ));
            if disk.0.is_null() {
                return (None, None);
            }
            let desc = Cf(DADiskCopyDescription(disk.0));
            if desc.0.is_null() {
                return (None, None);
            }
            let label = cf_string(CFDictionaryGetValue(
                desc.0,
                kDADiskDescriptionVolumeNameKey,
            ));
            let u = CFDictionaryGetValue(desc.0, kDADiskDescriptionVolumeUUIDKey);
            let uuid = if !u.is_null() && CFGetTypeID(u) == CFUUIDGetTypeID() {
                let s = Cf(CFUUIDCreateString(std::ptr::null(), u));
                cf_string(s.0)
            } else {
                None
            };
            (label, uuid)
        }
    }

    pub fn volumes() -> io::Result<Vec<Volume>> {
        // SAFETY: a null buffer asks for the count; then a buffer of that
        // many entries (plus room for new mounts) is filled.
        let mut list: Vec<libc::statfs> = unsafe {
            let n = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT);
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            vec![std::mem::zeroed(); n as usize + 8]
        };
        let bytes = (list.len() * std::mem::size_of::<libc::statfs>()) as libc::c_int;
        // SAFETY: buffer and its size in bytes.
        let n = unsafe { libc::getfsstat(list.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        list.truncate(n as usize);
        // SAFETY: plain session creation; released by `Cf`.
        let session = Cf(unsafe { DASessionCreate(std::ptr::null()) });
        let mut out = Vec::new();
        for st in &list {
            // SAFETY: the kernel NUL-terminates these fields.
            let s = |a: &[c_char]| {
                unsafe { CStr::from_ptr(a.as_ptr()) }
                    .to_string_lossy()
                    .into_owned()
            };
            let mount = s(&st.f_mntonname);
            if mount != "/" && !mount.starts_with("/Volumes/") {
                continue; // system, VM, preboot volumes
            }
            let from = s(&st.f_mntfromname);
            let fstype = s(&st.f_fstypename);
            if matches!(fstype.as_str(), "smbfs" | "nfs" | "afpfs" | "webdav") {
                // A NAS share mounted in /Volumes: a destination like any
                // other. Named by its mount folder; no volume UUID.
                let mount = PathBuf::from(mount);
                out.push(Volume {
                    fs: FsType::from_os_name(&fstype),
                    label: mount.file_name().map(|n| n.to_string_lossy().into_owned()),
                    mount,
                    uuid: None,
                });
                continue;
            }
            let Some(bsd) = from.strip_prefix("/dev/") else {
                continue; // devfs and other pseudo file systems
            };
            let (label, uuid) = if session.0.is_null() {
                (None, None)
            } else {
                da_names(&session, bsd)
            };
            let mount = PathBuf::from(mount);
            let label =
                label.or_else(|| mount.file_name().map(|n| n.to_string_lossy().into_owned()));
            out.push(Volume {
                fs: FsType::from_os_name(&s(&st.f_fstypename)),
                mount,
                label,
                uuid,
            });
        }
        Ok(out)
    }

    pub fn physical_devices(path: &Path) -> io::Result<DeviceSet> {
        devices_at(path, 0)
    }

    pub fn devices_at(path: &Path, nested: u32) -> io::Result<DeviceSet> {
        let st = statfs(path)?;
        if st.fstype == "tmpfs" {
            return Ok(DeviceSet::virtual_disk("memory (tmpfs)"));
        }
        if matches!(st.fstype.as_str(), "smbfs" | "nfs" | "afpfs" | "webdav") {
            let (server, share) = parse_network_source(&st.from);
            let mut s = DeviceSet::new();
            s.insert(PhysicalDevice::Network { server, share });
            return Ok(s);
        }
        let Some(bsd) = st.from.strip_prefix("/dev/") else {
            return Ok(DeviceSet::unknown(format!("{} {}", st.fstype, st.from)));
        };
        let Ok(c) = CString::new(bsd) else {
            return Ok(DeviceSet::unknown(st.from));
        };
        // SAFETY: valid C string. IOServiceGetMatchingService consumes the
        // matching dictionary, even on failure.
        let media = unsafe {
            let m = IOBSDNameMatching(0, 0, c.as_ptr());
            if m.is_null() {
                0
            } else {
                IOServiceGetMatchingService(0, m)
            }
        };
        if media == 0 {
            return Ok(DeviceSet::unknown(format!("no IOMedia for {bsd}")));
        }
        let mut set = DeviceSet::new();
        for whole in physical_wholes(Obj(media)) {
            match image_file(&whole) {
                Some(file) => set.0.extend(image_devices(file.as_deref(), nested).0),
                None => {
                    set.insert(describe(&whole));
                }
            }
        }
        if set.is_empty() {
            return Ok(DeviceSet::unknown(format!("no whole disk for {bsd}")));
        }
        Ok(set)
    }
}

// ---------------------------------------------------------------------------
// Linux: mountinfo -> major:minor -> /sys/class/block, following slaves/
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    // glibc's dev_t encoding (also what the kernel reports for st_dev).
    fn major(dev: u64) -> u32 {
        (((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0xfff)) as u32
    }
    fn minor(dev: u64) -> u32 {
        (((dev >> 12) & 0xffff_ff00) | (dev & 0xff)) as u32
    }

    fn mount_for(path: &Path) -> io::Result<MountInfo> {
        let dev = fs::metadata(path)?.dev();
        let canon = fs::canonicalize(path)?;
        let text = fs::read_to_string("/proc/self/mountinfo")?;
        let mounts = parse_mountinfo(&text);
        pick_mount(&mounts, major(dev), minor(dev), &canon)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no mount for path"))
    }

    pub fn filesystem_type(path: &Path) -> io::Result<FsType> {
        Ok(FsType::from_os_name(&mount_for(path)?.fstype))
    }

    /// A `/dev/disk/by-label` style folder: canonical device -> name.
    fn by_dir(dir: &str) -> std::collections::HashMap<PathBuf, String> {
        let mut map = std::collections::HashMap::new();
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            if let Ok(dev) = fs::canonicalize(e.path()) {
                map.insert(dev, unescape_udev(&e.file_name().to_string_lossy()));
            }
        }
        map
    }

    pub fn volumes() -> io::Result<Vec<Volume>> {
        let text = fs::read_to_string("/proc/self/mountinfo")?;
        let labels = by_dir("/dev/disk/by-label");
        let uuids = by_dir("/dev/disk/by-uuid");
        let mut out: Vec<Volume> = Vec::new();
        for m in parse_mountinfo(&text) {
            if !m.source.starts_with("/dev/") || m.source.starts_with("/dev/loop") {
                continue;
            }
            let dev = fs::canonicalize(&m.source).unwrap_or_else(|_| PathBuf::from(&m.source));
            let v = Volume {
                mount: PathBuf::from(&m.mount_point),
                label: labels.get(&dev).cloned(),
                uuid: uuids.get(&dev).cloned(),
                fs: FsType::from_os_name(&m.fstype),
            };
            // A later mount on the same point hides the earlier one.
            out.retain(|x| x.mount != v.mount);
            out.push(v);
        }
        Ok(out)
    }

    fn read_trim(p: impl AsRef<Path>) -> Option<String> {
        fs::read_to_string(p)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn sys_block(name: &str) -> PathBuf {
        Path::new("/sys/class/block").join(name)
    }

    /// Kernel name of the whole disk that holds block device `dir`
    /// (a `/sys/...` directory, canonicalised).
    fn whole_name(dir: &Path) -> Option<String> {
        let dir = fs::canonicalize(dir).ok()?;
        let whole = if dir.join("partition").exists() {
            dir.parent()?.to_path_buf()
        } else {
            dir
        };
        Some(whole.file_name()?.to_string_lossy().into_owned())
    }

    /// Leaf whole disks under `name`, following `slaves/` through dm (LVM,
    /// dm-crypt), md and bcache.
    fn leaves(name: String, seen: &mut HashSet<String>, out: &mut Vec<String>) {
        if !seen.insert(name.clone()) {
            return;
        }
        let slaves: Vec<String> = fs::read_dir(sys_block(&name).join("slaves"))
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| whole_name(&sys_block(&e.file_name().to_string_lossy())))
                    .collect()
            })
            .unwrap_or_default();
        if slaves.is_empty() {
            out.push(name);
        } else {
            for s in slaves {
                leaves(s, seen, out);
            }
        }
    }

    fn udev_value(devnum: &str, key: &str) -> Option<String> {
        let text = fs::read_to_string(format!("/run/udev/data/b{devnum}")).ok()?;
        let prefix = format!("E:{key}=");
        text.lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }

    fn describe(name: &str) -> PhysicalDevice {
        let b = sys_block(name);
        let devnum = read_trim(b.join("dev")).unwrap_or_default();
        let id = read_trim(b.join("device/serial"))
            .map(|s| format!("serial:{s}"))
            .or_else(|| udev_value(&devnum, "ID_SERIAL").map(|s| format!("serial:{s}")))
            .or_else(|| read_trim(b.join("device/wwid")).map(|s| format!("wwid:{s}")))
            .or_else(|| read_trim(b.join("wwid")).map(|s| format!("wwid:{s}")))
            .unwrap_or_else(|| format!("dev:{name}"));
        let flag = |p: &str| read_trim(b.join(p)).map(|v| v != "0");
        PhysicalDevice::Disk {
            id,
            bsd_or_kernel_name: name.to_string(),
            rotational: flag("queue/rotational"),
            removable: flag("removable"),
        }
    }

    /// The devices behind whole disk `name`.
    fn resolve(name: &str, nested: u32) -> DeviceSet {
        if name.starts_with("loop") {
            let file = read_trim(sys_block(name).join("loop/backing_file")).map(PathBuf::from);
            return image_devices(file.as_deref(), nested);
        }
        // Memory, and network block devices (whose far end is hidden).
        if ["ram", "zram", "nbd"].iter().any(|p| name.starts_with(p)) {
            return DeviceSet::virtual_disk(name);
        }
        [describe(name)].into_iter().collect()
    }

    pub fn physical_devices(path: &Path) -> io::Result<DeviceSet> {
        devices_at(path, 0)
    }

    pub fn devices_at(path: &Path, nested: u32) -> io::Result<DeviceSet> {
        let m = mount_for(path)?;
        if matches!(m.fstype.as_str(), "tmpfs" | "ramfs") {
            return Ok(DeviceSet::virtual_disk(format!("memory ({})", m.fstype)));
        }
        if matches!(FsType::from_os_name(&m.fstype), FsType::Smb | FsType::Nfs) {
            let (server, share) = parse_network_source(&m.source);
            let mut s = DeviceSet::new();
            s.insert(PhysicalDevice::Network { server, share });
            return Ok(s);
        }
        let mut sys = PathBuf::from(format!("/sys/dev/block/{}:{}", m.major, m.minor));
        if !sys.exists() && m.source.starts_with("/dev/") {
            // btrfs and friends report an anonymous st_dev; use the source.
            if let Ok(md) = fs::metadata(&m.source) {
                let r = md.rdev();
                sys = PathBuf::from(format!("/sys/dev/block/{}:{}", major(r), minor(r)));
            }
        }
        let Some(whole) = whole_name(&sys) else {
            return Ok(DeviceSet::unknown(format!("{} {}", m.fstype, m.source)));
        };
        let mut names = Vec::new();
        leaves(whole, &mut HashSet::new(), &mut names);
        let mut set = DeviceSet::new();
        for n in &names {
            set.0.extend(resolve(n, nested).0);
        }
        Ok(set)
    }
}

// ---------------------------------------------------------------------------
// Windows: volume -> disk extents -> PhysicalDriveN -> storage descriptor
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    use windows_sys::Win32::Storage::FileSystem::{
        BusTypeFileBackedVirtual, BusTypeVirtual, CreateFileW, GetDriveTypeW,
        GetLogicalDriveStringsW, GetVolumeInformationW, GetVolumeNameForVolumeMountPointW,
        GetVolumePathNameW, FILE_SHARE_READ, FILE_SHARE_WRITE,
        IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Ioctl::{
        PropertyStandardQuery, StorageDeviceProperty, StorageDeviceSeekPenaltyProperty,
        DEVICE_SEEK_PENALTY_DESCRIPTOR, DISK_EXTENT, IOCTL_STORAGE_QUERY_PROPERTY,
        STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY, VOLUME_DISK_EXTENTS,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const DRIVE_REMOTE: u32 = 4;

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn from_wide(buf: &[u16]) -> String {
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..n])
    }

    struct Handle(HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: we own the handle.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Opens a device for IOCTLs only (no read/write access needed, so no
    /// admin rights).
    fn open_device(name: &str) -> io::Result<Handle> {
        let w = wide(std::ffi::OsStr::new(name));
        // SAFETY: valid wide string; other pointers null.
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(Handle(h))
        }
    }

    fn ioctl(h: &Handle, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
        let mut ret = 0u32;
        // SAFETY: buffers are valid for the given lengths.
        let ok = unsafe {
            DeviceIoControl(
                h.0,
                code,
                input.as_ptr() as *const c_void,
                input.len() as u32,
                out.as_mut_ptr() as *mut c_void,
                out.len() as u32,
                &mut ret,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(ret as usize)
        }
    }

    fn as_bytes<T>(v: &T) -> &[u8] {
        // SAFETY: plain-old-data struct viewed as bytes.
        unsafe { std::slice::from_raw_parts(v as *const T as *const u8, std::mem::size_of::<T>()) }
    }

    /// `\\?\C:\` for a path; the volume mount point.
    fn volume_root(path: &Path) -> io::Result<Vec<u16>> {
        let p = wide(path.as_os_str());
        let mut buf = vec![0u16; 1024];
        // SAFETY: valid input string and output buffer.
        if unsafe { GetVolumePathNameW(p.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        buf.truncate(n + 1);
        Ok(buf)
    }

    /// Server and share if the path is on a network drive.
    fn network(path: &Path) -> Option<(String, String)> {
        let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        for p in [&canon, path] {
            if let Some(Component::Prefix(pre)) = p.components().next() {
                match pre.kind() {
                    Prefix::UNC(s, sh) | Prefix::VerbatimUNC(s, sh) => {
                        return Some((
                            s.to_string_lossy().to_ascii_lowercase(),
                            sh.to_string_lossy().into_owned(),
                        ));
                    }
                    Prefix::Disk(l) | Prefix::VerbatimDisk(l) => {
                        let root = wide(std::ffi::OsStr::new(&format!("{}:\\", l as char)));
                        // SAFETY: valid wide string.
                        if unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_REMOTE {
                            let local = wide(std::ffi::OsStr::new(&format!("{}:", l as char)));
                            let mut buf = vec![0u16; 1024];
                            let mut len = buf.len() as u32;
                            // SAFETY: valid buffers.
                            let rc = unsafe {
                                WNetGetConnectionW(local.as_ptr(), buf.as_mut_ptr(), &mut len)
                            };
                            let unc = if rc == 0 {
                                from_wide(&buf)
                            } else {
                                format!("{}:", l as char)
                            };
                            return Some(parse_network_source(&unc));
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }

    pub fn filesystem_type(path: &Path) -> io::Result<FsType> {
        std::fs::metadata(path)?;
        if network(path).is_some() {
            return Ok(FsType::Smb);
        }
        let root = volume_root(path)?;
        let mut name = vec![0u16; 64];
        // SAFETY: valid root string and output buffer; other outs null.
        let ok = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                name.as_mut_ptr(),
                name.len() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(FsType::from_os_name(&from_wide(&name)))
    }

    pub fn volumes() -> io::Result<Vec<Volume>> {
        let mut buf = vec![0u16; 1024];
        // SAFETY: output buffer and its length in characters.
        let n = unsafe { GetLogicalDriveStringsW(buf.len() as u32, buf.as_mut_ptr()) };
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        buf.truncate(n as usize);
        let mut out = Vec::new();
        for root in buf.split(|&c| c == 0).filter(|r| !r.is_empty()) {
            let mut root: Vec<u16> = root.to_vec();
            root.push(0);
            // SAFETY: NUL-terminated root such as `C:\`.
            if unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_REMOTE {
                continue;
            }
            let (mut label, mut fsname) = (vec![0u16; 261], vec![0u16; 64]);
            // SAFETY: valid root and output buffers; other outs null.
            let ok = unsafe {
                GetVolumeInformationW(
                    root.as_ptr(),
                    label.as_mut_ptr(),
                    label.len() as u32,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    fsname.as_mut_ptr(),
                    fsname.len() as u32,
                )
            };
            if ok == 0 {
                continue; // empty card reader slot, unformatted volume
            }
            let mut guid = vec![0u16; 64];
            // SAFETY: valid root and output buffer.
            let got =
                unsafe { GetVolumeNameForVolumeMountPointW(root.as_ptr(), guid.as_mut_ptr(), 64) };
            let uuid = (got != 0).then(|| from_wide(&guid)).and_then(|g| {
                let start = g.find('{')?;
                let end = g.find('}')?;
                Some(g[start + 1..end].to_string())
            });
            let label = from_wide(&label);
            out.push(Volume {
                mount: std::path::PathBuf::from(from_wide(&root)),
                label: (!label.is_empty()).then_some(label),
                uuid,
                fs: FsType::from_os_name(&from_wide(&fsname)),
            });
        }
        Ok(out)
    }

    fn disk_numbers(path: &Path) -> io::Result<Vec<u32>> {
        let root = volume_root(path)?;
        let mut guid = vec![0u16; 64];
        // SAFETY: valid root string and output buffer.
        if unsafe {
            GetVolumeNameForVolumeMountPointW(root.as_ptr(), guid.as_mut_ptr(), guid.len() as u32)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // `\\?\Volume{...}\` -> `\\?\Volume{...}` (no trailing slash opens
        // the volume device rather than its root directory).
        let name = from_wide(&guid);
        let h = open_device(name.trim_end_matches('\\'))?;
        let max = 64usize;
        let size =
            std::mem::size_of::<VOLUME_DISK_EXTENTS>() + max * std::mem::size_of::<DISK_EXTENT>();
        let mut buf = vec![0u64; size.div_ceil(8)];
        // SAFETY: u64 buffer viewed as bytes; alignment ≥ the struct's.
        let bytes = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, size) };
        ioctl(&h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], bytes)?;
        // SAFETY: the ioctl filled a VOLUME_DISK_EXTENTS header.
        let hdr = unsafe { &*(buf.as_ptr() as *const VOLUME_DISK_EXTENTS) };
        let n = (hdr.NumberOfDiskExtents as usize).min(max);
        // SAFETY: Extents is a variable-length array of n entries in buf.
        let ext = unsafe { std::slice::from_raw_parts(hdr.Extents.as_ptr(), n) };
        let mut v: Vec<u32> = ext.iter().map(|e| e.DiskNumber).collect();
        v.sort_unstable();
        v.dedup();
        Ok(v)
    }

    fn describe(n: u32) -> PhysicalDevice {
        let name = format!("PhysicalDrive{n}");
        let Ok(h) = open_device(&format!("\\\\.\\{name}")) else {
            return PhysicalDevice::Disk {
                id: format!("drive:{n}"),
                bsd_or_kernel_name: name,
                rotational: None,
                removable: None,
            };
        };
        let q = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut buf = vec![0u64; 512];
        // SAFETY: u64 buffer viewed as bytes.
        let bytes =
            unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len() * 8) };
        let (mut serial, mut removable) = (None, None);
        if let Ok(got) = ioctl(&h, IOCTL_STORAGE_QUERY_PROPERTY, as_bytes(&q), bytes) {
            if got >= std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
                // SAFETY: the ioctl filled at least the descriptor header.
                let d = unsafe { &*(bytes.as_ptr() as *const STORAGE_DEVICE_DESCRIPTOR) };
                if d.BusType == BusTypeFileBackedVirtual || d.BusType == BusTypeVirtual {
                    // A mounted VHD or a RAM disk. Finding the drive behind
                    // it needs admin rights.
                    return PhysicalDevice::VirtualDisk { hint: name };
                }
                removable = Some(d.RemovableMedia != 0);
                let off = d.SerialNumberOffset as usize;
                if off != 0 && off < got {
                    let s = &bytes[off..got];
                    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
                    let s = String::from_utf8_lossy(&s[..end]).trim().to_string();
                    if !s.is_empty() {
                        serial = Some(s);
                    }
                }
            }
        }
        let q = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceSeekPenaltyProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut sp: DEVICE_SEEK_PENALTY_DESCRIPTOR = unsafe { std::mem::zeroed() };
        // SAFETY: plain-old-data out struct viewed as bytes.
        let sp_bytes = unsafe {
            std::slice::from_raw_parts_mut(
                &mut sp as *mut _ as *mut u8,
                std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>(),
            )
        };
        let rotational = ioctl(&h, IOCTL_STORAGE_QUERY_PROPERTY, as_bytes(&q), sp_bytes)
            .ok()
            .map(|_| sp.IncursSeekPenalty != 0);
        PhysicalDevice::Disk {
            id: serial.map_or_else(|| format!("drive:{n}"), |s| format!("serial:{s}")),
            bsd_or_kernel_name: name,
            rotational,
            removable,
        }
    }

    pub fn physical_devices(path: &Path) -> io::Result<DeviceSet> {
        // The volume of a missing path still resolves; refuse it like the
        // other platforms do.
        std::fs::metadata(path)?;
        if let Some((server, share)) = network(path) {
            let mut s = DeviceSet::new();
            s.insert(PhysicalDevice::Network { server, share });
            return Ok(s);
        }
        match disk_numbers(path) {
            Ok(v) if !v.is_empty() => Ok(v.into_iter().map(describe).collect()),
            Ok(_) => Ok(DeviceSet::unknown("volume has no disk extents")),
            Err(e) => {
                // The path must exist; a failing IOCTL (RAM disk, some
                // virtual volumes) is unknown identity, not an error.
                std::fs::metadata(path)?;
                Ok(DeviceSet::unknown(format!("disk extents: {e}")))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Other platforms: identity unknown.
// ---------------------------------------------------------------------------

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod imp {
    use super::*;

    pub fn physical_devices(path: &Path) -> io::Result<DeviceSet> {
        std::fs::metadata(path)?;
        Ok(DeviceSet::unknown("unsupported platform"))
    }

    pub fn filesystem_type(path: &Path) -> io::Result<FsType> {
        std::fs::metadata(path)?;
        Ok(FsType::Other("unknown".into()))
    }

    pub fn volumes() -> io::Result<Vec<Volume>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn vol(mount: &str, label: Option<&str>, uuid: Option<&str>) -> Volume {
        Volume {
            mount: mount.into(),
            label: label.map(String::from),
            uuid: uuid.map(String::from),
            fs: FsType::Exfat,
        }
    }

    #[test]
    fn find_volume_by_label_and_uuid() {
        let v = vec![
            vol("/Volumes/SHUTTLE_1", Some("SHUTTLE_1"), Some("AAAA-1111")),
            vol("/Volumes/SHUTTLE_1 1", Some("SHUTTLE_1"), Some("BBBB-2222")),
            vol(
                "/Volumes/RAID",
                Some("RAID"),
                Some("{C0FFEE00-0000-0000-0000-000000000001}"),
            ),
        ];
        assert_eq!(
            find_volume(&v, Some("RAID"), None).unwrap().mount,
            PathBuf::from("/Volumes/RAID")
        );
        let e = find_volume(&v, Some("SHUTTLE_1"), None).unwrap_err();
        assert!(e.contains("ambiguous") && e.contains("uuid"), "{e}");
        assert_eq!(
            find_volume(&v, Some("SHUTTLE_1"), Some("bbbb-2222"))
                .unwrap()
                .mount,
            PathBuf::from("/Volumes/SHUTTLE_1 1")
        );
        assert!(find_volume(&v, None, Some("c0ffee00-0000-0000-0000-000000000001")).is_ok());
        assert!(find_volume(&v, Some("NOPE"), None)
            .unwrap_err()
            .contains("not mounted"));
        // A uuid wins over a label: a renamed drive is still found.
        assert!(find_volume(&v, Some("OLD_NAME"), Some("AAAA-1111")).is_ok());
    }

    #[test]
    fn udev_labels_are_unescaped() {
        assert_eq!(unescape_udev(r"DAY\x2003"), "DAY 03");
        assert_eq!(unescape_udev(r"A\x2fB"), "A/B");
        assert_eq!(unescape_udev(r"plain\x"), r"plain\x");
    }

    fn disk(id: &str, name: &str) -> PhysicalDevice {
        PhysicalDevice::Disk {
            id: id.into(),
            bsd_or_kernel_name: name.into(),
            rotational: None,
            removable: None,
        }
    }
    fn net(server: &str, share: &str) -> PhysicalDevice {
        PhysicalDevice::Network {
            server: server.into(),
            share: share.into(),
        }
    }
    fn unk() -> PhysicalDevice {
        PhysicalDevice::Unknown { hint: "x".into() }
    }
    fn set(v: Vec<PhysicalDevice>) -> DeviceSet {
        v.into_iter().collect()
    }

    #[test]
    fn disks_overlap_by_id_or_name() {
        let a = set(vec![disk("serial:A", "disk0")]);
        assert!(same_physical(&a, &set(vec![disk("serial:A", "disk9")])));
        assert!(same_physical(&a, &set(vec![disk("uuid:B", "disk0")])));
        assert!(!same_physical(&a, &set(vec![disk("serial:B", "disk1")])));
    }

    #[test]
    fn multi_disk_sets_overlap_on_any_member() {
        // Fusion / LVM / md spanning two disks vs one of them.
        let span = set(vec![disk("serial:A", "sda"), disk("serial:B", "sdb")]);
        assert!(same_physical(&span, &set(vec![disk("serial:B", "sdb")])));
        assert!(!same_physical(&span, &set(vec![disk("serial:C", "sdc")])));
    }

    #[test]
    fn network_shares_on_one_server_are_one_device() {
        let a = set(vec![net("nas", "A")]);
        assert!(same_physical(&a, &set(vec![net("NAS", "B")])));
        // Names that don't resolve may be one machine; after a sign-off
        // they are taken at their word.
        assert!(same_physical(&a, &set(vec![net("nas2", "A")])));
        assert!(!same_physical_signed(&a, &set(vec![net("nas2", "A")])));
        // Addresses that differ are different machines.
        let x = set(vec![net("192.0.2.1", "A")]);
        assert!(!same_physical(&x, &set(vec![net("192.0.2.2", "A")])));
        assert!(same_physical(&x, &set(vec![net("192.0.2.1", "B")])));
        // A remote share is not a local disk.
        assert!(!same_physical(&x, &set(vec![disk("serial:A", "nas")])));
    }

    #[test]
    fn unknown_is_conservative() {
        let u = set(vec![unk()]);
        let d = set(vec![disk("serial:A", "disk0")]);
        assert!(same_physical(&u, &u));
        assert!(same_physical(
            &u,
            &set(vec![PhysicalDevice::Unknown {
                hint: "other".into()
            }])
        ));
        assert!(same_physical(&set(vec![unk(), disk("serial:Z", "z")]), &u));
        // An empty set is treated as unknown.
        assert!(same_physical(&DeviceSet::new(), &u));
        assert!(same_physical(&DeviceSet::new(), &DeviceSet::new()));
        // Unknown vs a known disk: it may be that disk.
        assert!(same_physical(&u, &d));
        assert!(same_physical(&d, &d));
        // After a sign-off, only identified devices are compared.
        assert!(!same_physical_signed(&u, &d));
        assert!(same_physical_signed(&d, &d));
    }

    #[test]
    fn a_virtual_disk_is_never_a_separate_device() {
        let v = set(vec![PhysicalDevice::VirtualDisk { hint: "x".into() }]);
        assert!(v.has_unknown());
        for other in [&v, &set(vec![unk()]), &set(vec![net("nas", "A")])] {
            assert!(same_physical(&v, other) && same_physical(other, &v));
        }
        assert!(same_physical(&set(vec![disk("serial:A", "disk0")]), &v));
    }

    #[cfg(unix)]
    #[test]
    fn file_urls() {
        let p = |u| file_url_path(u);
        assert_eq!(
            p("file:///Volumes/My%20Disk/a%C3%A9%25.dmg"),
            Some(PathBuf::from("/Volumes/My Disk/aé%.dmg"))
        );
        assert_eq!(p("file://localhost/a"), Some(PathBuf::from("/a")));
        assert_eq!(p("ram://1000"), None);
        assert_eq!(p("file:///a%2"), None);
    }

    #[test]
    fn network_sources() {
        let p = parse_network_source;
        assert_eq!(
            p("//user@NAS.local/Media"),
            ("nas.local".into(), "Media".into())
        );
        assert_eq!(
            p("//DOM;user@nas:445/share/sub"),
            ("nas".into(), "share".into())
        );
        assert_eq!(p("//nas/share"), ("nas".into(), "share".into()));
        assert_eq!(p(r"\\Server\Share\x"), ("server".into(), "Share".into()));
        assert_eq!(p("nas:/export/a"), ("nas".into(), "/export/a".into()));
        assert_eq!(p("[fe80::1]:/export"), ("fe80::1".into(), "/export".into()));
        assert_eq!(
            p("https://dav.example.com/x/y"),
            ("dav.example.com".into(), "x".into())
        );
    }

    #[test]
    fn fs_names() {
        assert_eq!(FsType::from_os_name("apfs"), FsType::Apfs);
        assert_eq!(FsType::from_os_name("msdos"), FsType::Fat);
        assert_eq!(FsType::from_os_name("FAT32"), FsType::Fat);
        assert_eq!(FsType::from_os_name("exFAT"), FsType::Exfat);
        assert_eq!(FsType::from_os_name("NTFS"), FsType::Ntfs);
        assert_eq!(FsType::from_os_name("cifs"), FsType::Smb);
        assert_eq!(FsType::from_os_name("nfs4"), FsType::Nfs);
        assert_eq!(FsType::from_os_name("btrfs"), FsType::Other("btrfs".into()));
    }

    #[test]
    fn mountinfo_parse_and_pick() {
        let text = "\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
30 22 8:17 / /mnt/card\\040A rw - exfat /dev/sdb1 rw
31 22 8:2 /data /srv/bind rw shared:5 master:1 - ext4 /dev/sda2 rw
40 22 0:50 / /mnt/nas rw - cifs //nas/media rw
";
        let m = parse_mountinfo(text);
        assert_eq!(m.len(), 4);
        assert_eq!(m[1].mount_point, "/mnt/card A");
        assert_eq!(m[2].source, "/dev/sda2");
        assert_eq!(
            pick_mount(&m, 8, 17, Path::new("/mnt/card A/x"))
                .unwrap()
                .mount_point,
            "/mnt/card A"
        );
        assert_eq!(
            pick_mount(&m, 8, 2, Path::new("/srv/bind/f"))
                .unwrap()
                .mount_point,
            "/srv/bind"
        );
        assert_eq!(
            pick_mount(&m, 8, 2, Path::new("/home/x"))
                .unwrap()
                .mount_point,
            "/"
        );
        assert_eq!(
            pick_mount(&m, 0, 50, Path::new("/mnt/nas/a"))
                .unwrap()
                .fstype,
            "cifs"
        );
    }
}
