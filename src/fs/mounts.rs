//! Mounted and mountable volumes: disks and partitions, removable media, phones (MTP) and
//! network shares, and mounting, unmounting and ejecting them through `udisksctl` and `gio`.
//!
//! What is mounted comes from `/proc/self/mountinfo`; block devices that are not mounted
//! from `lsblk`; gvfs mounts (phones, SMB, SFTP...) from the names under the gvfs FUSE
//! directory; phones that are plugged in but not mounted from `gio mount -li`. A scan never
//! stats a mount point: a dead network server would block it, and touching an automount
//! point mounts it.
//!
//! The parsers are pure functions over the text those sources give, so they can be tested
//! with captured output.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What a volume is, for icons, grouping and what operations make sense.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VolumeKind {
  /// A fixed disk or partition.
  Disk,
  /// A USB stick, memory card or other hot-pluggable block device.
  Removable,
  /// A CD, DVD or Blu-ray.
  Optical,
  /// A phone, camera or tablet (MTP, PTP, AFC).
  Phone,
  /// A network share (SMB, NFS, SFTP, WebDAV...).
  Network,
}

impl VolumeKind {
  pub fn name(self) -> &'static str {
    match self {
      VolumeKind::Disk => "disk",
      VolumeKind::Removable => "removable",
      VolumeKind::Optical => "optical",
      VolumeKind::Phone => "phone",
      VolumeKind::Network => "network",
    }
  }

  /// Network shares and phones answer slowly and may disappear: expensive work (git status,
  /// counting, thumbnails) is better skipped on them.
  pub fn is_remote(self) -> bool {
    matches!(self, VolumeKind::Phone | VolumeKind::Network)
  }
}

/// How a volume is mounted and unmounted, which decides the programs used for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
  /// A block device, through `udisksctl`. `drive` is the whole disk a partition is on, which
  /// ejecting powers off.
  Block {
    device: PathBuf,
    drive: Option<PathBuf>,
  },
  /// A gvfs location, through `gio mount`. `uri` is `None` when it could not be rebuilt
  /// from the gvfs directory name; the FUSE path then stands in for it.
  Gvfs { uri: Option<String> },
  /// A FUSE mount of the user's (sshfs, jmtpfs, rclone...), unmounted with `fusermount3 -u`.
  Fuse,
  /// A kernel mount without a block device (NFS, CIFS), unmounted with `umount`, which only
  /// works for fstab entries with the `user` option.
  Kernel,
  /// A systemd or autofs automount point: mounted by entering it, unmounted by the system.
  Automount,
}

/// A volume the user may want to browse, mounted or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
  pub kind: VolumeKind,
  /// A name for people: the label, the share or the phone's name. Not sanitized.
  pub name: String,
  /// Where it is or will be mounted. `None` for a volume that is not mounted and has no
  /// fixed place.
  pub mount_point: Option<PathBuf>,
  /// Whether `mount_point` holds the volume now. An automount point is not mounted until
  /// entered.
  pub mounted: bool,
  /// What is mounted: a device, `user@host:/path`, a URI.
  pub source: String,
  /// The filesystem type, such as `ext4`, `fuse.sshfs` or `mtp`; empty when unknown.
  pub fs_type: String,
  /// Size in bytes, known for block devices.
  pub size: Option<u64>,
  pub read_only: bool,
  /// Part of the system rather than the user's data (`/boot`, `/nix`, `/var`...): a list of
  /// places would normally leave it out.
  pub system: bool,
  pub backend: Backend,
}

impl Volume {
  /// Whether this and `other` are the same volume, possibly in different states (as before
  /// and after mounting it).
  pub fn same(&self, other: &Volume) -> bool {
    match (&self.backend, &other.backend) {
      (Backend::Block { device: a, .. }, Backend::Block { device: b, .. }) => a == b,
      (Backend::Gvfs { uri: Some(a) }, Backend::Gvfs { uri: Some(b) }) => same_uri(a, b),
      _ => self.mount_point.is_some() && self.mount_point == other.mount_point,
    }
  }

  /// Whether unmounting it makes sense: it is mounted, and not by the system on demand.
  pub fn can_unmount(&self) -> bool {
    self.mounted && self.backend != Backend::Automount
  }

  /// Whether it can be ejected or powered off: removable media and phones.
  pub fn can_eject(&self) -> bool {
    match &self.backend {
      Backend::Block { .. } => matches!(self.kind, VolumeKind::Removable | VolumeKind::Optical),
      // A phone that is not mounted has nothing to release.
      Backend::Gvfs { .. } => self.kind == VolumeKind::Phone && self.mounted,
      _ => false,
    }
  }
}

/// A line of `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
  pub id: u32,
  pub parent: u32,
  /// Major and minor device number.
  pub dev: (u32, u32),
  /// The directory of the filesystem mounted (not `/` for bind mounts and subvolumes).
  pub root: PathBuf,
  pub mount_point: PathBuf,
  pub fs_type: String,
  pub source: String,
  pub read_only: bool,
}

/// Everything mounted, and the volumes made of it and of what could be mounted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mounts {
  /// Every mount, in mount order, pseudo filesystems included; for [`Mounts::mount_of`].
  pub all: Vec<Mount>,
  /// The volumes, in display order: by kind, then by name.
  pub volumes: Vec<Volume>,
}

impl Mounts {
  /// The mount holding `path`: the one with the longest mount point `path` is in, the last
  /// mounted when several share it. `path` is taken lexically, so it should be absolute and
  /// free of `..`.
  pub fn mount_of(&self, path: &Path) -> Option<&Mount> {
    mount_of(&self.all, path)
  }

