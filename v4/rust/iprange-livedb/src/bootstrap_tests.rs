//! Bootstrap classification and selection tests.

use super::*;
use crate::contract::{ValueTag, META_CRC_OFFSET};
use crate::crc32c;
use std::{vec, vec::Vec};

pub(crate) fn empty_direct_meta(txn_id: u64) -> MetaV4 {
    MetaV4 {
        address_family: AddressFamily::Ipv4,
        value_kind: ValueKind::Direct,
        structure_kind_code: crate::contract::StructureKind::None as u8,
        value_tag: ValueTag::new(b"").unwrap(),
        database_id: [1; 16],
        txn_id,
        commit_nonce: [2; 16],
        page_count: 2,
        range_record_count: 0,
        active_feed_count: 0,
        feed_index_limit: 0,
        membership_entry_count: 0,
        membership_id_limit: 0,
        metadata_uncompressed_len: 0,
        metadata_compressed_len: 0,
        retired_extent_count: 0,
        range_root: 0,
        catalog_name_root: 0,
        catalog_index_root: 0,
        feed_used_root: 0,
        membership_id_root: 0,
        membership_hash_root: 0,
        membership_used_root: 0,
        metadata_root: 0,
        free_bitmap_root: 0,
        retirement_root: 0,
        allocator_reserve: [0; 4],
        structure_entry_count: 0,
        structure_id_limit: 0,
        structure_id_root: 0,
        structure_hash_root: 0,
        structure_used_root: 0,
    }
}

fn image(meta0: MetaV4, meta1: MetaV4) -> Vec<u8> {
    let mut bytes = vec![0u8; 2 * PAGE_SIZE];
    let (page0, page1) = bytes.split_at_mut(PAGE_SIZE);
    meta0.encode_into(page0.try_into().unwrap());
    meta1.encode_into(page1.try_into().unwrap());
    bytes
}

fn rewrite_crc(page: &mut [u8]) {
    page[META_CRC_OFFSET..META_CRC_OFFSET + 4].fill(0);
    let checksum = crc32c::crc32c_with_zeroed(page, META_CRC_OFFSET, 4).unwrap();
    page[META_CRC_OFFSET..META_CRC_OFFSET + 4].copy_from_slice(&checksum.to_le_bytes());
}

fn assert_identity_problem(offset: usize, value: u8, expected: MetaProblem) {
    let mut bytes = image(empty_direct_meta(1), empty_direct_meta(1));
    for base in [0, PAGE_SIZE] {
        bytes[base + offset] = value;
        rewrite_crc(&mut bytes[base..base + PAGE_SIZE]);
    }
    assert_eq!(
        open(&bytes, OpenMode::ImmutableReader),
        Err(BootstrapError::NoBootstrapMeta {
            meta0: expected,
            meta1: expected,
        })
    );
}

#[test]
fn identical_creation_metas_are_proven_current() {
    let bytes = image(empty_direct_meta(1), empty_direct_meta(1));
    let opened = open(&bytes, OpenMode::Writer).unwrap();
    assert_eq!(opened.selection, MetaSelection::ProvenCurrent);
    assert_eq!(opened.selected_meta_page, 1);
    assert_eq!(opened.committed_bytes, 8192);
}

#[test]
fn retained_meta_page_bootstrap_matches_slice_bootstrap() {
    let mut bytes = image(empty_direct_meta(1), empty_direct_meta(1));
    bytes.resize(3 * PAGE_SIZE, 0);
    let page0: &[u8; PAGE_SIZE] = bytes[..PAGE_SIZE].try_into().unwrap();
    let page1: &[u8; PAGE_SIZE] = bytes[PAGE_SIZE..2 * PAGE_SIZE].try_into().unwrap();
    assert_eq!(
        open_meta_pages(page0, page1, bytes.len() as u64, OpenMode::LiveReader),
        open(&bytes, OpenMode::LiveReader)
    );
    assert_eq!(
        open_meta_pages(page0, page1, 8191, OpenMode::LiveReader),
        Err(BootstrapError::FileTooShort)
    );
    assert_eq!(
        open_meta_pages(page0, page1, 8193, OpenMode::LiveReader),
        Err(BootstrapError::FileUnaligned)
    );
}

#[test]
fn adjacent_transaction_uses_parity() {
    let mut old = empty_direct_meta(1);
    let mut new = old;
    new.txn_id = 2;
    new.commit_nonce = [3; 16];
    let bytes = image(new, old);
    let opened = open(&bytes, OpenMode::Writer).unwrap();
    assert_eq!(opened.meta.txn_id, 2);
    assert_eq!(opened.selected_meta_page, 0);

    old.txn_id = 2;
    old.commit_nonce = [4; 16];
    let swapped = image(empty_direct_meta(1), old);
    assert_eq!(
        open(&swapped, OpenMode::Writer),
        Err(BootstrapError::PhysicalParity)
    );
}

