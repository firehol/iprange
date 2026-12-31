//! Only timestamp coverage is commutative. Direct replacements retain arrival order.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::mem::size_of;

use crate::cancellation::CancellationToken;
use crate::error::Result;
use crate::heap::Heap;
use crate::key::IpKey;
use crate::range_mutation::UnionInput;
use crate::workflow::AddressRange;
use crate::writer_core::WriterEdit;
use crate::ValueKind;

const SAMPLE: usize = 32;
const RUN: usize = 4096;

#[derive(Debug)]
pub(super) struct TimestampInput<K> {
    union: UnionInput<K>,
    value: u32,
    sample: [Option<AddressRange<K>>; SAMPLE],
    count: usize,
    streaming: bool,
    rows: Vec<AddressRange<K>>,
    buffer_limit_bytes: u64,
}

impl<K: IpKey> TimestampInput<K> {
    pub(super) fn new(max_heap: u64) -> Self {
        // A fallback can enable the locator while replay still owns the buffer.
        let buffer_limit_bytes = if K::WIDTH == 4 {
            max_heap.saturating_sub(crate::range_mutation::MAX_LOCATOR_BYTES)
        } else {
            max_heap
        };
        Self {
            union: UnionInput::new(ValueKind::Direct, max_heap),
            value: 0,
            sample: [None; SAMPLE],
            count: 0,
            streaming: buffer_limit_bytes < (SAMPLE * size_of::<AddressRange<K>>()) as u64,
            rows: Vec::new(),
            buffer_limit_bytes,
        }
    }

    pub(super) fn push(
        &mut self,
        edit: &mut WriterEdit<'_>,
        row: AddressRange<K>,
        value: u32,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.value = value;
        if self.streaming {
            return edit.add_private_constant_range(row.from, row.to, value, &mut self.union);
        }
        if self.count < SAMPLE {
            self.sample[self.count] = Some(row);
            self.count += 1;
            if self.count < SAMPLE {
                return Ok(());
            }
            let ordered = self
                .sample
                .windows(2)
                .all(|w| w[0].unwrap().from <= w[1].unwrap().from);
            if ordered || !self.grow(cancel)? {
                self.streaming = true;
                return self.flush_sample(edit);
            }
            self.rows.extend(self.sample.iter().flatten().copied());
            return Ok(());
        }
        if self.rows.len() == self.rows.capacity() && !self.grow(cancel)? {
            self.streaming = true;
            self.replay(edit, cancel, false)?;
            return edit.add_private_constant_range(row.from, row.to, value, &mut self.union);
        }
        self.rows.push(row);
        Ok(())
    }

    fn flush_sample(&mut self, edit: &mut WriterEdit<'_>) -> Result<()> {
        for r in self.sample[..self.count].iter().flatten() {
            edit.add_private_constant_range(r.from, r.to, self.value, &mut self.union)?;
        }
        Ok(())
    }

    fn grow(&mut self, cancel: &CancellationToken) -> Result<bool> {
        let mut heap = Heap::new(self.buffer_limit_bytes);
        let old = self.rows.capacity();
        if heap
            .reserve_bytes(old * size_of::<AddressRange<K>>(), "timestamp ranges")
            .is_err()
        {
            return Ok(false);
        }
        let capacity = old.saturating_mul(2).max(SAMPLE);
        let Ok(mut next) = heap.vector(capacity, "timestamp ranges") else {
            return Ok(false);
        };
        for chunk in self.rows.chunks(RUN) {
            cancel.check()?;
            next.extend_from_slice(chunk);
        }
        self.rows = next;
        Ok(true)
    }

    fn replay(
        &mut self,
        edit: &mut WriterEdit<'_>,
        cancel: &CancellationToken,
        sort: bool,
    ) -> Result<()> {
        let mut rows = std::mem::take(&mut self.rows);
        let mut emit = |r: AddressRange<K>| {
            edit.add_private_constant_range(r.from, r.to, self.value, &mut self.union)
        };
        let remaining =
            self.buffer_limit_bytes - (rows.capacity() * size_of::<AddressRange<K>>()) as u64;
        let heads = sort
            .then(|| {
                Heap::new(remaining)
                    .vector(rows.len().div_ceil(RUN), "timestamp runs")
                    .ok()
            })
            .flatten();
        let Some(heads) = heads else {
            for chunk in rows.chunks(RUN) {
                cancel.check()?;
                for &r in chunk {
                    emit(r)?;
                }
            }
            return Ok(());
        };
        // One cursor per run. Bound sort work between cancellation checks.
        let mut heap = BinaryHeap::from(heads);
        for (i, chunk) in rows.chunks_mut(RUN).enumerate() {
            cancel.check()?;
            chunk.sort_unstable_by_key(|r| r.from);
            heap.push(Reverse((chunk[0].from, i * RUN)));
        }
        let mut emitted = 0;
        while let Some(mut head) = heap.peek_mut() {
            if emitted % RUN == 0 {
                cancel.check()?;
            }
            let Reverse((_, i)) = *head;
            emit(rows[i])?;
            emitted += 1;
            if i + 1 == rows.len() || (i + 1) % RUN == 0 {
                std::collections::binary_heap::PeekMut::pop(head);
            } else {
                *head = Reverse((rows[i + 1].from, i + 1));
            }
        }
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        edit: &mut WriterEdit<'_>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        cancel.check()?;
        if !self.streaming {
            if self.count < SAMPLE {
                self.flush_sample(edit)?;
            } else {
                self.replay(edit, cancel, true)?;
            }
        }
        edit.finish_private_constant_ranges(&mut self.union)
    }
}