  /// The volume holding `path`, as for [`Mounts::mount_of`].
  pub fn volume_of(&self, path: &Path) -> Option<&Volume> {
    self
      .volumes
      .iter()
      .filter(|v| v.mounted)
      .filter_map(|v| Some((v, v.mount_point.as_deref()?)))
      .filter(|(_, mp)| path.starts_with(mp))
      .max_by_key(|(_, mp)| mp.as_os_str().len())
      .map(|(v, _)| v)
  }
}

/// The mount in `mounts` holding `path`; see [`Mounts::mount_of`].
pub fn mount_of<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
  mounts
    .iter()
    .enumerate()
    .filter(|(_, m)| path.starts_with(&m.mount_point))
    .max_by_key(|(i, m)| (m.mount_point.as_os_str().len(), *i))
    .map(|(_, m)| m)
}

// ---- mountinfo ----

/// Parses `/proc/self/mountinfo`. Malformed lines are skipped.
pub fn parse_mountinfo(text: &[u8]) -> Vec<Mount> {
  text
    .split(|&b| b == b'\n')
    .filter_map(parse_mountinfo_line)
    .collect()
}

fn parse_mountinfo_line(line: &[u8]) -> Option<Mount> {
  // id parent maj:min root mount_point options [optional...] - fs_type source super_options
  let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
  let sep = fields.iter().position(|f| *f == b"-")?;
  if sep < 6 || fields.len() < sep + 3 {
    return None;
  }
  let num = |f: &[u8]| std::str::from_utf8(f).ok()?.parse::<u32>().ok();
  let (major, minor) = {
    let s = std::str::from_utf8(fields[2]).ok()?;
    let (a, b) = s.split_once(':')?;
    (a.parse().ok()?, b.parse().ok()?)
  };
  let has_ro = |f: &[u8]| f.split(|&b| b == b',').any(|o| o == b"ro");
  let super_ro = fields.get(sep + 3).is_some_and(|f| has_ro(f));
  Some(Mount {
    id: num(fields[0])?,
    parent: num(fields[1])?,
    dev: (major, minor),
    root: PathBuf::from(OsString::from_vec(unescape_octal(fields[3]))),
    mount_point: PathBuf::from(OsString::from_vec(unescape_octal(fields[4]))),
    read_only: has_ro(fields[5]) || super_ro,
    fs_type: String::from_utf8_lossy(&unescape_octal(fields[sep + 1])).into_owned(),
    source: String::from_utf8_lossy(&unescape_octal(fields[sep + 2])).into_owned(),
  })
}

