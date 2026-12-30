//! Evidence for one close, covering only the final changed data pages.
use crate::{
    bootstrap::Bootstrap,
    contract::{u32_le, MetaV4, META_CRC_OFFSET, PAGE_SIZE},
    error::{Error, Result},
    mapping::{ByteSource, Mapping, PageMut, PageView},
    page_checksum, page_header,
};
use sha2::{Digest, Sha256};

pub(crate) const MARK: &[u8; 8] = b"IP4CLOSE";
pub(crate) const HEAD: usize = 264;
pub(crate) const COUNT: usize = 268;
pub(crate) const HASH: usize = 272;
const BAD: Error = Error::Corrupt("incomplete changed-page publication");

pub(crate) fn marked<S: ByteSource>(page: S) -> bool {
    page.equals(256, MARK)
}

pub(crate) fn include(hash: &mut Sha256, number: u32, page: PageView<'_>) {
    hash.update(number.to_le_bytes());
    for start in (0..PAGE_SIZE).step_by(128) {
        hash.update(page.array::<128>(start).expect("fixed page block"));
    }
}

pub(crate) fn next(page: PageView<'_>) -> u32 {
    let [a, b, c] = page.array(5).expect("fixed link");
    u32::from_le_bytes([a, b, c, page.byte(19).expect("fixed link")])
}

fn finish(mut hash: Sha256, page: PageView<'_>) -> [u8; 32] {
    hash.update(page.array::<252>(0).expect("fixed header"));
    hash.update(page.array::<16>(256).expect("fixed extension"));
    if let Some(end) = crate::owner_counts::end(page) {
        for at in (crate::owner_counts::START..end).step_by(4) {
            hash.update(page.array::<4>(at).expect("bounded owner counts"));
        }
    }
    hash.finalize().into()
}

#[derive(Debug, Default)]
pub(crate) struct Proof {
    pub(crate) counts: crate::owner_counts::Counts,
    head: u32,
    count: u32,
    hash: Sha256,
}

impl Proof {
    pub(crate) fn seal(
        &mut self,
        map: &mut Mapping,
        limit: u64,
        number: u32,
        next: u32,
    ) -> Result<()> {
        let mut page = map.page_mut(number, limit)?;
        if !page_header::common_valid(page.view()) || page_header::level(page.view()) > 255 {
            return Err(BAD);
        }
        let link = next.to_le_bytes();
        page.write(0, page_header::LINKED)?;
        page.write(5, &link[..3])?;
        page.set_byte(19, link[3])?;
        page_checksum::seal_mapped(&mut page)?;
        if self.head == 0 {
            self.head = number;
        }
        self.count = self.count.checked_add(1).ok_or(BAD)?;
        include(&mut self.hash, number, page.view());
        Ok(())
    }

    pub(crate) fn encode(&self, meta: MetaV4, mut page: PageMut<'_>) -> Result<()> {
        meta.encode_close_fields(&mut page)?;
        page.put_u32(HEAD, self.head)?;
        page.put_u32(COUNT, self.count)?;
        self.counts.write(&mut page)?;
        let digest = finish(self.hash.clone(), page.view());
        page.write(HASH, &digest)?;
        let crc =
            crate::crc32c::crc32c_page_mut_with_zeroed(&page, META_CRC_OFFSET, 4).ok_or(BAD)?;
        page.put_u32(META_CRC_OFFSET, crc)
    }
}

pub(crate) fn verify(map: &Mapping, selected: &Bootstrap) -> Result<()> {
    verify_slot(map, selected.selected_meta_page, &mut || Ok(()))
}

pub(crate) fn verify_slot(
    map: &Mapping,
    slot: u8,
    checkpoint: &mut impl FnMut() -> Result<()>,
) -> Result<()> {
    let h = map.page(u32::from(slot), 2)?;
    if !marked(h) {
        return Ok(());
    }
    if !crate::owner_counts::valid(h) {
        return Err(BAD);
    }
    let meta = MetaV4::decode_unchecked(h).ok_or(BAD)?;
    let count = u32_le(h, COUNT);
    let mut number = u32_le(h, HEAD);
    if meta.page_count < 2
        || meta.page_count > map.len() / PAGE_SIZE as u64
        || u64::from(count) > meta.page_count - 2
    {
        return Err(BAD);
    }
    let mut hash = Sha256::new();
    for _ in 0..count {
        checkpoint()?;
        if number < 2
            || u64::from(number) >= meta.page_count
            || crate::worker::source_page_unreadable(number)
        {
            return Err(BAD);
        }
        let page = map.page(number, meta.page_count)?;
        if !page.equals(0, page_header::LINKED)
            || !page_header::owned_by(page, meta.txn_id)
            || !page_checksum::valid(page)
        {
            return Err(BAD);
        }
        include(&mut hash, number, page);
        number = next(page);
    }
    if number != 0 || !h.equals(HASH, &finish(hash, h)) {
        return Err(BAD);
    }
    Ok(())
}

pub(crate) fn verify_file(
    file: &std::fs::File,
    headers: &Mapping,
    selected: &Bootstrap,
) -> Result<()> {
    if !marked(headers.page(u32::from(selected.selected_meta_page), 2)?) {
        return Ok(());
    }
    let map = Mapping::read_only_view(file, selected.committed_bytes)?;
    verify(&map, selected)
}

pub(crate) fn verify_source(
    file: &std::fs::File,
    slot: u8,
    checkpoint: &mut impl FnMut() -> Result<()>,
) -> Result<()> {
    let end = (u64::from(slot) + 1) * PAGE_SIZE as u64;
    let headers = Mapping::read_only_view(file, end)?;
    let len = crate::worker::probe_source(&headers, || {
        let h = headers.page(u32::from(slot), 2)?;
        if !marked(h) {
            return Ok(None);
        }
        let count = MetaV4::decode_unchecked(h).ok_or(BAD)?.page_count;
        Ok(Some(count.checked_mul(PAGE_SIZE as u64).ok_or(BAD)?))
    })?;
    let Some(len) = len else { return Ok(()) };
    if len < end || len > file.metadata()?.len() {
        return Err(BAD);
    }
    let map = Mapping::read_only_view(file, len)?;
    crate::worker::probe_source(&map, || verify_slot(&map, slot, checkpoint))
}

pub(crate) fn verify_live(
    file: &std::fs::File,
    identity: crate::live_namespace::Identity,
    sidecar: &crate::live_sidecar::Sidecar,
    slot: u8,
    cancel: &crate::CancellationToken,
) -> Result<()> {
    let headers = Mapping::read_only_view(file, (2 * PAGE_SIZE) as u64)?;
    let confirmed = crate::worker::probe_source(&headers, || {
        let h = headers.page(u32::from(slot), 2)?;
        if !marked(h) {
            return Ok(true);
        }
        sidecar.confirmed(identity, h)
    })?;
    if !confirmed {
        verify_source(file, slot, &mut || cancel.check())?;
    }
    Ok(())
}
