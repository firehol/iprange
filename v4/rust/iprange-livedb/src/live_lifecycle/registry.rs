//! Offline relocation keeps the adjacent name occupied throughout the exchange.
use super::transition::LockedMain;
use crate::{
    error::{Error, Result},
    live_sidecar::Sidecar,
    path, CancellationToken,
};
use std::{
    ffi::CString,
    fs::{self, File},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

const INVALID: Error = Error::WrongState("invalid live registration marker");

fn directory(path: &Path) -> Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(INVALID);
    }
    Ok(())
}

fn destination(main: &Path, depth: usize, id: u128) -> Result<PathBuf> {
    if depth > 32 {
        return Err(INVALID);
    }
    let absolute = fs::canonicalize(main)?;
    let root = absolute.ancestors().nth(depth + 1).ok_or(INVALID)?;
    let dir = root.join(".iprange-readers");
    directory(&dir)?;
    Ok(dir.join(format!("{id:032x}.readers")))
}

fn marker(dir: &Path) -> Result<(usize, u128)> {
    directory(dir)?;
    let mut entries = fs::read_dir(dir)?;
    let entry = entries.next().ok_or(INVALID)??;
    if entries.next().is_some() || !entry.file_type()?.is_dir() {
        return Err(INVALID);
    }
    let text = entry.file_name().into_string().map_err(|_| INVALID)?;
    let (depth, id) = text
        .strip_prefix("v1-")
        .and_then(|s| s.split_once('-'))
        .ok_or(INVALID)?;
    let depth: usize = depth.parse().map_err(|_| INVALID)?;
    let id = u128::from_str_radix(id, 16).map_err(|_| INVALID)?;
    if text != format!("v1-{depth}-{id:032x}") {
        return Err(INVALID);
    }
    Ok((depth, id))
}

pub(crate) fn resolve(main: &Path, adjacent: PathBuf) -> Result<(PathBuf, Option<u128>)> {
    if !fs::symlink_metadata(&adjacent).is_ok_and(|m| m.is_dir()) {
        return Ok((adjacent, None));
    }
    let (depth, id) = marker(&adjacent)?;
    Ok((destination(main, depth, id)?, Some(id)))
}

/// Move a quiescent live registration into an existing .iprange-readers
/// directory below the specified ancestor of the main file. The parent of
/// the main is depth zero. Requires a private, same-filesystem namespace.
/// Retry the same call after interruption, including directory sync failure.
pub fn relocate_live_registration(
    main: impl AsRef<Path>,
    depth: usize,
    cancellation: &CancellationToken,
) -> Result<PathBuf> {
    let locked = LockedMain::open(main.as_ref(), cancellation)?;
    let main = &locked.path;
    let adjacent = path::canonical_sidecar(main)?;
    let table = Sidecar::open(main, locked.bootstrap.meta.database_id)?;
    let id = u128::from_be_bytes(table.header.sidecar_id);
    let target = destination(main, depth, id)?;
    let parent = target.parent().ok_or(INVALID)?;
    if fs::symlink_metadata(&adjacent)?.is_dir() {
        if marker(&adjacent)? != (depth, id) {
            return Err(INVALID);
        }
    } else {
        match fs::create_dir(&target) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => directory(&target)?,
            Err(e) => return Err(e.into()),
        }
        if fs::read_dir(&target)?.next().is_none() {
            fs::create_dir(target.join(format!("v1-{depth}-{id:032x}")))?;
        }
        if marker(&target)? != (depth, id) {
            return Err(INVALID);
        }
        File::open(&target)?.sync_all()?;
        File::open(parent)?.sync_all()?;
        table.verify_path()?;
        table.verify_header()?;
        cancellation.check()?;
        exchange(&adjacent, &target)?;
    }
    File::open(parent)?.sync_all()?;
    File::open(fs::canonicalize(main)?.parent().ok_or(INVALID)?)?.sync_all()?;
    crate::live_namespace::verify_path(&target, table.local_identity())?;
    Ok(target)
}

fn exchange(left: &Path, right: &Path) -> Result<()> {
    let left = CString::new(left.as_os_str().as_bytes()).map_err(|_| INVALID)?;
    let right = CString::new(right.as_os_str().as_bytes()).map_err(|_| INVALID)?;
    // SAFETY: both NUL-terminated path buffers remain live for the syscall.
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            left.as_ptr(),
            libc::AT_FDCWD,
            right.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
