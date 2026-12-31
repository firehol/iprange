use super::*;
use crate::{
    fixed_tree::{Codec, Cursor, CursorDirection, CursorItem},
    mapping::ByteSource,
    slotted_page::Header,
    MembershipCache,
};

pub(super) fn tag(d: [u8; 32]) -> u32 {
    u32::from_le_bytes([d[0], d[1], d[2], d[3]])
}
const BAD: Error = Error::Corrupt("membership reverse cache unavailable");
pub(super) fn cache<S: RetiringStore>(s: &S) -> Result<&MembershipCache> {
    s.reverse_cache().ok_or(BAD)
}
pub(super) fn cache_mut<S: RetiringStore>(s: &mut S) -> Result<&mut MembershipCache> {
    s.reverse_cache_mut().ok_or(BAD)
}
struct Entry;
impl CursorItem<IdCodec> for Entry {
    type Output = Record;
    fn read<P: ByteSource>(
        &mut self,
        page: P,
        header: &Header,
        _: u32,
        index: usize,
    ) -> Result<Record> {
        IdCodec::read_leaf(IdCodec::leaf_cell(page, header, index)?)
    }
}

// Rebuild before changing the ID tree. Falling back never publishes a partial index.
pub(crate) fn ensure<S: RetiringStore>(
    store: &mut S,
    state: &mut State,
    adding: bool,
) -> Result<()> {
    if state.hash_root != 1 {
        return Ok(());
    }
    let ram = store.reserve_reverse(state.entry_count + u64::from(adding))?;
    if ram && cache(store)?.ready(state.entry_count) {
        return Ok(());
    }
    if let Some(c) = store.reverse_cache_mut() {
        c.reset()
    }
    let mut root = 0;
    let mut seen = 0;
    let mut cursor = Cursor::<IdCodec>::new(store, state.id_root, CursorDirection::Forward)?;
    while let Some(record) = cursor.next(store, &mut Entry)? {
        if seen % 256 == 0 {
            store.check_scan()?
        }
        if ram {
            cache_mut(store)?.insert(tag(record.digest), record.id)?;
        } else {
            let hash = encode_hash(HashKey {
                digest: record.digest,
                word_count: record.word_count,
                id: record.id,
            });
            mutate_insert::<HashCodec, S>(store, &mut root, &hash)?;
        }
        seen += 1;
        if ram && seen % 24576 == 0 {
            store.release_scan()
        }
    }
    if seen != state.entry_count {
        return Err(Error::Corrupt("membership index rebuild count mismatch"));
    }
    if ram {
        cache_mut(store)?.finish(seen)?
    } else {
        state.hash_root = root
    }
    Ok(())
}
