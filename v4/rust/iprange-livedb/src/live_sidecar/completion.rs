//! Disposable proof that the selected header reached the main-file sync.
use super::{live_namespace, sidecar_length, Identity, Result, Sidecar};
use crate::contract::PAGE_SIZE;
use crate::error::Error;
use crate::mapping::PageView;
use sha2::{Digest, Sha256};

pub(super) const SIZE: usize = 32;

impl Sidecar {
    pub(super) fn completion(&self, main: Identity, page: PageView<'_>) -> [u8; SIZE] {
        let mut hash = Sha256::new();
        hash.update(b"IP4SYNC1");
        for identity in [main, self.identity] {
            let local = live_namespace::public_identity(identity);
            hash.update(local.kind.to_le_bytes());
            hash.update(local.bytes);
        }
        hash.update(self.header.sidecar_id);
        for at in (0..PAGE_SIZE).step_by(128) {
            hash.update(page.array::<128>(at).expect("fixed header block"));
        }
        hash.finalize().into()
    }

    /// The caller holds the admission gate and selected this exact header.
    pub(crate) fn confirmed(&self, main: Identity, page: PageView<'_>) -> Result<bool> {
        let offset = sidecar_length(self.header.capacity)?;
        let guard = self.mapping_guard()?;
        let mapping = guard
            .as_ref()
            .ok_or(Error::WrongState("reader table unavailable"))?;
        if mapping.len() == offset {
            return Ok(false);
        }
        let mut stored = [0; SIZE];
        mapping.bytes(offset, SIZE)?.copy_to(&mut stored);
        drop(guard);
        Ok(stored == self.completion(main, page))
    }

    /// A lost trailer only costs verification. Never flush the reader table here.
    pub(crate) fn confirm(&self, main: Identity, page: PageView<'_>) -> Result<()> {
        let offset = sidecar_length(self.header.capacity)?;
        let digest = self.completion(main, page);
        let mut guard = self.mapping_guard()?;
        let mapping = guard
            .as_mut()
            .ok_or(Error::WrongState("reader table unavailable"))?;
        if mapping.len() != offset {
            mapping.bytes_mut(offset, SIZE)?.write(0, &digest)?;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl Sidecar {
    pub(crate) fn registration_lengths(&self) -> Result<(u64, u64)> {
        let prefix = sidecar_length(self.header.capacity)?;
        Ok((prefix, prefix + SIZE as u64))
    }
}