#[test]
fn commit_resolution_uses_both_exact_meta_identities() {
    let mut old = empty_direct_meta(1);
    let mut current = old;
    old.page_count = 5;
    current.txn_id = 2;
    current.commit_nonce = [3; 16];
    let bytes = image(current, old);
    let page0: &[u8; PAGE_SIZE] = (&bytes[..PAGE_SIZE]).try_into().unwrap();
    let page1: &[u8; PAGE_SIZE] = (&bytes[PAGE_SIZE..]).try_into().unwrap();

    assert_eq!(
        resolve_commit_attempt(
            page0,
            page1,
            bytes.len() as u64,
            old.database_id,
            2,
            [3; 16],
        ),
        Ok(CommitAttemptResolution::Committed)
    );
    assert_eq!(
        resolve_commit_attempt(
            page0,
            page1,
            bytes.len() as u64,
            old.database_id,
            2,
            [9; 16],
        ),
        Ok(CommitAttemptResolution::NotCommitted)
    );
    assert_eq!(
        resolve_commit_attempt(
            page0,
            page1,
            bytes.len() as u64,
            old.database_id,
            3,
            [9; 16],
        ),
        Ok(CommitAttemptResolution::NotCommitted)
    );
    let mut later = current;
    later.txn_id = 3;
    later.commit_nonce = [4; 16];
    let advanced = image(current, later);
    let advanced0: &[u8; PAGE_SIZE] = (&advanced[..PAGE_SIZE]).try_into().unwrap();
    let advanced1: &[u8; PAGE_SIZE] = (&advanced[PAGE_SIZE..]).try_into().unwrap();
    assert_eq!(
        resolve_commit_attempt(
            advanced0,
            advanced1,
            advanced.len() as u64,
            old.database_id,
            1,
            [9; 16],
        ),
        Ok(CommitAttemptResolution::SupersededUnknown)
    );
}

#[test]
fn pair_gap_and_equal_disagreement_fail_closed() {
    let old = empty_direct_meta(1);
    let mut gap = old;
    gap.txn_id = 3;
    gap.commit_nonce = [3; 16];
    let bytes = image(old, gap);
    assert_eq!(
        open(&bytes, OpenMode::ImmutableReader),
        Err(BootstrapError::TransactionGap)
    );

    let mut disagree = old;
    disagree.commit_nonce = [4; 16];
    let bytes = image(old, disagree);
    assert_eq!(
        open(&bytes, OpenMode::ImmutableReader),
        Err(BootstrapError::EqualTransactionDisagreement)
    );
}

#[test]
fn sole_meta_is_factual_but_not_mutable_authority() {
    let mut bytes = image(empty_direct_meta(1), empty_direct_meta(1));
    bytes[META_CRC_OFFSET] ^= 1;
    assert_eq!(
        open(&bytes, OpenMode::ImmutableReader).unwrap().selection,
        MetaSelection::SoleMeta1
    );
    assert_eq!(
        open(&bytes, OpenMode::Writer),
        Err(BootstrapError::CurrentGenerationUnprovable)
    );
}

#[test]
fn identity_mismatch_wins_over_dynamic_invalidity() {
    let left = empty_direct_meta(1);
    let mut right = left;
    right.database_id = [9; 16];
    right.commit_nonce = [0; 16];
    let bytes = image(left, right);
    assert_eq!(
        open(&bytes, OpenMode::ImmutableReader),
        Err(BootstrapError::StaticIdentityMismatch)
    );
}

#[test]
fn unaligned_and_immutable_tail_are_rejected() {
    let mut bytes = image(empty_direct_meta(1), empty_direct_meta(1));
    bytes.push(0);
    assert_eq!(
        open(&bytes, OpenMode::ImmutableReader),
        Err(BootstrapError::FileUnaligned)
    );

    let mut aligned_tail = image(empty_direct_meta(1), empty_direct_meta(1));
    aligned_tail.resize(3 * PAGE_SIZE, 0);
    assert_eq!(
        open(&aligned_tail, OpenMode::ImmutableReader),
        Err(BootstrapError::ImmutableLengthMismatch)
    );
    assert_eq!(
        open(&aligned_tail, OpenMode::LiveReader)
            .unwrap()
            .committed_bytes,
        2 * PAGE_SIZE as u64
    );
}

