//! Bounded absolute owner counts for live membership edits.
use crate::contract::{u32_le, u64_le, ValueKind, PAGE_SIZE};
use crate::error::{Error, Result};
use crate::mapping::{ByteSource, PageMut};

pub(crate) const START: usize = 304;
const CAP: usize = 128;
const BAD: Error = Error::Corrupt("invalid membership count table");

#[derive(Debug)]
pub(crate) struct Counts {
    ids: [u32; CAP],
    values: [u64; CAP],
    len: usize,
}

impl Default for Counts {
    fn default() -> Self {
        Self {
            ids: [0; CAP],
            values: [0; CAP],
            len: 0,
        }
    }
}

pub(crate) fn end<S: ByteSource>(page: S) -> Option<usize> {
    let n = crate::contract::u32_source(page, START)? as usize;
    (n <= CAP).then(|| if n == 0 { START } else { START + 4 + n * 12 })
}

pub(crate) fn valid<S: ByteSource>(page: S) -> bool {
    let Some(end) = end(page) else { return false };
    if !page.all_zero(end, PAGE_SIZE - end) {
        return false;
    }
    if end == START {
        return true;
    }
    let max = match page.byte(12).and_then(ValueKind::from_wire) {
        Some(ValueKind::Membership) => u64_le(page, 80),
        Some(ValueKind::Structured) => u64_le(page, 200),
        _ => return false,
    };
    if u64::from(u32_le(page, START)) > u64_le(page, 104) {
        return false;
    }
    let mut prev = 0;
    for at in (START + 4..end).step_by(12) {
        let id = u32_le(page, at);
        let count = u64_le(page, at + 4);
        if id <= prev || u64::from(id) >= u64_le(page, 112) || count == 0 || count > max {
            return false;
        }
        prev = id;
    }
    true
}

impl Counts {
    pub(crate) fn read<S: ByteSource>(page: S) -> Result<Self> {
        let mut table = Self::default();
        if !crate::close_proof::marked(page) {
            return Ok(table);
        }
        if !valid(page) {
            return Err(BAD);
        }
        table.len = u32_le(page, START) as usize;
        for i in 0..table.len {
            let at = START + 4 + 12 * i;
            table.ids[i] = u32_le(page, at);
            table.values[i] = u64_le(page, at + 4);
        }
        Ok(table)
    }
    pub(crate) fn write(&self, page: &mut PageMut<'_>) -> Result<()> {
        if self.len == 0 {
            return Ok(());
        }
        page.put_u32(START, self.len as u32)?;
        for i in 0..self.len {
            let at = START + 4 + 12 * i;
            page.put_u32(at, self.ids[i])?;
            page.put_u64(at + 4, self.values[i])?;
        }
        if !valid(page.view()) {
            return Err(BAD);
        }
        Ok(())
    }
    pub(crate) fn len(&self) -> usize {
        self.len
    }
    pub(crate) fn get(&self, id: u32) -> Option<u64> {
        self.ids[..self.len]
            .binary_search(&id)
            .ok()
            .map(|i| self.values[i])
    }
    pub(crate) fn set(&mut self, id: u32, count: u64) -> bool {
        match self.ids[..self.len].binary_search(&id) {
            Ok(i) if count == 0 => {
                self.ids.copy_within(i + 1..self.len, i);
                self.values.copy_within(i + 1..self.len, i);
                self.len -= 1;
            }
            Ok(i) => self.values[i] = count,
            Err(_) if count == 0 => {}
            Err(_) if self.len == CAP => return false,
            Err(i) => {
                self.ids.copy_within(i..self.len, i + 1);
                self.values.copy_within(i..self.len, i + 1);
                self.ids[i] = id;
                self.values[i] = count;
                self.len += 1;
            }
        }
        true
    }
}

#[test]
fn full_table_updates_and_removes_before_reuse() {
    let mut counts = Counts::default();
    for i in (1..=128).rev() {
        assert!(counts.set(i, u64::from(i) + 1));
    }
    assert!(!counts.set(129, 2));
    assert!(counts.set(64, 100));
    assert_eq!(counts.get(64), Some(100));
    assert!(counts.set(64, 0));
    assert_eq!(counts.get(64), None);
    assert!(counts.set(129, 2));
    assert_eq!(counts.get(65), Some(66));
}
