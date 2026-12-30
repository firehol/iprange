//! Main-file mapping and committed-generation selection.

use std::fs::File;

use crate::bootstrap::OpenMode;
use crate::database_file;
use crate::draft_store::PageBudget;
use crate::error::Result;

use super::{WriterCore, WriterInfo};

impl WriterCore {
    pub(crate) fn database_id(file: &File) -> Result<[u8; 16]> {
        database_file::database_id_from_file_faultable(file)
    }

    pub(crate) fn map_writer(
        file: File,
        max_heap_bytes: u64,
        max_private_pages: u64,
        max_growth_pages: u64,
    ) -> Result<Self> {
        let (mapping, base) = database_file::map_writer(file)?;
        let budget = PageBudget {
            max_heap_bytes,
            max_private_pages,
            max_growth_pages,
        };
        Ok(Self::new(mapping, base, budget))
    }

    pub(crate) fn select_committed(&mut self) -> Result<WriterInfo> {
        let physical_bytes = self.mapping.file().metadata()?.len();
        self.base =
            database_file::bootstrap_mapping(&self.mapping, physical_bytes, OpenMode::Writer)?;
        Ok(self.base_info())
    }

    pub(crate) fn selected_header(&self) -> Result<crate::mapping::PageView<'_>> {
        self.mapping
            .page(u32::from(self.base.selected_meta_page), 2)
    }

    pub(crate) fn trim_committed_tail(
        &mut self,
        confirmed: bool,
        cancel: &crate::CancellationToken,
    ) -> Result<()> {
        let excess = self.base.physical_bytes != self.base.committed_bytes;
        // A crash can leave a visible but unsynced header. Its predecessor
        // may still need the retired pages, even if both lengths match.
        let revised = crate::close_proof::marked(self.selected_header()?);
        if !confirmed && revised {
            if self.mapping.len() != self.base.committed_bytes {
                self.mapping.remap(self.base.committed_bytes)?;
            }
            crate::close_proof::verify_slot(
                &self.mapping,
                self.base.selected_meta_page,
                &mut || cancel.check(),
            )?;
        }
        if !confirmed && (revised || excess || self.base.meta.retirement_root != 0) {
            self.mapping.sync_file()?;
        }
        if excess {
            self.base.physical_bytes = self.mapping.shrink_or_retain(self.base.committed_bytes)?;
            self.mapping.sync_file()?;
        } else if self.mapping.len() != self.base.committed_bytes {
            // The previous writer may have published while we waited for the gate.
            self.mapping.remap(self.base.committed_bytes)?;
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
#[test]
fn writer_claim_follows_growth_and_shrink_while_waiting() {
    use crate::bootstrap::tests::empty_direct_meta;
    use crate::contract::PAGE_SIZE;
    use crate::mapping::Mapping;
    use std::fs::OpenOptions;

    let id = u128::from_le_bytes(crate::random::nonzero_128().unwrap());
    let path = std::env::temp_dir().join(format!("iprange-v4-selection-{id:032x}"));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(path).unwrap();
    let mut previous = Mapping::read_write(file, 0).unwrap();
    let mut publish = |txn, pages, slot| {
        previous.resize(pages * PAGE_SIZE as u64).unwrap();
        let mut meta = empty_direct_meta(txn);
        meta.page_count = pages;
        meta.encode_mapped(previous.page_mut(slot, pages).unwrap())
            .unwrap();
        previous.file().try_clone().unwrap()
    };
    publish(1, 2, 0);
    let mut core = WriterCore::map_writer(publish(1, 2, 1), 0, 100, 100).unwrap();
    for (txn, pages, slot) in [(2, 5, 0), (3, 2, 1)] {
        publish(txn, pages, slot);
        core.select_committed().unwrap();
        core.trim_committed_tail(false, &crate::CancellationToken::new())
            .unwrap();
        assert_eq!(core.mapping.len(), pages * PAGE_SIZE as u64);
    }
}