/// Decodes the `\ooo` escapes mountinfo uses for spaces, tabs, newlines and backslashes.
fn unescape_octal(field: &[u8]) -> Vec<u8> {
  let mut out = Vec::with_capacity(field.len());
  let mut i = 0;
  while i < field.len() {
    let octal = field
      .get(i + 1..i + 4)
      .filter(|d| field[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
    match octal {
      Some(d) => {
        let v = d.iter().fold(0u32, |acc, c| acc * 8 + u32::from(c - b'0'));
        out.push(v as u8);
        i += 4;
      }
      None => {
        out.push(field[i]);
        i += 1;
      }
    }
  }
  out
}

/// Filesystems of the kernel and of the system's plumbing, never shown as volumes.
const PSEUDO_FS: &[&str] = &[
  "autofs",
  "binfmt_misc",
  "bpf",
  "cgroup",
  "cgroup2",
  "configfs",
  "debugfs",
  "devpts",
  "devtmpfs",
  "efivarfs",
  "fuse.gvfsd-fuse",
  "fuse.portal",
  "fusectl",
  "hugetlbfs",
  "mqueue",
  "nsfs",
  "overlay",
  "proc",
  "pstore",
  "ramfs",
  "rpc_pipefs",
  "securityfs",
  "selinuxfs",
  "squashfs",
  "sysfs",
  "tmpfs",
  "tracefs",
];

/// Kernel network filesystems.
const NETWORK_FS: &[&str] = &[
  "9p",
  "afs",
  "ceph",
  "cifs",
  "davfs",
  "glusterfs",
  "ncpfs",
  "nfs",
  "nfs4",
  "smb3",
  "smbfs",
];

/// FUSE filesystems that reach a phone or camera.
const PHONE_FUSE: &[&str] = &[
  "aft-mtp-mount",
  "go-mtpfs",
  "gphotofs",
  "ifuse",
  "jmtpfs",
  "simple-mtpfs",
];

/// FUSE filesystems that reach a server.
const NETWORK_FUSE: &[&str] = &[
  "curlftpfs",
  "davfs2",
  "gcsfuse",
  "rclone",
  "s3fs",
  "smbnetfs",
  "sshfs",
];

/// The kind a mounted filesystem of type `fs_type` from `source` has, before the device's
/// own details (removable, optical) are looked at. `None` for pseudo filesystems.
pub fn classify(fs_type: &str, source: &str) -> Option<VolumeKind> {
  if PSEUDO_FS.contains(&fs_type) {
    return None;
  }
  // fstab names FUSE filesystems both as `fuse.sshfs` and as `sshfs`.
  let fuse = fs_type.strip_prefix("fuse.").unwrap_or(fs_type);
  if PHONE_FUSE.contains(&fuse) {
    return Some(VolumeKind::Phone);
  }
  if NETWORK_FUSE.contains(&fuse) {
    return Some(VolumeKind::Network);
  }
  if NETWORK_FS.contains(&fs_type) {
    return Some(VolumeKind::Network);
  }
  if matches!(fs_type, "iso9660" | "udf") {
    return Some(VolumeKind::Optical);
  }
  // Other FUSE filesystems (encrypted directories, archives...) and block devices.
  if source.starts_with("/dev/") || fs_type == "fuseblk" || fs_type.starts_with("fuse") {
    return Some(VolumeKind::Disk);
  }
  // zfs, btrfs or bcachefs sources may name a pool or several devices.
  matches!(fs_type, "zfs" | "btrfs" | "bcachefs").then_some(VolumeKind::Disk)
}

/// Whether a mount point belongs to the system rather than the user's data. `/` and the
/// home directory do not.
pub fn is_system_path(mount_point: &Path, home: Option<&Path>) -> bool {
  if mount_point == Path::new("/") {
    return false;
  }
  if let Some(home) = home
    && (mount_point.starts_with(home) || home.starts_with(mount_point))
  {
    return false;
  }
  let user = ["/media", "/mnt", "/run/media", "/srv"];
  !user.iter().any(|p| mount_point.starts_with(p))
}

/// The topmost mount at each mount point, in mount order: an automount point mounted on is
/// shown as what is on it.
fn topmost(mounts: &[Mount]) -> Vec<&Mount> {
  let mut out: Vec<&Mount> = Vec::new();
  for m in mounts {
    out.retain(|o| o.mount_point != m.mount_point);
    out.push(m);
  }
  out
}

// ---- fstab ----

/// The source and filesystem type `/etc/fstab` gives the entry mounted at `mount_point`,
/// for telling what an automount point will hold before it is mounted.
pub fn fstab_entry(fstab: &str, mount_point: &Path) -> Option<(String, String)> {
  fstab
    .lines()
    .map(str::trim)
    .filter(|l| !l.starts_with('#'))
    .find_map(|l| {
      let mut f = l.split_whitespace();
      let (source, mp, fs_type) = (f.next()?, f.next()?, f.next()?);
      let mp = unescape_octal(mp.as_bytes());
      (Path::new(std::ffi::OsStr::from_bytes(&mp)) == mount_point)
        .then(|| (source.to_string(), fs_type.to_string()))
    })
}

// ---- lsblk ----

/// A block device as `lsblk` lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockDevice {
  pub name: String,
  pub path: PathBuf,
  /// Name of the device it is part of (the disk of a partition).
  pub parent: Option<String>,
  /// `disk`, `part`, `rom`, `crypt`, `lvm`, `loop`...
  pub dev_type: String,
  pub fs_type: String,
  pub label: String,
  pub part_label: String,
  pub size: Option<u64>,
  pub removable: bool,
  pub read_only: bool,
  pub mount_points: Vec<PathBuf>,
  pub model: String,
}

/// The columns [`parse_lsblk`] reads, for `lsblk -o`.
pub const LSBLK_COLUMNS: &str = "NAME,PATH,PKNAME,TYPE,FSTYPE,LABEL,PARTLABEL,SIZE,RM,HOTPLUG,RO,\
                                 MOUNTPOINTS,MODEL";

/// Parses `lsblk -P -b -o` [`LSBLK_COLUMNS`] output (`KEY="value"` pairs, one device a
/// line). A device counts as removable when it or the disk it is on is removable or
/// hot-pluggable.
pub fn parse_lsblk(text: &[u8]) -> Vec<BlockDevice> {
  let mut devices: Vec<(BlockDevice, bool)> = text
    .split(|&b| b == b'\n')
    .filter(|l| !l.is_empty())
    .map(|line| {
      let mut d = BlockDevice::default();
      let mut hotplug = false;
      for (key, value) in lsblk_pairs(line) {
        let text = || String::from_utf8_lossy(&value).into_owned();
        match key.as_str() {
          "NAME" => d.name = text(),
          "PATH" => d.path = PathBuf::from(OsString::from_vec(value)),
          "PKNAME" => d.parent = Some(text()).filter(|s| !s.is_empty()),
          "TYPE" => d.dev_type = text(),
          "FSTYPE" => d.fs_type = text(),
          "LABEL" => d.label = text(),
          "PARTLABEL" => d.part_label = text(),
          "SIZE" => d.size = text().trim().parse().ok(),
          "RM" => d.removable |= value == b"1",
          "HOTPLUG" => hotplug = value == b"1",
          "RO" => d.read_only = value == b"1",
          "MOUNTPOINTS" | "MOUNTPOINT" => {
            d.mount_points = value
              .split(|&b| b == b'\n')
              .filter(|p| !p.is_empty())
              .map(|p| PathBuf::from(OsString::from_vec(p.to_vec())))
              .collect();
          }
          "MODEL" => d.model = text().trim().to_string(),
          _ => {}
        }
      }
      (d, hotplug)
    })
    .collect();
  // Partitions are as removable as the disk they are on.
  let removable: Vec<String> = devices
    .iter()
    .filter(|(d, hotplug)| d.removable || *hotplug)
    .map(|(d, _)| d.name.clone())
    .collect();
  for (d, hotplug) in &mut devices {
    d.removable |= *hotplug || d.parent.as_ref().is_some_and(|p| removable.contains(p));
  }
  devices.into_iter().map(|(d, _)| d).collect()
}

/// The `KEY="value"` pairs of an `lsblk -P` line, with `\xNN` escapes decoded.
fn lsblk_pairs(line: &[u8]) -> Vec<(String, Vec<u8>)> {
  let mut out = Vec::new();
  let mut rest = line;
  loop {
    let trimmed = rest
      .iter()
      .position(|&b| b != b' ')
      .map_or(&[][..], |i| &rest[i..]);
    let Some(eq) = trimmed.iter().position(|&b| b == b'=') else {
      break;
    };
    let key = String::from_utf8_lossy(&trimmed[..eq]).into_owned();
    let after = &trimmed[eq + 1..];
    let Some(after) = after.strip_prefix(b"\"") else {
      break;
    };
    // lsblk escapes `"` itself, so the value ends at the next one.
    let Some(end) = after.iter().position(|&b| b == b'"') else {
      break;
    };
    out.push((key, unescape_hex(&after[..end])));
    rest = &after[end + 1..];
  }
  out
}

fn unescape_hex(value: &[u8]) -> Vec<u8> {
  let mut out = Vec::with_capacity(value.len());
  let mut i = 0;
  while i < value.len() {
    if value[i] == b'\\'
      && value.get(i + 1) == Some(&b'x')
      && let Some(byte) = value
        .get(i + 2..i + 4)
        .and_then(|h| std::str::from_utf8(h).ok())
        .and_then(|h| u8::from_str_radix(h, 16).ok())
    {
      out.push(byte);
      i += 4;
    } else {
      out.push(value[i]);
      i += 1;
    }
  }
  out
}

/// Filesystem types `lsblk` reports for things that hold no files to browse.
const NOT_MOUNTABLE: &[&str] = &[
  "BitLocker",
  "LVM2_member",
  "bcache",
  "crypto_LUKS",
  "linux_raid_member",
  "swap",
  "zfs_member",
];

// ---- gvfs ----

/// A gvfs mount, as named by its directory under the gvfs FUSE mount, such as
/// `mtp:host=Google_Pixel_7_1A2B` or `smb-share:server=nas,share=media,user=bob`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GvfsMount {
  /// The mount type: `mtp`, `smb-share`, `sftp`...
  pub scheme: String,
  /// Its keys and values, unescaped.
  pub keys: Vec<(String, String)>,
  /// The values as escaped in the name, which is how they appear in the URI too.
  raw: Vec<(String, String)>,
}

