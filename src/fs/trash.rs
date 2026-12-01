//! Moving entries to the trash, following the freedesktop.org trash specification, so file
//! managers and `trash-restore` can find and restore them: the home trash
//! (`$XDG_DATA_HOME/Trash`) for the home filesystem, and a trash at the top of each other
//! local volume (`$topdir/.Trash/$uid` or `$topdir/.Trash-$uid`).

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::mounts;

/// Why an entry could not be trashed into a given trash.
enum TrashError {
  /// It is on another filesystem than that trash.
  OtherFilesystem,
  Failed(String),
}

/// Moves `path` into the home trash at `root` (holding `files/` and `info/`) and returns
/// where it ended up. An entry on another filesystem goes into that volume's own trash
/// instead, when it is a local one. The entry is renamed, never copied, so nothing is ever
/// deleted as a fallback: network shares and phones have no trash and are refused.
pub fn trash(path: &Path, root: &Path) -> Result<PathBuf, String> {
  let path = std::path::absolute(path).map_err(|e| format!("trash: {}: {e}", path.display()))?;
  match trash_into(&path, root, None) {
    Ok(target) => Ok(target),
    Err(TrashError::Failed(e)) => Err(e),
    Err(TrashError::OtherFilesystem) => {
      let (path, root, topdir) = volume_trash(&path)?;
      match trash_into(&path, &root, Some(&topdir)) {
        Ok(target) => Ok(target),
        Err(TrashError::Failed(e)) => Err(e),
        // A bind mount or btrfs subvolume inside the volume: its top is not the trash's.
        Err(TrashError::OtherFilesystem) => Err(format!(
          "trash: {}: on another filesystem than its volume's trash; use dD to delete",
          shown(&path)
        )),
      }
    }
  }
}

fn shown(path: &Path) -> String {
  path.file_name().map_or_else(
    || path.display().to_string(),
    |n| n.to_string_lossy().into_owned(),
  )
}

/// For an entry on another volume than the home trash: the entry with its directory
/// resolved (so it lies under the volume's top directory, as the kernel sees it), the
/// volume's trash, and its top directory, which the paths in that trash are relative to.
fn volume_trash(path: &Path) -> Result<(PathBuf, PathBuf, PathBuf), String> {
  let name = shown(path);
  let err = |why: &str| format!("trash: {name}: {why}; use dD to delete");
  // A symlink entry stays the link itself: only its directory is resolved.
  let path = match (path.parent().map(Path::canonicalize), path.file_name()) {
    (Some(Ok(parent)), Some(file)) => parent.join(file),
    _ => return Err(err("cannot find its volume")),
  };
  let all = mounts::parse_mountinfo(&fs::read("/proc/self/mountinfo").unwrap_or_default());
  let mount = mounts::mount_of(&all, &path).ok_or_else(|| err("cannot find its volume"))?;
  match mounts::classify(&mount.fs_type, &mount.source) {
    Some(kind) if kind.is_remote() => return Err(err("network shares and phones have no trash")),
    None => return Err(err("this filesystem has no trash")),
    Some(_) if mount.read_only => return Err(err("the volume is read-only")),
    Some(_) => {}
  }
  let topdir = mount.mount_point.clone();
  let root = topdir_trash(&topdir, super::meta::current_uid()).map_err(|e| err(&e))?;
  Ok((path, root, topdir))
}

/// The trash user `uid` uses on the volume whose top directory is `topdir`.
fn topdir_trash(topdir: &Path, uid: u32) -> Result<PathBuf, String> {
  // An administrator-made `.Trash`, shared by the users, is only trusted when it is a real
  // directory with the sticky bit, so users cannot remove each other's subdirectories.
  let shared = topdir.join(".Trash");
  if let Ok(meta) = fs::symlink_metadata(&shared)
    && meta.is_dir()
    && meta.mode() & 0o1000 != 0
  {
    return Ok(shared.join(uid.to_string()));
  }
  let own = topdir.join(format!(".Trash-{uid}"));
  if let Ok(meta) = fs::symlink_metadata(&own)
    && (!meta.is_dir() || meta.uid() != uid)
  {
    return Err(format!("{} is not a trash of yours", own.display()));
  }
  Ok(own)
}