#[test]
fn impossible_counts_and_lengths_are_not_bootstrap_valid() {
    let mut bad = empty_direct_meta(1);
    bad.range_record_count = 1;
    let bytes = image(bad, bad);
    assert!(matches!(
        open(&bytes, OpenMode::ImmutableReader),
        Err(BootstrapError::NoBootstrapMeta {
            meta0: MetaProblem::CountInvariant,
            meta1: MetaProblem::CountInvariant
        })
    ));

    let mut bad_metadata = empty_direct_meta(1);
    bad_metadata.page_count = 3;
    bad_metadata.metadata_root = 2;
    bad_metadata.metadata_compressed_len = 4049;
    let mut bytes = image(bad_metadata, bad_metadata);
    bytes.resize(3 * PAGE_SIZE, 0);
    assert!(matches!(
        open(&bytes, OpenMode::ImmutableReader),
        Err(BootstrapError::NoBootstrapMeta {
            meta0: MetaProblem::MetadataInvariant,
            meta1: MetaProblem::MetadataInvariant
        })
    ));
}

#[test]
fn canonical_empty_membership_meta_is_valid() {
    let mut membership = empty_direct_meta(1);
    membership.value_kind = ValueKind::Membership;
    membership.membership_id_limit = 1;
    let bytes = image(membership, membership);
    assert_eq!(
        open(&bytes, OpenMode::Writer).unwrap().selection,
        MetaSelection::ProvenCurrent
    );
}

#[test]
fn identity_field_matrix_fails_closed() {
    assert_identity_problem(0, b'X', MetaProblem::Magic);
    assert_identity_problem(8, 1, MetaProblem::FixedValue);
    assert_identity_problem(10, 11, MetaProblem::FixedValue);
    assert_identity_problem(11, 5, MetaProblem::FixedValue);
    assert_identity_problem(12, 4, MetaProblem::FixedValue);
    assert_identity_problem(13, 1, MetaProblem::KindInvariant);
    assert_identity_problem(14, 1, MetaProblem::Reserved);
    assert_identity_problem(200, 1, MetaProblem::KindInvariant);
    assert_identity_problem(228, 1, MetaProblem::Reserved);
    assert_identity_problem(256, 1, MetaProblem::Reserved);

    let mut malformed_tag = image(empty_direct_meta(1), empty_direct_meta(1));
    for base in [0, PAGE_SIZE] {
        malformed_tag[base + 16] = b'a';
        malformed_tag[base + 17] = 0;
        malformed_tag[base + 18] = b'x';
        rewrite_crc(&mut malformed_tag[base..base + PAGE_SIZE]);
    }
    assert_eq!(
        open(&malformed_tag, OpenMode::ImmutableReader),
        Err(BootstrapError::NoBootstrapMeta {
            meta0: MetaProblem::Tag,
            meta1: MetaProblem::Tag,
        })
    );

    let mut zero_database_id = empty_direct_meta(1);
    zero_database_id.database_id = [0; 16];
    assert!(matches!(
        open(
            &image(zero_database_id, zero_database_id),
            OpenMode::ImmutableReader
        ),
        Err(BootstrapError::NoBootstrapMeta {
            meta0: MetaProblem::DatabaseId,
            meta1: MetaProblem::DatabaseId,
        })
    ));

    let mut bad_crc = image(empty_direct_meta(1), empty_direct_meta(1));
    bad_crc[META_CRC_OFFSET] ^= 1;
    bad_crc[PAGE_SIZE + META_CRC_OFFSET] ^= 1;
    assert!(matches!(
        open(&bad_crc, OpenMode::ImmutableReader),
        Err(BootstrapError::NoBootstrapMeta {
            meta0: MetaProblem::Checksum,
            meta1: MetaProblem::Checksum,
        })
    ));
}

#[test]
fn dynamic_bootstrap_field_matrix_fails_closed() {
    let cases = [
        {
            let mut meta = empty_direct_meta(1);
            meta.txn_id = 0;
            (meta, MetaProblem::Transaction)
        },
        {
            let mut meta = empty_direct_meta(1);
            meta.commit_nonce = [0; 16];
            (meta, MetaProblem::CommitNonce)
        },
        {
            let mut meta = empty_direct_meta(1);
            meta.page_count = 1;
            (meta, MetaProblem::PageCount)
        },
        {
            let mut meta = empty_direct_meta(1);
            meta.range_root = 1;
            (meta, MetaProblem::RootBounds)
        },
        {
            let mut meta = empty_direct_meta(1);
            meta.active_feed_count = 1;
            (meta, MetaProblem::KindInvariant)
        },
        {
            let mut meta = empty_direct_meta(1);
            meta.retired_extent_count = 1;
            (meta, MetaProblem::RetirementInvariant)
        },
        {
            let mut meta = empty_direct_meta(1);
            meta.allocator_reserve[0] = 1;
            (meta, MetaProblem::AllocatorReserve)
        },
    ];
    for (meta, expected) in cases {
        assert_eq!(
            open(&image(meta, meta), OpenMode::ImmutableReader),
            Err(BootstrapError::NoBootstrapMeta {
                meta0: expected,
                meta1: expected,
            })
        );
    }

    let mut truncated = empty_direct_meta(1);
    truncated.page_count = 3;
    assert_eq!(
        open(&image(truncated, truncated), OpenMode::ImmutableReader),
        Err(BootstrapError::NoBootstrapMeta {
            meta0: MetaProblem::PhysicalLength,
            meta1: MetaProblem::PhysicalLength,
        })
    );
}