impl GvfsMount {
  pub fn parse(name: &str) -> Option<GvfsMount> {
    let (scheme, rest) = name.split_once(':')?;
    if scheme.is_empty() {
      return None;
    }
    let raw: Vec<(String, String)> = rest
      .split(',')
      .filter(|kv| !kv.is_empty())
      .map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (percent_decode(k), v.to_string())
      })
      .collect();
    let keys = raw
      .iter()
      .map(|(k, v)| (k.clone(), percent_decode(v)))
      .collect();
    Some(GvfsMount {
      scheme: scheme.to_string(),
      keys,
      raw,
    })
  }

  pub fn get(&self, key: &str) -> Option<&str> {
    self
      .keys
      .iter()
      .find(|(k, _)| k == key)
      .map(|(_, v)| v.as_str())
  }

  /// A value as escaped in the name.
  fn get_raw(&self, key: &str) -> Option<&str> {
    self
      .raw
      .iter()
      .find(|(k, _)| k == key)
      .map(|(_, v)| v.as_str())
  }

  pub fn kind(&self) -> VolumeKind {
    match self.scheme.as_str() {
      "mtp" | "gphoto2" | "afc" => VolumeKind::Phone,
      _ => VolumeKind::Network,
    }
  }

  /// The URI `gio` knows the mount by, when the scheme is one this knows how to rebuild.
  /// Values stay escaped as in the name, as gvfs escapes them the same way in URIs: a
  /// decoded `:` in a host (`SN%3A678D`) would read as a port.
  pub fn uri(&self) -> Option<String> {
    let host = self.get_raw("host").or_else(|| self.get_raw("server"))?;
    let user = self
      .get_raw("user")
      .map_or(String::new(), |u| format!("{u}@"));
    let port = self
      .get_raw("port")
      .map_or(String::new(), |p| format!(":{p}"));
    let authority = format!("{user}{host}{port}");
    Some(match self.scheme.as_str() {
      "mtp" | "gphoto2" | "afc" => format!("{}://{host}/", self.scheme),
      "smb-share" => {
        let domain = self
          .get_raw("domain")
          .map_or(String::new(), |d| format!("{d};"));
        format!("smb://{domain}{authority}/{}/", self.get_raw("share")?)
      }
      "sftp" | "ftp" | "ftps" | "nfs" => format!("{}://{authority}/", self.scheme),
      "dav" => {
        let scheme = if self.get("ssl") == Some("true") {
          "davs"
        } else {
          "dav"
        };
        let prefix = self.get("prefix").unwrap_or("").trim_end_matches('/');
        format!("{scheme}://{authority}{prefix}/")
      }
      _ => return None,
    })
  }

  /// A name for people when `gio` gave none: the phone's name or the share and host.
  pub fn display_name(&self) -> String {
    let host = self
      .get("host")
      .or_else(|| self.get("server"))
      .unwrap_or("");
    match self.scheme.as_str() {
      // `Vendor_Model_Serial`: the serial says nothing to people.
      "mtp" | "gphoto2" => {
        let mut words: Vec<&str> = host.split('_').collect();
        if words.len() > 2 {
          words.pop();
        }
        words.join(" ")
      }
      "smb-share" => format!("{} on {host}", self.get("share").unwrap_or("")),
      _ => match self.get("user") {
        Some(user) => format!("{user}@{host}"),
        None => host.to_string(),
      },
    }
  }
}

fn percent_decode(s: &str) -> String {
  let bytes = s.as_bytes();
  let mut out = Vec::with_capacity(bytes.len());
  let mut i = 0;
  while i < bytes.len() {
    if bytes[i] == b'%'
      && let Some(b) = s
        .get(i + 1..i + 3)
        .and_then(|h| u8::from_str_radix(h, 16).ok())
    {
      out.push(b);
      i += 3;
    } else {
      out.push(bytes[i]);
      i += 1;
    }
  }
  String::from_utf8_lossy(&out).into_owned()
}

