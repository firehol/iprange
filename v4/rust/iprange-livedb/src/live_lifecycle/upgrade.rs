//! Offline extension of a bound registration, including relocated Linux tables.
use super::transition::LockedMain;
use crate::{live_sidecar::Sidecar, mapping::Mapping, CancellationToken, Error, Result};
use sha2::{Digest, Sha256};
use std::{
    fs::OpenOptions,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

const CHANGED: Error = Error::CleanupConflict("registration or backup changed during upgrade");

/// Retains exclusive lifetime ownership until the batch finishes.
pub struct OfflineRegistration {
    main: LockedMain,
    table: Sidecar,
}

impl std::fmt::Debug for OfflineRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OfflineRegistration")
            .field("path", &self.table.path)
            .finish()
    }
}

impl OfflineRegistration {
    /// Acquire before any backup. All cooperating services must remain offline.
    pub fn open(path: &Path, cancel: &CancellationToken) -> Result<Self> {
        let main = LockedMain::open(path, cancel)?;
        let table = Sidecar::open(path, main.bootstrap.meta.database_id)?;
        Ok(Self { main, table })
    }

    /// The resolved registration file, never the marker directory.
    pub fn path(&self) -> &Path {
        &self.table.path
    }

    /// Bind the backup to the exact pair and generation, excluding only the trailer.
    pub fn backup_key(&self) -> Result<String> {
        self.main.verify()?;
        let adjacent = crate::path::canonical_sidecar(&self.main.path)?;
        let (resolved, id) = super::registry::resolve(&self.main.path, adjacent)?;
        if resolved != self.table.path
            || id.is_some_and(|v| v != u128::from_be_bytes(self.table.header.sidecar_id))
        {
            return Err(CHANGED);
        }
        self.table.verify_path()?;
        self.table.verify_header()?;
        let mut hash = Sha256::new();
        for file in [&self.main.file, &self.table.file] {
            let m = file.metadata()?;
            hash.update(m.dev().to_le_bytes());
            hash.update(m.ino().to_le_bytes());
            hash.update(m.uid().to_le_bytes());
            hash.update(m.gid().to_le_bytes());
            hash.update(m.mode().to_le_bytes());
        }
        let meta = self.main.bootstrap.meta;
        hash.update(meta.txn_id.to_le_bytes());
        hash.update(meta.commit_nonce);
        let (prefix, _) = self.table.registration_lengths()?;
        let map = Mapping::read_only_view(&self.table.file, prefix)?;
        chunks(&map, |_, data| {
            hash.update(data);
            Ok(())
        })?;
        Ok(format!("{:x}", hash.finalize()))
    }

    /// Record the original geometry independently of the backup file length.
    pub fn backup_name(&self) -> Result<String> {
        Ok(format!(
            "{}.{}",
            self.backup_key()?,
            self.table.file.metadata()?.len()
        ))
    }

    /// Create a private, durable backup without modifying any registration bytes.
    pub fn backup(&self, path: &Path) -> Result<()> {
        if path.file_name().and_then(|n| n.to_str()) != Some(&self.backup_name()?) {
            return Err(CHANGED);
        }
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        let len = self.table.file.metadata()?.len();
        let source = Mapping::read_only_view(&self.table.file, len)?;
        file.set_len(len)?;
        let mut dest = Mapping::read_write_view(&file, len)?;
        chunks(&source, |at, data| {
            dest.bytes_mut(at, data.len())?.write(0, data)
        })?;
        file.sync_all()?;
        self.check_backup(path)?;
        Ok(())
    }

    /// Check the entire backup. Only a new, unused extension may differ.
    /// Returns true for an originally legacy registration.
    pub fn check_backup(&self, path: &Path) -> Result<bool> {
        let file = crate::database_file::open_read_only(path)?;
        let old = file.metadata()?.len();
        let name = format!("{}.{old}", self.backup_key()?);
        if path.file_name().and_then(|n| n.to_str()) != Some(&name) {
            return Err(CHANGED);
        }
        let (prefix, full) = self.table.registration_lengths()?;
        let len = self.table.file.metadata()?.len();
        if !(old == prefix || old == full) || !(len == old || len == full) {
            return Err(CHANGED);
        }
        let saved = Mapping::read_only_view(&file, old)?;
        let current = Mapping::read_only_view(&self.table.file, len)?;
        chunks(&current, |at, data| {
            let mut expected = [0; 256];
            let n = old.saturating_sub(at).min(data.len() as u64) as usize;
            if n != 0 {
                saved.bytes(at, n)?.copy_to(&mut expected[..n]);
            }
            if data != &expected[..data.len()] {
                return Err(CHANGED);
            }
            Ok(())
        })?;
        Ok(old == prefix)
    }

    /// Apply or reverse only the length change backed by this snapshot.
    pub fn resize(&mut self, path: &Path, rollback: bool) -> Result<()> {
        if !self.check_backup(path)? {
            return Ok(());
        }
        let (prefix, full) = self.table.registration_lengths()?;
        let target = if rollback { prefix } else { full };
        let file = &self.table.file;
        if file.metadata()?.len() != target {
            file.set_len(target)?;
        }
        // Also complete an interrupted attempt whose length is already visible.
        file.sync_all()?;
        let reopened = Sidecar::open(&self.main.path, self.main.bootstrap.meta.database_id)?;
        if reopened.local_identity() != self.table.local_identity()
            || reopened.file.metadata()?.len() != target
        {
            return Err(CHANGED);
        }
        self.table = reopened;
        self.check_backup(path)?;
        Ok(())
    }
}

fn chunks(map: &Mapping, mut visit: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<()> {
    let mut buf = [0; 256];
    let mut at = 0;
    while at < map.len() {
        let n = (map.len() - at).min(buf.len() as u64) as usize;
        map.bytes(at, n)?.copy_to(&mut buf[..n]);
        visit(at, &buf[..n])?;
        at += n as u64;
    }
    Ok(())
}
