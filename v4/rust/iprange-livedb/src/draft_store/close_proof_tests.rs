//! Exercise the live close codec on private images.
use super::*;
use crate::close_proof::{include, next, COUNT, HASH, HEAD};
use crate::contract::{meta_checksum_valid, META_CRC_OFFSET};
use crate::{page_checksum, page_header};
use sha2::{Digest, Sha256};

fn record(store: &mut DraftStore<'_>, slot: u32) {
    store.prepare_close(&mut || Ok(())).unwrap();
    let meta = store.draft.meta;
    store
        .draft
        .proof
        .encode(meta, store.mapping.page_mut(slot, meta.page_count).unwrap())
        .unwrap();
}

fn proved(map: &Mapping, slot: u32) -> bool {
    let h = map.page(slot, 2).unwrap();
    meta_checksum_valid(h)
        && crate::close_proof::marked(h)
        && crate::contract::meta_reserved_zero(h)
        && crate::close_proof::verify_slot(map, slot as u8, &mut || Ok(())).is_ok()
}

fn image(nonce: u8, value: u32) -> TestFile {
    let mut f = TestFile::new();
    let base = empty_direct_meta(1);
    publish(&mut f.mapping, base, 0);
    publish(&mut f.mapping, base, 1);
    let mut draft = Draft::new(base, [nonce; 16]).unwrap();
    let budget = PageBudget {
        max_heap_bytes: 0,
        max_private_pages: 64,
        max_growth_pages: 64,
    };
    let mut store = DraftStore::new(&mut f.mapping, base.page_count, budget, &mut draft);
    for n in 0..1024 {
        store
            .assign_v4(Ipv4Key(2 * n), Ipv4Key(2 * n), value)
            .unwrap();
    }
    record(&mut store, 0);
    let limit = draft.meta.page_count;
    f.mapping
        .shrink_or_retain(limit * PAGE_SIZE as u64)
        .unwrap();
    let changed: Vec<_> = (2..limit as u32)
        .filter(|&n| page_header::owned_by(f.mapping.page(n, limit).unwrap(), 2))
        .collect();
    assert!(changed.len() > 2);
    let header = f.mapping.page(0, 2).unwrap();
    let mut n = u32_le(header, HEAD);
    let mut recorded = Vec::new();
    for _ in 0..u32_le(header, COUNT) {
        recorded.push(n);
        n = next(f.mapping.page(n, limit).unwrap());
    }
    assert_eq!(n, 0);
    recorded.sort_unstable();
    assert_eq!(recorded, changed);
    f.mapping.sync_file().unwrap();
    assert!(proved(&f.mapping, 0));
    f
}

#[test]
fn rejects_stale_same_transaction_pages_and_torn_writes() {
    let prior = image(3, 111);
    let fresh = image(4, 222);
    let mut mixed = image(4, 222);
    let pages = fresh.mapping.len() / PAGE_SIZE as u64;
    let mut substituted = 0;
    for n in 2..pages as u32 {
        let old = prior.mapping.page(n, pages).unwrap();
        let expected = fresh.mapping.page(n, pages).unwrap();
        if !page_header::owned_by(expected, 2) {
            continue;
        }
        if u32_le(old, 28) != u32_le(expected, 28) {
            assert!(page_checksum::valid(old));
            mixed
                .mapping
                .page_mut(n, pages)
                .unwrap()
                .write_source(0, old)
                .unwrap();
            assert!(!proved(&mixed.mapping, 0));
            substituted += 1;
        }
        mixed
            .mapping
            .page_mut(n, pages)
            .unwrap()
            .write_source(0, expected)
            .unwrap();
        assert!(proved(&mixed.mapping, 0));
        for offset in (0..PAGE_SIZE).step_by(512) {
            let v = expected.byte(offset).unwrap();
            mixed
                .mapping
                .page_mut(n, pages)
                .unwrap()
                .set_byte(offset, v ^ 1)
                .unwrap();
            assert!(!proved(&mixed.mapping, 0));
            mixed
                .mapping
                .page_mut(n, pages)
                .unwrap()
                .set_byte(offset, v)
                .unwrap();
        }
    }
    assert!(substituted > 1);
    mixed
        .mapping
        .shrink_or_retain((pages - 1) * PAGE_SIZE as u64)
        .unwrap();
    assert!(!proved(&mixed.mapping, 0));
}