/// Compares URIs ignoring a trailing slash.
pub fn same_uri(a: &str, b: &str) -> bool {
  a.trim_end_matches('/') == b.trim_end_matches('/')
}

// ---- gio mount -li ----

/// What `gio mount -li` says about gvfs: names of mounts by URI, and volumes that could be
/// mounted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GioListing {
  /// The name gio gives each mount, by its URI.
  pub mount_names: Vec<(String, String)>,
  pub volumes: Vec<GioVolume>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GioVolume {
  pub name: String,
  /// The volume monitor it comes from, such as `GProxyVolumeMonitorMTP`.
  pub monitor: String,
  /// The URI mounting it gives, for volumes not backed by a block device.
  pub activation_root: Option<String>,
  pub mounted: bool,
}

/// Parses `gio mount -li`. Entries nest by indentation: drives hold volumes, which hold
/// mounts; mounts without a volume (network shares) stand alone.
pub fn parse_gio_list(text: &str) -> GioListing {
  let mut out = GioListing::default();
  // The volume being read and its indentation.
  let mut volume: Option<(GioVolume, usize)> = None;
  for line in text.lines() {
    let indent = line.len() - line.trim_start().len();
    let line = line.trim();
    if let Some((_, at)) = &volume
      && indent <= *at
    {
      out.volumes.extend(volume.take().map(|(v, _)| v));
    }
    if let Some(rest) = header(line, "Volume") {
      volume = Some((
        GioVolume {
          name: rest.to_string(),
          ..GioVolume::default()
        },
        indent,
      ));
    } else if let Some(rest) = header(line, "Mount") {
      if let Some((name, uri)) = rest.rsplit_once(" -> ") {
        out.mount_names.push((uri.to_string(), name.to_string()));
      }
      if let Some((v, _)) = &mut volume {
        v.mounted = true;
      }
    } else if let Some((v, _)) = &mut volume {
      if let Some(root) = line.strip_prefix("activation_root=") {
        v.activation_root = Some(root.to_string());
      } else if let Some(t) = line.strip_prefix("Type: ")
        && let Some((_, monitor)) = t.split_once(" (")
      {
        v.monitor = monitor.trim_end_matches(')').to_string();
      }
    }
  }
  out.volumes.extend(volume.map(|(v, _)| v));
  out
}

/// The rest of `Kind(n): rest`.
fn header<'a>(line: &'a str, kind: &str) -> Option<&'a str> {
  let rest = line.strip_prefix(kind)?.strip_prefix('(')?;
  let (n, rest) = rest.split_once("): ")?;
  n.parse::<u32>().ok()?;
  Some(rest)
}

// ---- building volumes ----

/// What a scan read, before it is turned into volumes.
#[derive(Debug, Clone, Default)]
pub struct Sources {
  pub mountinfo: Vec<u8>,
  pub fstab: String,
  /// `lsblk` output; empty when it is not installed.
  pub lsblk: Vec<u8>,
  /// The gvfs FUSE directory and the names in it.
  pub gvfs: Option<(PathBuf, Vec<String>)>,
  /// `gio mount -li` output; empty without gvfs.
  pub gio: String,
  pub home: Option<PathBuf>,
}

