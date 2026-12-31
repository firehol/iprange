//! Reusable, writer-owned lookup hints. Only an exact generation may reuse the table.
use crate::error::{Error, Result};
use crate::live_namespace::Identity;
use crate::writer_core::WriterInfo;

#[derive(Debug, PartialEq, Eq)]
struct Stamp(Identity, [u8; 16], u64, [u8; 16]);
impl Stamp {
    fn new(file: Identity, info: WriterInfo) -> Self {
        Self(
            file,
            info.database_id,
            info.transaction_id,
            info.commit_nonce,
        )
    }
}

/// Writer-owned reverse lookup table. Default sizes itself on demand.
/// Use `new(bytes)` only when a fixed storage ceiling is required.
/// Reuse across closes by moving it into the next writer. Discarding it is safe.
#[derive(Default)]
pub struct MembershipCache {
    slots: Vec<(u32, u32)>,
    fixed: bool,
    size: usize,
    complete: bool,
    stamp: Option<Stamp>,
}
impl std::fmt::Debug for MembershipCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MembershipCache")
            .field("capacity", &self.slots.len())
            .field("size", &self.size)
            .finish()
    }
}
impl MembershipCache {
    /// Allocate at most the given bytes of slot storage before editing.
    pub fn new(bytes: usize) -> Result<Self> {
        let count = (bytes / 8).min(u32::MAX as usize);
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(count)
            .map_err(|_| Error::BudgetExceeded("membership cache allocation"))?;
        slots.resize(count, (0, 0));
        Ok(Self {
            slots,
            fixed: true,
            ..Self::default()
        })
    }
    pub(crate) fn attach(&mut self, file: Identity, info: WriterInfo) {
        if self.stamp.take() != Some(Stamp::new(file, info)) {
            self.reset();
        }
    }
    pub(crate) fn stamp(&mut self, file: Identity, info: WriterInfo) {
        if self.complete {
            self.stamp = Some(Stamp::new(file, info))
        }
    }
    pub(crate) fn reset(&mut self) {
        if self.size != 0 {
            self.slots.fill((0, 0))
        }
        self.size = 0;
        self.complete = false;
        self.stamp = None;
    }
    pub(crate) fn supports(&self, n: u64) -> bool {
        !self.fixed || self.fits(n)
    }
    pub(crate) fn fits(&self, n: u64) -> bool {
        !self.slots.is_empty() && n <= self.slots.len() as u64 * 4 / 5
    }
    // Aim for two-thirds load, with room for growth before the 80% limit.
    pub(crate) fn reserve(&mut self, n: u64, check: impl FnMut() -> Result<()>) -> Result<bool> {
        if self.fits(n) {
            return Ok(true);
        }
        if self.fixed {
            return Ok(false);
        }
        self.resize(n, check)
    }

    pub(crate) fn trim(&mut self, check: impl FnMut() -> Result<()>) -> Result<()> {
        if !self.fixed
            && self.complete
            && (self.slots.len() > 8 && self.size < self.slots.len() / 3)
        {
            // A failed optional shrink leaves the working table intact.
            self.resize(self.size as u64, check)?;
        }
        Ok(())
    }

    fn resize(&mut self, n: u64, mut check: impl FnMut() -> Result<()>) -> Result<bool> {
        let target = n.saturating_add(n.div_ceil(2)).max(8);
        let Ok(count) = usize::try_from(target) else {
            return Ok(false);
        };
        check()?;
        let mut next = Self::default();
        if next.slots.try_reserve_exact(count).is_err() {
            return Ok(false);
        }
        next.slots.resize(count, (0, 0));
        if self.size != 0 {
            for (i, &(h, id)) in self.slots.iter().enumerate() {
                if i % 1024 == 0 {
                    check()?;
                }
                if id != 0 {
                    next.insert(h, id)?;
                }
            }
        }
        self.slots = next.slots;
        Ok(true)
    }

