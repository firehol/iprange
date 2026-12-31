//! Canonical membership hashing, lookup, and interning.

mod algebra;
mod blob;
pub(crate) mod codec;
mod reverse;
pub(crate) use reverse::ensure as ensure_reverse;
pub(crate) fn retire_reverse<S: RetiringStore>(
    s: &mut S,
    root: u32,
    c: &crate::CancellationToken,
) -> Result<()> {
    fixed_tree::retire_tree::<HashCodec, _, _>(s, root, || c.check())
}
mod record;

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::fixed_tree::{self, RetiredPages, RetiringStore, Store};
use crate::membership_delta::Delta;
use crate::used_bitmap::{self, Kind};

use codec::{
    encode_hash, HashCodec, HashKey, IdCodec, Record, Storage, MAX_WORD_COUNT, REFCOUNT_OFFSET,
};
use record::{encode as encode_record, find as find_record, read_record_words};

pub(crate) use algebra::{combine, combine_operand, Operand};
pub(crate) use record::read_words;
pub(crate) fn word_count<S: Store>(store: &S, root: u32, id: u32) -> Result<u32> {
    Ok(find_record(store, root, id)?
        .ok_or(Error::Corrupt("membership ID is missing"))?
        .record
        .word_count)
}

const HASH_WORDS: usize = 64;

pub(crate) trait Words<S: Store> {
    fn word_count(&self) -> u32;
    fn read_words(&self, store: &S, start: u32, output: &mut [u64]) -> Result<()>;
}

#[derive(Clone, Copy)]
pub(crate) struct State {
    pub(crate) id_root: u32,
    pub(crate) hash_root: u32,
    pub(crate) used_root: u32,
    pub(crate) entry_count: u64,
    pub(crate) id_limit: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Interned {
    pub(crate) id: u32,
    pub(crate) word_count: u32,
    pub(crate) created: bool,
}

struct AddedBit {
    id_root: u32,
    base_id: u32,
    base_words: u32,
    bit: u32,
}

impl<S: Store> Words<S> for AddedBit {
    fn word_count(&self) -> u32 {
        self.base_words.max(self.bit / 64 + 1)
    }