/// Turns what a scan read into volumes.
pub fn build(sources: &Sources) -> Mounts {
  let all = parse_mountinfo(&sources.mountinfo);
  let blocks = parse_lsblk(&sources.lsblk);
  let gio = parse_gio_list(&sources.gio);
  let home = sources.home.as_deref();
  let mut volumes: Vec<Volume> = Vec::new();
  // Several mounts of one filesystem (btrfs subvolumes, bind mounts) are one volume, shown
  // at its shortest mount point that is not the system's.
  let mut seen_devs: Vec<(u32, u32)> = Vec::new();
  let mut top = topmost(&all);
  top.sort_by_key(|m| {
    let system = is_system_path(&m.mount_point, home);
    (system, m.mount_point.as_os_str().len())
  });
  for m in top {
    let block = blocks
      .iter()
      .find(|b| b.mount_points.contains(&m.mount_point));
    if m.fs_type == "autofs" {
      volumes.push(automount(m, &sources.fstab, home));
      continue;
    }
    let Some(mut kind) = classify(&m.fs_type, &m.source) else {
      continue;
    };
    if kind == VolumeKind::Disk && seen_devs.contains(&m.dev) {
      continue;
    }
    seen_devs.push(m.dev);
    if let Some(b) = block {
      if b.dev_type == "rom" {
        kind = VolumeKind::Optical;
      } else if b.removable && kind == VolumeKind::Disk {
        kind = VolumeKind::Removable;
      }
    }
    // Mounted on an automount point: the system mounted it and unmounts it when idle.
    let automounted = all
      .iter()
      .any(|o| o.fs_type == "autofs" && o.mount_point == m.mount_point);
    let backend = match (block, kind) {
      _ if automounted => Backend::Automount,
      (Some(b), _) => block_backend(b, &blocks),
      (None, VolumeKind::Network | VolumeKind::Phone) if m.fs_type.starts_with("fuse") => {
        Backend::Fuse
      }
      (None, _) if m.source.starts_with("/dev/") => Backend::Block {
        device: PathBuf::from(&m.source),
        drive: None,
      },
      (None, _) if m.fs_type.starts_with("fuse") => Backend::Fuse,
      (None, _) => Backend::Kernel,
    };
    volumes.push(Volume {
      kind,
      name: block.map_or_else(|| mount_name(m), |b| block_name(b, Some(&m.mount_point))),
      mount_point: Some(m.mount_point.clone()),
      mounted: true,
      source: m.source.clone(),
      fs_type: m.fs_type.clone(),
      size: block.and_then(|b| b.size),
      read_only: m.read_only,
      system: is_system_path(&m.mount_point, home),
      backend,
    });
  }
  // Block devices with a filesystem that are not mounted.
  for b in &blocks {
    if !b.mount_points.is_empty()
      || b.fs_type.is_empty()
      || NOT_MOUNTABLE.contains(&b.fs_type.as_str())
      || b.dev_type == "loop"
    {
      continue;
    }
    volumes.push(Volume {
      kind: if b.dev_type == "rom" {
        VolumeKind::Optical
      } else if b.removable {
        VolumeKind::Removable
      } else {
        VolumeKind::Disk
      },
      name: block_name(b, None),
      mount_point: None,
      mounted: false,
      source: b.path.to_string_lossy().into_owned(),
      fs_type: b.fs_type.clone(),
      size: b.size,
      read_only: b.read_only,
      system: false,
      backend: block_backend(b, &blocks),
    });
  }
  // gvfs mounts: phones and network shares mounted with gio.
  if let Some((dir, names)) = &sources.gvfs {
    for name in names {
      let Some(g) = GvfsMount::parse(name) else {
        continue;
      };
      let uri = g.uri();
      let gio_name = uri.as_ref().and_then(|u| {
        gio
          .mount_names
          .iter()
          .find(|(mu, _)| same_uri(mu, u))
          .map(|(_, n)| n.clone())
      });
      volumes.push(Volume {
        kind: g.kind(),
        name: gio_name.unwrap_or_else(|| g.display_name()),
        mount_point: Some(dir.join(name)),
        mounted: true,
        source: uri.clone().unwrap_or_else(|| name.clone()),
        fs_type: g.scheme.clone(),
        size: None,
        read_only: false,
        system: false,
        backend: Backend::Gvfs { uri },
      });
    }
  }
  // Phones and cameras plugged in but not mounted.
  for v in &gio.volumes {
    let Some(root) = &v.activation_root else {
      continue;
    };
    let scheme = root.split_once("://").map_or("", |(s, _)| s);
    if v.mounted || !matches!(scheme, "mtp" | "gphoto2" | "afc") {
      continue;
    }
    let candidate = Volume {
      kind: VolumeKind::Phone,
      name: v.name.clone(),
      mount_point: None,
      mounted: false,
      source: root.clone(),
      fs_type: scheme.to_string(),
      size: None,
      read_only: false,
      system: false,
      backend: Backend::Gvfs {
        uri: Some(root.clone()),
      },
    };
    // gio may not have noticed a mount yet that the gvfs directory already shows.
    if !volumes.iter().any(|o| o.same(&candidate)) {
      volumes.push(candidate);
    }
  }
  // The root first, then by kind, mounted before not mounted, then by name.
  let order = |v: &Volume| {
    let root = v.mount_point.as_deref() == Some(Path::new("/"));
    (v.system, !root, v.kind, v.mount_point.is_none())
  };
  volumes.sort_by(|a, b| {
    order(a)
      .cmp(&order(b))
      .then_with(|| crate::fs::sort::natural_cmp(&a.name, &b.name))
  });
  Mounts { all, volumes }
}

/// An automount point nothing is mounted on yet. Its kind comes from fstab.
fn automount(m: &Mount, fstab: &str, home: Option<&Path>) -> Volume {
  let (source, fs_type) =
    fstab_entry(fstab, &m.mount_point).unwrap_or_else(|| (m.source.clone(), String::new()));
  Volume {
    kind: classify(&fs_type, &source).unwrap_or(VolumeKind::Disk),
    name: mount_name(m),
    mount_point: Some(m.mount_point.clone()),
    mounted: false,
    source,
    fs_type,
    size: None,
    read_only: m.read_only,
    system: is_system_path(&m.mount_point, home),
    backend: Backend::Automount,
  }
}

fn block_backend(b: &BlockDevice, blocks: &[BlockDevice]) -> Backend {
  let drive = b
    .parent
    .as_ref()
    .and_then(|p| blocks.iter().find(|d| &d.name == p))
    .map(|d| d.path.clone());
  Backend::Block {
    device: b.path.clone(),
    drive,
  }
}

/// The label, the mount point's name, the partition label or the device's name. Partition
/// labels come after the mount point, as they are often generic ("Basic data partition").
fn block_name(b: &BlockDevice, mount_point: Option<&Path>) -> String {
  let non_empty = |s: &String| Some(s.clone()).filter(|s| !s.is_empty());
  non_empty(&b.label)
    .or_else(|| {
      mount_point
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned())
    })
    .or_else(|| (mount_point == Some(Path::new("/"))).then(|| ROOT_NAME.to_string()))
    .or_else(|| non_empty(&b.part_label))
    .unwrap_or_else(|| b.name.clone())
}

/// What an unlabelled root filesystem is called.
pub const ROOT_NAME: &str = "System";

/// The mount point's name, [`ROOT_NAME`] for the root.
fn mount_name(m: &Mount) -> String {
  m.mount_point.file_name().map_or_else(
    || ROOT_NAME.to_string(),
    |n| n.to_string_lossy().into_owned(),
  )
}

// ---- scanning ----

/// Reads what is mounted and what could be. Programs that are missing (`lsblk`, `gio`)
/// leave out what they would have found.
pub fn scan(home: Option<&Path>) -> Mounts {
  build(&read_sources(home))
}