#[test]
fn cross_language_close_record() {
    let Some(child) = std::env::var_os("IPRANGE_CLOSE_PROOF_GO_TEST") else {
        return;
    };
    let mut f = image(4, 222);
    // Transfer exclusive ownership of the mapping to the Go test.
    f.mapping.unmap();
    let result = std::process::Command::new(child)
        .arg("-test.run=^TestCloseProofInterop$")
        .arg("-test.timeout=10s")
        .env("IPRANGE_CLOSE_PROOF_PATH", &f.path)
        .status()
        .unwrap();
    assert!(result.success());
    let file = std::fs::File::open(&f.path).unwrap();
    let len = file.metadata().unwrap().len();
    let map = Mapping::read_only(file, len).unwrap();
    assert_eq!(map.page(0, 2).unwrap().byte(56), Some(5));
    assert!(proved(&map, 0));
}

#[test]
fn rejects_mismatched_metadata_even_with_valid_header_crc() {
    let mut f = image(4, 222);
    for offset in [32, 48, 56, 72, HEAD, COUNT, HASH, 304] {
        let saved = f.mapping.page(0, 2).unwrap().byte(offset).unwrap();
        for value in [saved ^ 1, saved] {
            let mut h = f.mapping.page_mut(0, 2).unwrap();
            h.set_byte(offset, value).unwrap();
            let crc =
                crate::crc32c::crc32c_source_with_zeroed(h.view(), META_CRC_OFFSET, 4).unwrap();
            h.put_u32(META_CRC_OFFSET, crc).unwrap();
            assert!(meta_checksum_valid(h.view()));
            assert_eq!(proved(&f.mapping, 0), value == saved, "offset {offset}");
        }
    }
}

#[test]
fn rejects_cyclic_chain_even_with_valid_page_crc() {
    let mut f = image(4, 222);
    let h = f.mapping.page(0, 2).unwrap();
    let first = u32_le(h, HEAD);
    let limit = MetaV4::decode_unchecked(h).unwrap().page_count;
    let count = u32_le(h, COUNT);
    let mut p = f.mapping.page_mut(first, limit).unwrap();
    let link = first.to_le_bytes();
    p.write(5, &link[..3]).unwrap();
    p.set_byte(19, link[3]).unwrap();
    page_checksum::seal_mapped(&mut p).unwrap();
    assert!(page_checksum::valid(p.view()));
    // Even the digest must match to isolate the end-of-chain check.
    let mut hash = Sha256::new();
    for _ in 0..count {
        include(&mut hash, first, p.view());
    }
    let mut h = f.mapping.page_mut(0, 2).unwrap();
    hash.update(h.view().array::<252>(0).unwrap());
    hash.update(h.view().array::<16>(256).unwrap());
    h.write(HASH, &hash.finalize()).unwrap();
    let crc = crate::crc32c::crc32c_source_with_zeroed(h.view(), META_CRC_OFFSET, 4).unwrap();
    h.put_u32(META_CRC_OFFSET, crc).unwrap();
    assert!(!proved(&f.mapping, 0));
}

#[test]
fn link_uses_four_bytes_and_skips_level() {
    let mut f = TestFile::new();
    let mut p = f.mapping.page_mut(0, 2).unwrap();
    p.write(5, &[1, 2, 3]).unwrap();
    p.write(18, &[31, 4]).unwrap();
    assert_eq!(next(p.view()), 0x04030201);
}