#[test]
fn recovery_meta_ignores_physical_availability_but_not_declared_structure() {
    let mut truncated = empty_direct_meta(1);
    truncated.page_count = 3;
    let mut page = [0; PAGE_SIZE];
    truncated.encode_into(&mut page);

    let state = classify_recovery_meta(&page);
    assert_eq!(state.order.unwrap(), truncated);
    assert_eq!(state.recovery.unwrap(), truncated);

    truncated.range_root = 3;
    truncated.range_record_count = 1;
    truncated.encode_into(&mut page);
    let state = classify_recovery_meta(&page);
    assert_eq!(state.order.unwrap(), truncated);
    assert_eq!(state.recovery, Err(MetaProblem::RootBounds));
}

#[test]
fn generation_order_readability_is_narrower_than_recovery_readability() {
    let mut inconsistent = empty_direct_meta(1);
    inconsistent.range_record_count = 1;
    let mut page = [0; PAGE_SIZE];
    inconsistent.encode_into(&mut page);

    let state = classify_recovery_meta(&page);
    assert_eq!(state.order.unwrap(), inconsistent);
    assert_eq!(state.recovery, Err(MetaProblem::CountInvariant));
}

#[test]
fn allocator_reserve_is_bounded_unique_and_not_a_root() {
    let mut valid = empty_direct_meta(1);
    valid.page_count = 3;
    valid.allocator_reserve[0] = 2;
    let mut bytes = image(valid, valid);
    bytes.resize(3 * PAGE_SIZE, 0);
    assert!(open(&bytes, OpenMode::ImmutableReader).is_ok());

    let mut duplicate = valid;
    duplicate.allocator_reserve[1] = 2;
    let mut bytes = image(duplicate, duplicate);
    bytes.resize(3 * PAGE_SIZE, 0);
    assert!(matches!(
        open(&bytes, OpenMode::ImmutableReader),
        Err(BootstrapError::NoBootstrapMeta {
            meta0: MetaProblem::AllocatorReserve,
            meta1: MetaProblem::AllocatorReserve,
        })
    ));

    let mut root_alias = valid;
    root_alias.range_root = 2;
    root_alias.range_record_count = 1;
    let mut bytes = image(root_alias, root_alias);
    bytes.resize(3 * PAGE_SIZE, 0);
    assert!(matches!(
        open(&bytes, OpenMode::ImmutableReader),
        Err(BootstrapError::NoBootstrapMeta {
            meta0: MetaProblem::AllocatorReserve,
            meta1: MetaProblem::AllocatorReserve,
        })
    ));
}

#[test]
fn metadata_bootstrap_enforces_zlib_worst_case_bound() {
    let mut meta = empty_direct_meta(1);
    meta.page_count = 3;
    meta.metadata_root = 2;
    meta.metadata_uncompressed_len = 0;
    meta.metadata_compressed_len = 12;
    let mut bytes = image(meta, meta);
    bytes.resize(3 * PAGE_SIZE, 0);
    assert_eq!(
        open(&bytes, OpenMode::ImmutableReader),
        Err(BootstrapError::NoBootstrapMeta {
            meta0: MetaProblem::MetadataInvariant,
            meta1: MetaProblem::MetadataInvariant,
        })
    );

    meta.metadata_compressed_len = 11;
    let mut boundary = image(meta, meta);
    boundary.resize(3 * PAGE_SIZE, 0);
    assert!(open(&boundary, OpenMode::ImmutableReader).is_ok());
}

#[test]
fn live_shrink_requires_a_proven_successor() {
    let mut old = empty_direct_meta(2);
    old.page_count = 5;
    let new = empty_direct_meta(3);
    let bytes = image(old, new);
    assert_eq!(open(&bytes, OpenMode::Writer).unwrap().meta.txn_id, 3);
    assert!(open(&image(new, old), OpenMode::Writer).is_err());
    assert!(open(&image(old, empty_direct_meta(1)), OpenMode::Writer).is_err());
    old.range_root = 5;
    assert!(open(&image(old, new), OpenMode::Writer).is_err());
}