fn read_sources(home: Option<&Path>) -> Sources {
  let mountinfo = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
  let all = parse_mountinfo(&mountinfo);
  // Only read when gvfsd-fuse is mounted there: reading a directory that is not a mount
  // would list nothing anyway, and this never waits on a stale one.
  let gvfs = gvfs_dir()
    .filter(|dir| {
      all
        .iter()
        .any(|m| m.fs_type == "fuse.gvfsd-fuse" && &m.mount_point == dir)
    })
    .map(|dir| {
      let names = std::fs::read_dir(&dir)
        .map(|rd| {
          rd.flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect()
        })
        .unwrap_or_default();
      (dir, names)
    });
  let gio = if gvfs.is_some() {
    output(&["gio", "mount", "-li"])
      .map_or_else(String::new, |o| String::from_utf8_lossy(&o).into_owned())
  } else {
    String::new()
  };
  Sources {
    mountinfo,
    fstab: std::fs::read_to_string("/etc/fstab").unwrap_or_default(),
    lsblk: output(&["lsblk", "-P", "-b", "-o", LSBLK_COLUMNS]).unwrap_or_default(),
    gvfs,
    gio,
    home: home.map(Path::to_path_buf),
  }
}

/// `$XDG_RUNTIME_DIR/gvfs`, where gvfsd-fuse shows gvfs mounts.
pub fn gvfs_dir() -> Option<PathBuf> {
  let runtime = std::env::var_os("XDG_RUNTIME_DIR")
    .map(PathBuf::from)
    .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", super::meta::current_uid())));
  Some(runtime.join("gvfs"))
}

/// Standard output of a program that succeeded.
fn output(argv: &[&str]) -> Option<Vec<u8>> {
  let out = Command::new(argv[0])
    .args(&argv[1..])
    .stdin(Stdio::null())
    .stderr(Stdio::null())
    .output()
    .ok()?;
  out.status.success().then_some(out.stdout)
}

// ---- operations ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountOp {
  Mount,
  Unmount,
  /// Unmount, then power off the drive or release the phone.
  Eject,
}

impl MountOp {
  pub fn name(self) -> &'static str {
    match self {
      MountOp::Mount => "mount",
      MountOp::Unmount => "unmount",
      MountOp::Eject => "eject",
    }
  }

  /// `Mounting`, while it runs.
  pub fn verb(self) -> &'static str {
    match self {
      MountOp::Mount => "Mounting",
      MountOp::Unmount => "Unmounting",
      MountOp::Eject => "Ejecting",
    }
  }

  pub fn past(self) -> &'static str {
    match self {
      MountOp::Mount => "Mounted",
      MountOp::Unmount => "Unmounted",
      MountOp::Eject => "Ejected",
    }
  }
}

/// One step of an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
  Run(Vec<String>),
  /// Look into the directory, which mounts an automount point.
  Access(PathBuf),
}

/// The steps that carry out `op` on `volume`, or why it cannot be done.
pub fn plan(volume: &Volume, op: MountOp) -> Result<Vec<Step>, String> {
  let run = |argv: &[&str]| Step::Run(argv.iter().map(|s| (*s).to_string()).collect());
  let path_arg = |p: &Path| p.to_string_lossy().into_owned();
  let name = &volume.name;
  match op {
    MountOp::Mount if volume.mounted => Err(format!("mount: {name} is already mounted")),
    MountOp::Unmount if !volume.mounted => Err(format!("unmount: {name} is not mounted")),
    MountOp::Eject if !volume.can_eject() => Err(format!("eject: {name} cannot be ejected")),
    _ => Ok(match (&volume.backend, op) {
      (Backend::Block { device, .. }, MountOp::Mount) => {
        vec![run(&["udisksctl", "mount", "-b", &path_arg(device)])]
      }
      (Backend::Block { device, .. }, MountOp::Unmount) => {
        vec![run(&["udisksctl", "unmount", "-b", &path_arg(device)])]
      }
      (Backend::Block { device, drive }, MountOp::Eject) => {
        let mut steps = Vec::new();
        if volume.mounted {
          steps.push(run(&["udisksctl", "unmount", "-b", &path_arg(device)]));
        }
        if volume.kind == VolumeKind::Optical {
          steps.push(run(&["eject", &path_arg(device)]));
        } else {
          let drive = drive.as_deref().unwrap_or(device);
          steps.push(run(&["udisksctl", "power-off", "-b", &path_arg(drive)]));
        }
        steps
      }
      (Backend::Gvfs { uri }, op) => {
        // A mounted one goes by its FUSE path: gio maps it to the mount itself, so a URI
        // rebuilt here can never miss it.
        let target = match (&volume.mount_point, uri) {
          (Some(p), _) if volume.mounted => path_arg(p),
          (_, Some(uri)) => uri.clone(),
          (Some(p), None) => path_arg(p),
          (None, None) => return Err(format!("{}: {name}: no location", op.name())),
        };
        let flag = match op {
          MountOp::Mount => None,
          MountOp::Unmount => Some("-u"),
          MountOp::Eject => Some("-e"),
        };
        vec![run(
          &std::iter::once("gio")
            .chain(std::iter::once("mount"))
            .chain(flag)
            .chain(std::iter::once(target.as_str()))
            .collect::<Vec<_>>(),
        )]
      }
      (Backend::Automount, MountOp::Mount) => match &volume.mount_point {
        Some(p) => vec![Step::Access(p.clone())],
        None => return Err(format!("mount: {name}: no mount point")),
      },
      (Backend::Automount, _) => {
        return Err(format!(
          "{}: {name} is mounted on demand by the system",
          op.name()
        ));
      }
      (Backend::Fuse | Backend::Kernel, MountOp::Mount) => {
        return Err(format!(
          "mount: {name}: mount it with the program that made it"
        ));
      }
      (Backend::Fuse, _) => match &volume.mount_point {
        Some(p) => vec![run(&["fusermount3", "-u", &path_arg(p)])],
        None => return Err(format!("{}: {name}: no mount point", op.name())),
      },
      (Backend::Kernel, _) => match &volume.mount_point {
        Some(p) => vec![run(&["umount", &path_arg(p)])],
        None => return Err(format!("{}: {name}: no mount point", op.name())),
      },
    }),
  }
}