    fn read_words(&self, store: &S, start: u32, output: &mut [u64]) -> Result<()> {
        output.fill(0);
        if self.base_id != 0 && start < self.base_words {
            let count = output.len().min((self.base_words - start) as usize);
            record::read_words(
                store,
                self.id_root,
                self.base_id,
                start,
                &mut output[..count],
            )?;
        }
        let word = self.bit / 64;
        if word >= start && u64::from(word - start) < output.len() as u64 {
            output[(word - start) as usize] |= 1u64 << (self.bit % 64);
        }
        Ok(())
    }
}

pub(crate) fn intern_added_bit<S: RetiringStore>(
    store: &mut S,
    state: &mut State,
    base_id: u32,
    base_words: u32,
    bit: u32,
) -> Result<Interned> {
    crate::work::membership_intern(1);
    if base_id != 0 {
        let base = find_record(store, state.id_root, base_id)?
            .ok_or(Error::Corrupt("membership reference ID is missing"))?;
        let record = base.record;
        if record.word_count != base_words {
            return Err(Error::Corrupt("membership reference length changed"));
        }
        let word_index = bit / 64;
        if word_index < base_words {
            let mut word = [0u64; 1];
            read_record_words(store, &base, word_index, &mut word)?;
            if word[0] & (1u64 << (bit % 64)) != 0 {
                return Ok(Interned {
                    id: base_id,
                    word_count: base_words,
                    created: false,
                });
            }
        }
    }
    let source = AddedBit {
        id_root: state.id_root,
        base_id,
        base_words,
        bit,
    };
    intern_inner(store, state, &source)
}

pub(crate) fn stored_count<S: Store>(store: &S, root: u32, id: u32) -> Result<u64> {
    Ok(find_record(store, root, id)?
        .ok_or(Error::Corrupt("membership ID is missing"))?
        .record
        .refcount)
}

pub(crate) fn apply_delta<S: RetiringStore>(
    store: &mut S,
    state: &mut State,
    delta: Delta,
) -> Result<()> {
    apply_effective_delta(store, state, delta, None)
}

pub(crate) fn apply_effective_delta<S: RetiringStore>(
    store: &mut S,
    state: &mut State,
    delta: Delta,
    current: Option<u64>,
) -> Result<()> {
    reverse::ensure(store, state, false)?;
    // A new, unused entry also carries a zero delta and must be removed.
    if delta.change == 0 {
        let found = find_record(store, state.id_root, delta.id)?
            .ok_or(Error::Corrupt("membership ID is missing"))?;
        if current.is_some() && found.record.refcount == 0 {
            return Err(Error::Corrupt("owner override on new membership"));
        }
        if found.record.refcount != 0 {
            return Ok(());
        }
    }
    crate::work::membership_lookup(1);
    let mut next_refcount = 0;
    let mut retired = RetiredPages::new();
    let record = fixed_tree::mutate_leaf_u64::<IdCodec, S, _>(
        store,
        &mut state.id_root,
        delta.id,
        REFCOUNT_OFFSET,
        &mut retired,
        |record| {
            if current.is_some() && record.refcount == 0 {
                return Err(Error::Corrupt("owner override on new membership"));
            }
            next_refcount = changed_refcount(current.unwrap_or(record.refcount), delta.change)?;
            Ok(if next_refcount == 0 {
                fixed_tree::LeafU64Mutation::Delete
            } else {
                fixed_tree::LeafU64Mutation::Replace(next_refcount)
            })
        },
    )?;
    store.retire_pages(retired.as_slice())?;
    if next_refcount != 0 {
        return Ok(());
    }
    finish_record_removal(store, state, &record)
}

pub(crate) fn contains_indexes<S: Store>(
    store: &S,
    id_root: u32,
    id: u32,
    indexes: &[u32],
    output: &mut [u8],
    cancellation: &crate::cancellation::CancellationToken,
) -> Result<()> {
    if indexes.len() != output.len() {
        return Err(Error::InvalidArgument(
            "membership index selection is not canonical",
        ));
    }
    for (work, pair) in indexes.windows(2).enumerate() {
        if work & 4095 == 4095 {
            cancellation.check()?;
        }
        if pair[0] >= pair[1] {
            return Err(Error::InvalidArgument(
                "membership index selection is not canonical",
            ));
        }
    }
    output.fill(0);
    if id == 0 || indexes.is_empty() {
        return Ok(());
    }
    let found =
        find_record(store, id_root, id)?.ok_or(Error::Corrupt("membership ID is missing"))?;
    let mut cached = None;
    for (work, (&index, present)) in indexes.iter().zip(output).enumerate() {
        if work & 4095 == 4095 {
            cancellation.check()?;
        }
        let word_index = index / 64;
        if word_index >= found.record.word_count {
            break;
        }
        let word = match cached {
            Some((cached_index, word)) if cached_index == word_index => word,
            _ => {
                let mut value = [0u64; 1];
                read_record_words(store, &found, word_index, &mut value)?;
                cached = Some((word_index, value[0]));
                value[0]
            }
        };
        *present = u8::from(word & (1u64 << (index % 64)) != 0);
    }
    Ok(())
}

pub(super) fn intern<S: RetiringStore, W: Words<S>>(
    store: &mut S,
    state: &mut State,
    words: &W,
) -> Result<Interned> {
    crate::work::membership_intern(1);
    intern_inner(store, state, words)
}

fn intern_inner<S: RetiringStore, W: Words<S>>(
    store: &mut S,
    state: &mut State,
    words: &W,
) -> Result<Interned> {
    let word_count = words.word_count();
    require_word_count(word_count)?;
    let digest = hash_words(store, words)?;
    reverse::ensure(store, state, false)?;
    if state.hash_root == 1 {
        let cache = reverse::cache(store)?;
        if let Some(id) = cache.find(reverse::tag(digest), |id| {
            equal_words(store, state.id_root, id, words)
        })? {
            return Ok(Interned {
                id,
                word_count,
                created: false,
            });
        }
        reverse::ensure(store, state, true)?;
        return insert_new(store, state, words, digest);
    }
    if let Some(id) = find_equal(store, state, words, digest)? {
        return Ok(Interned {
            id,
            word_count,
            created: false,
        });
    }
    insert_new(store, state, words, digest)
}

fn require_word_count(word_count: u32) -> Result<()> {
    if word_count == 0 || word_count > MAX_WORD_COUNT {
        Err(Error::InvalidArgument(
            "membership word count is outside the v4 limit",
        ))
    } else {
        Ok(())
    }
}

fn insert_new<S: RetiringStore, W: Words<S>>(
    store: &mut S,
    state: &mut State,
    words: &W,
    digest: [u8; 32],
) -> Result<Interned> {
    let id = allocate_id(store, state)?;
    let record = encode_record(store, words, id, digest)?;
    mutate_insert::<IdCodec, S>(store, &mut state.id_root, record.as_slice())?;
    if state.hash_root == 1 {
        reverse::cache_mut(store)?.insert(reverse::tag(digest), id)?;
    } else {
        let hash = encode_hash(HashKey {
            digest,
            word_count: words.word_count(),
            id,
        });
        mutate_insert::<HashCodec, S>(store, &mut state.hash_root, &hash)?;
    }
    state.entry_count = state
        .entry_count
        .checked_add(1)
        .ok_or(Error::ArithmeticOverflow("membership entry count"))?;
    Ok(Interned {
        id,
        word_count: words.word_count(),
        created: true,
    })
}

fn find_equal<S: Store, W: Words<S>>(
    store: &S,
    state: &State,
    words: &W,
    digest: [u8; 32],
) -> Result<Option<u32>> {
    if state.hash_root == 0 {
        return Ok(None);
    }
    let mut key = HashKey {
        digest,
        word_count: words.word_count(),
        id: 1,
    };
    loop {
        let Some(found) = fixed_tree::at_or_after::<HashCodec, S>(store, state.hash_root, key)?
        else {
            return Ok(None);
        };
        let candidate = found;
        if candidate.digest != digest || candidate.word_count != words.word_count() {
            return Ok(None);
        }
        if equal_words(store, state.id_root, candidate.id, words)? {
            return Ok(Some(candidate.id));
        }
        let Some(next) = candidate.id.checked_add(1) else {
            return Ok(None);
        };
        key.id = next;
    }
}

fn equal_words<S: Store, W: Words<S>>(
    store: &S,
    id_root: u32,
    id: u32,
    expected: &W,
) -> Result<bool> {
    let Some(found) = find_record(store, id_root, id)? else {
        return Err(Error::Corrupt("membership hash points to a missing ID"));
    };
    let record = found.record;
    if record.word_count != expected.word_count() {
        return Ok(false);
    }
    let mut actual = [0u64; HASH_WORDS];
    let mut wanted = [0u64; HASH_WORDS];
    let mut start = 0u32;
    while start < record.word_count {
        let count = (record.word_count - start).min(HASH_WORDS as u32) as usize;
        read_record_words(store, &found, start, &mut actual[..count])?;
        expected.read_words(store, start, &mut wanted[..count])?;
        if actual[..count] != wanted[..count] {
            return Ok(false);
        }
        start += count as u32;
    }
    Ok(true)
}

fn hash_words<S: Store, W: Words<S>>(store: &S, words: &W) -> Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u64; HASH_WORDS];
    let mut start = 0u32;
    while start < words.word_count() {
        let count = (words.word_count() - start).min(HASH_WORDS as u32) as usize;
        words.read_words(store, start, &mut buffer[..count])?;
        for word in &buffer[..count] {
            hasher.update(word.to_le_bytes());
        }
        start += count as u32;
    }
    Ok(hasher.finalize().into())
}