/// Moves the absolute `path` into the trash at `root`. With `topdir`, a volume's trash, the
/// path recorded for restoring it is relative to that directory, as the specification asks.
fn trash_into(path: &Path, root: &Path, topdir: Option<&Path>) -> Result<PathBuf, TrashError> {
  let Some(name) = path.file_name() else {
    return Err(TrashError::Failed(format!(
      "trash: {}: not a file or directory",
      path.display()
    )));
  };
  let shown = name.to_string_lossy().into_owned();
  let err = |e: io::Error| TrashError::Failed(format!("trash: {shown}: {e}"));
  fs::symlink_metadata(path).map_err(err)?;
  if let Ok(root) = root.canonicalize()
    && path.starts_with(&root)
  {
    return Err(TrashError::Failed(format!(
      "trash: {shown}: already in the trash"
    )));
  }
  // A volume's trash is made on the volume, so it is only worth making there.
  if let Some(topdir) = topdir
    && fs::metadata(topdir)
      .and_then(|t| fs::symlink_metadata(path).map(|p| p.dev() != t.dev()))
      .unwrap_or(true)
  {
    return Err(TrashError::OtherFilesystem);
  }
  let files = root.join("files");
  let info = root.join("info");
  // The trash holds other people's deleted files as far as the system knows: private.
  for dir in [root, &files, &info] {
    DirBuilder::new()
      .recursive(true)
      .mode(0o700)
      .create(dir)
      .map_err(err)?;
  }
  let recorded = topdir
    .and_then(|t| path.strip_prefix(t).ok())
    .unwrap_or(path);
  let info_text = format!(
    "[Trash Info]\nPath={}\nDeletionDate={}\n",
    percent_encode(recorded.as_os_str().as_bytes()),
    deletion_date()
  );
  // Creating the info file exclusively reserves the name, also against other programs.
  for n in 1u64.. {
    let mut trashed = name.to_os_string();
    if n > 1 {
      trashed.push(format!(".{n}"));
    }
    let target = files.join(&trashed);
    let mut info_name = trashed.clone();
    info_name.push(".trashinfo");
    let info_path = info.join(info_name);
    if fs::symlink_metadata(&target).is_ok() {
      continue;
    }
    let mut file = match OpenOptions::new()
      .write(true)
      .create_new(true)
      .open(&info_path)
    {
      Ok(f) => f,
      Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
      Err(e) => return Err(err(e)),
    };
    let written = file
      .write_all(info_text.as_bytes())
      .and_then(|()| file.sync_all());
    let moved = written.and_then(|()| fs::rename(path, &target));
    return match moved {
      Ok(()) => Ok(target),
      Err(e) => {
        let _ = fs::remove_file(&info_path);
        if e.raw_os_error() == Some(libc::EXDEV) {
          Err(TrashError::OtherFilesystem)
        } else {
          Err(err(e))
        }
      }
    };
  }
  unreachable!("the name counter does not run out")
}

/// Percent-encodes a path for the `Path=` key, keeping `/` and unreserved characters.
fn percent_encode(bytes: &[u8]) -> String {
  let mut out = String::with_capacity(bytes.len());
  for &b in bytes {
    if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
      out.push(b as char);
    } else {
      out.push_str(&format!("%{b:02X}"));
    }
  }
  out
}

/// Local time now, as `YYYY-MM-DDThh:mm:ss`.
fn deletion_date() -> String {
  let secs = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(0, |d| d.as_secs() as i64);
  super::meta::format_datetime(secs)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_volume_trash_records_paths_relative_to_its_top() {
    let top = tempfile::tempdir().unwrap();
    let top = top.path().canonicalize().unwrap();
    fs::create_dir(top.join("music")).unwrap();
    let file = top.join("music/song.flac");
    fs::write(&file, "x").unwrap();
    let root = topdir_trash(&top, 1000).unwrap();
    assert_eq!(root, top.join(".Trash-1000"));
    let Ok(target) = trash_into(&file, &root, Some(&top)) else {
      panic!("not trashed");
    };
    assert_eq!(target, root.join("files/song.flac"));
    let info = fs::read_to_string(root.join("info/song.flac.trashinfo")).unwrap();
    assert!(info.contains("\nPath=music/song.flac\n"), "{info}");
  }

  #[test]
  fn a_shared_trash_is_used_only_with_the_sticky_bit() {
    use std::os::unix::fs::PermissionsExt;
    let top = tempfile::tempdir().unwrap();
    let top = top.path();
    let shared = top.join(".Trash");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(topdir_trash(top, 1000).unwrap(), top.join(".Trash-1000"));
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
    assert_eq!(topdir_trash(top, 1000).unwrap(), shared.join("1000"));
  }

  #[test]
  fn a_trash_of_someone_else_is_refused() {
    let top = tempfile::tempdir().unwrap();
    let top = top.path();
    fs::write(top.join(".Trash-1000"), "").unwrap();
    assert!(
      topdir_trash(top, 1000)
        .unwrap_err()
        .contains("not a trash of yours")
    );
    let uid = crate::fs::meta::current_uid();
    fs::create_dir(top.join(format!(".Trash-{}", uid + 1))).unwrap();
    assert!(topdir_trash(top, uid + 1).is_err());
  }
}