/// A volume for a URI typed by the user (`smb://nas/media`), for `gio`.
pub fn uri_volume(uri: &str) -> Volume {
  let scheme = uri.split_once("://").map_or("", |(s, _)| s);
  Volume {
    kind: if matches!(scheme, "mtp" | "gphoto2" | "afc") {
      VolumeKind::Phone
    } else {
      VolumeKind::Network
    },
    name: uri.to_string(),
    mount_point: None,
    mounted: false,
    source: uri.to_string(),
    fs_type: scheme.to_string(),
    size: None,
    read_only: false,
    system: false,
    backend: Backend::Gvfs {
      uri: Some(uri.to_string()),
    },
  }
}

/// Runs `op` on `volume`, waiting for it. On success, returns where the volume is mounted
/// afterwards, when it is and that could be found, and the mounts as they are now.
pub fn run(
  volume: &Volume,
  op: MountOp,
  home: Option<&Path>,
) -> (Result<Option<PathBuf>, String>, Mounts) {
  let result = plan(volume, op).and_then(|steps| {
    for step in steps {
      run_step(&step, op)?;
    }
    Ok(())
  });
  let mounts = scan(home);
  let result = result.map(|()| {
    mounts
      .volumes
      .iter()
      .find(|v| v.mounted && v.same(volume))
      .and_then(|v| v.mount_point.clone())
  });
  (result, mounts)
}

fn run_step(step: &Step, op: MountOp) -> Result<(), String> {
  match step {
    Step::Access(path) => std::fs::read_dir(path)
      .map(drop)
      .map_err(|e| format!("{}: {}: {e}", op.name(), path.display())),
    Step::Run(argv) => {
      let program = &argv[0];
      let out = Command::new(program)
        .args(&argv[1..])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
          if e.kind() == io::ErrorKind::NotFound {
            format!("{}: {program} is not installed", op.name())
          } else {
            format!("{}: could not run {program}: {e}", op.name())
          }
        })?;
      if out.status.success() {
        return Ok(());
      }
      let stderr = String::from_utf8_lossy(&out.stderr);
      let reason = stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("failed");
      Err(format!("{}: {program}: {}", op.name(), reason))
    }
  }
}

// ---- watching ----

/// Wakes when what [`scan`] finds may have changed: a mount or unmount (the kernel flags
/// mountinfo), a block or USB device plugged in or out, or a gvfs mount coming or going.
/// Polls the devices every `every`; mount changes wake it at once.
pub struct Watcher {
  mountinfo: Option<std::fs::File>,
  devices: Vec<OsString>,
  every: std::time::Duration,
}

impl Watcher {
  pub fn new(every: std::time::Duration) -> Watcher {
    let mut w = Watcher {
      mountinfo: std::fs::File::open("/proc/self/mountinfo").ok(),
      devices: Vec::new(),
      every,
    };
    w.drain();
    w.devices = device_names();
    w
  }

  /// Blocks until something changed.
  pub fn wait(&mut self) {
    loop {
      let flagged = match &self.mountinfo {
        Some(f) => poll_priority(f, self.every),
        None => {
          std::thread::sleep(self.every);
          false
        }
      };
      if flagged {
        self.drain();
        return;
      }
      let devices = device_names();
      if devices != self.devices {
        self.devices = devices;
        return;
      }
    }
  }

  /// Reads mountinfo to the end, which the kernel wants before it flags the next change.
  fn drain(&mut self) {
    use std::io::Seek;
    if let Some(f) = &mut self.mountinfo {
      let _ = f.rewind();
      let _ = io::copy(f, &mut io::sink());
    }
  }
}

/// Whether `file` became readable with priority (a mount table change) within `timeout`.
fn poll_priority(file: &std::fs::File, timeout: std::time::Duration) -> bool {
  use std::os::fd::AsRawFd;
  let mut fd = libc::pollfd {
    fd: file.as_raw_fd(),
    events: libc::POLLPRI,
    revents: 0,
  };
  let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
  // SAFETY: one valid pollfd, borrowed for the call.
  let n = unsafe { libc::poll(&mut fd, 1, ms) };
  n > 0 && fd.revents & (libc::POLLPRI | libc::POLLERR) != 0
}

/// Block devices, USB devices and gvfs mounts by name, as a cheap fingerprint.
fn device_names() -> Vec<OsString> {
  fn add(names: &mut Vec<OsString>, dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
      names.extend(rd.flatten().map(|e| e.file_name()));
    }
  }
  let mut names = Vec::new();
  add(&mut names, Path::new("/sys/class/block"));
  // One directory per USB bus, holding one entry per device on it.
  if let Ok(rd) = std::fs::read_dir("/dev/bus/usb") {
    for bus in rd.flatten() {
      names.push(bus.file_name());
      add(&mut names, &bus.path());
    }
  }
  if let Some(dir) = gvfs_dir() {
    add(&mut names, &dir);
  }
  names.sort();
  names
}