    pub(crate) fn ready(&self, n: u64) -> bool {
        self.complete && self.size as u64 == n
    }
    pub(crate) fn finish(&mut self, n: u64) -> Result<()> {
        if n != self.size as u64 {
            return Err(Error::Corrupt("membership cache count mismatch"));
        }
        self.complete = true;
        Ok(())
    }
    fn home(&self, h: u32) -> usize {
        Self::bucket(h, self.slots.len())
    }
    fn bucket(h: u32, slots: usize) -> usize {
        // Dynamic tables may exceed the 32-bit ID space.
        ((u128::from(h) * slots as u128) >> 32) as usize
    }
    fn next(&self, i: usize) -> usize {
        if i + 1 == self.slots.len() {
            0
        } else {
            i + 1
        }
    }
    pub(crate) fn find(
        &self,
        h: u32,
        mut equal: impl FnMut(u32) -> Result<bool>,
    ) -> Result<Option<u32>> {
        let mut i = self.home(h);
        while self.slots[i].1 != 0 {
            let (key, id) = self.slots[i];
            if key == h && equal(id)? {
                return Ok(Some(id));
            }
            i = self.next(i);
        }
        Ok(None)
    }
    pub(crate) fn insert(&mut self, h: u32, id: u32) -> Result<()> {
        if id == 0 || !self.fits(self.size as u64 + 1) {
            return Err(Error::Corrupt("membership cache capacity"));
        }
        let mut i = self.home(h);
        while self.slots[i].1 != 0 {
            i = self.next(i)
        }
        self.slots[i] = (h, id);
        self.size += 1;
        Ok(())
    }
    pub(crate) fn remove(&mut self, h: u32, id: u32) -> Result<()> {
        let mut hole = self.home(h);
        while self.slots[hole] != (h, id) {
            if self.slots[hole].1 == 0 {
                return Err(Error::Corrupt("membership cache entry missing"));
            }
            hole = self.next(hole);
        }
        // Shift only keys whose probe path crossed the hole, including wraparound.
        let mut i = self.next(hole);
        while self.slots[i].1 != 0 {
            let home = self.home(self.slots[i].0);
            let distance = |x: usize| {
                if x >= home {
                    x - home
                } else {
                    self.slots.len() - home + x
                }
            };
            if distance(hole) < distance(i) {
                self.slots[hole] = self.slots[i];
                hole = i
            }
            i = self.next(i);
        }
        self.slots[hole] = (0, 0);
        self.size -= 1;
        Ok(())
    }
}

#[test]
fn collision_chain_survives_wraparound_and_deletion() {
    let mut c = MembershipCache::new(40).unwrap();
    for (h, id) in [(u32::MAX, 1), (0, 2), (u32::MAX, 3), (u32::MAX, 4)] {
        c.insert(h, id).unwrap();
    }
    assert!(!c.fits(5));
    for id in [1, 3, 4] {
        assert_eq!(c.find(u32::MAX, |i| Ok(i == id)).unwrap(), Some(id));
        c.remove(u32::MAX, id).unwrap();
        assert_eq!(c.find(u32::MAX, |i| Ok(i == id)).unwrap(), None);
        assert_eq!(c.find(0, |_| Ok(true)).unwrap(), Some(2));
    }
}

#[test]
fn dynamic_cache_rehashes_grows_and_shrinks_without_losing_ids() {
    #[cfg(target_pointer_width = "64")]
    assert_eq!(
        MembershipCache::bucket(u32::MAX, (1usize << 32) + 2),
        1usize << 32
    );
    let mut c = MembershipCache::default();
    assert!(c.slots.is_empty());
    let tag = |id: u32| id.wrapping_mul(2654435761);
    for id in 1..=220_000 {
        assert!(c.reserve(u64::from(id), || Ok(())).unwrap());
        c.insert(tag(id), id).unwrap();
    }
    c.finish(220_000).unwrap();
    let before = c.slots.as_ptr();
    assert!(c.reserve(220_000, || panic!()).unwrap());
    assert_eq!(before, c.slots.as_ptr());
    assert!(!c.reserve(u64::MAX, || Ok(())).unwrap());
    let mut calls = 0;
    assert!(matches!(
        c.reserve(500_000, || {
            calls += 1;
            if calls == 3 {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        }),
        Err(Error::Cancelled)
    ));
    assert_eq!(before, c.slots.as_ptr());
    for id in 1..=220_000 {
        assert_eq!(c.find(tag(id), |i| Ok(i == id)).unwrap(), Some(id));
        if id > 100 {
            c.remove(tag(id), id).unwrap();
        }
    }
    c.trim(|| Ok(())).unwrap();
    assert!(c.ready(100));
    assert_eq!(c.slots.len(), 150);
    for id in 1..=100 {
        assert_eq!(c.find(tag(id), |i| Ok(i == id)).unwrap(), Some(id));
        c.remove(tag(id), id).unwrap();
    }
    c.trim(|| Ok(())).unwrap();
    assert!(c.ready(0));
    assert_eq!(c.find(0, |_| Ok(true)).unwrap(), None);
    assert!(c.reserve(1, || Ok(())).unwrap());
    c.insert(0, 1).unwrap();
}