fn allocate_id<S: RetiringStore>(store: &mut S, state: &mut State) -> Result<u32> {
    used_bitmap::allocate_lowest_id(
        store,
        &mut state.used_root,
        &mut state.id_limit,
        state.entry_count,
        Kind::Membership,
        Error::MembershipIdExhausted,
    )
}

fn mutate_insert<C: crate::fixed_tree::Codec, S: RetiringStore>(
    store: &mut S,
    root: &mut u32,
    record: &[u8],
) -> Result<()> {
    if !fixed_tree::insert_retiring::<C, S>(store, root, record)? {
        return Err(Error::Corrupt("membership dictionary key already exists"));
    }
    Ok(())
}

fn finish_record_removal<S: RetiringStore>(
    store: &mut S,
    state: &mut State,
    record: &Record,
) -> Result<()> {
    if state.hash_root == 1 {
        reverse::cache_mut(store)?.remove(reverse::tag(record.digest), record.id)?;
    } else {
        fixed_tree::delete_retiring::<HashCodec, S>(
            store,
            &mut state.hash_root,
            HashKey {
                digest: record.digest,
                word_count: record.word_count,
                id: record.id,
            },
        )?;
    }
    release_storage(store, record)?;
    clear_used_id(store, state, record.id)?;
    state.entry_count = state
        .entry_count
        .checked_sub(1)
        .ok_or(Error::ArithmeticOverflow("membership entry count"))?;
    state.id_limit = used_bitmap::shrink_membership(store, &mut state.used_root, state.id_limit)?;
    Ok(())
}

fn release_storage<S: RetiringStore>(store: &mut S, record: &Record) -> Result<()> {
    if let Storage::Blob(root) = record.storage {
        blob::release(store, root, record.word_count)
    } else {
        Ok(())
    }
}

fn clear_used_id<S: RetiringStore>(store: &mut S, state: &mut State, id: u32) -> Result<()> {
    let mut retired = RetiredPages::new();
    if !used_bitmap::clear(
        store,
        &mut state.used_root,
        state.id_limit,
        Kind::Membership,
        id,
        &mut retired,
    )? {
        return Err(Error::Corrupt("membership used bit is missing"));
    }
    store.retire_pages(retired.as_slice())
}

pub(crate) fn changed_refcount(current: u64, change: i64) -> Result<u64> {
    if change >= 0 {
        current
            .checked_add(change as u64)
            .ok_or(Error::ArithmeticOverflow("membership refcount"))
    } else {
        current
            .checked_sub(change.unsigned_abs())
            .ok_or(Error::ArithmeticOverflow("membership refcount"))
    }
}

#[cfg(test)]
#[path = "membership_dictionary_tests.rs"]
mod tests;
