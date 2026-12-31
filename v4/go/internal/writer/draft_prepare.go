// Draft prepare and reclamation (Rust draft_store.rs
// prepare_with_checkpoint / select_reclamation / apply_reclamation /
// reclaim_extent). Prepare is the physical staging before publication:
// finish the buffered structure and membership refcount deltas, release
// private pages back to the allocator machinery, finish the free bitmap
// shape, then seal every dirty data page. Direct drafts carry no deltas
// and pass the empty-delta gates trivially.

package writer

import (
	"github.com/firehol/iprange/v4/go/internal/bitmap"
	"github.com/firehol/iprange/v4/go/internal/retire"
	"github.com/firehol/iprange/v4/go/internal/work"
)

// noopCheck is the nil-checkpoint stand-in for prepare stages that
// always run their internal checkpoint: the commit path passes the
// cancellation check, while internal callers may pass none.
func noopCheck() error { return nil }

// PrepareWithCheckpoint stages the draft for publication (Rust
// DraftStore::prepare_with_checkpoint). The workflow-input-open gate of
// the Rust sequence is structurally closed: editor workflow states arrive
// with their public workflows, and every current Draft is past input.
// A draft with no changes publishes nothing (Rust early return).
func (s *DraftStore) PrepareWithCheckpoint(checkpoint func() error) error {
	if !s.draft.changed {
		return nil
	}
	if checkpoint != nil {
		if err := checkpoint(); err != nil {
			return err
		}
	}
	// finish_structure_deltas: flush and drain the buffered structure
	// refcount deltas of structured drafts (Rust
	// prepare_with_checkpoint threads the caller checkpoint through the
	// drain); direct and membership drafts carry no structure deltas and
	// the empty-delta gate passes trivially.
	structureCheck := noopCheck
	if checkpoint != nil {
		structureCheck = checkpoint
	}
	if err := s.finishStructureDeltasWithCheckpoint(structureCheck); err != nil {
		return err
	}
	// The Rust sequence checkpoints between the structure and membership
	// drains (draft_store.rs:317) so a token firing between the two is
	// observed before the membership drain runs.
	if checkpoint != nil {
		if err := checkpoint(); err != nil {
			return err
		}
	}
	// finish_membership_deltas: drain and apply the buffered refcount
	// deltas of membership and structured drafts (Rust
	// prepare_with_checkpoint threads the caller checkpoint through the
	// drain); direct drafts carry no deltas and the empty-delta gate
	// passes trivially.
	check := noopCheck
	if checkpoint != nil {
		check = checkpoint
	}
	if err := s.finishMembershipDeltasWithCheckpoint(check); err != nil {
		return err
	}
	if checkpoint != nil {
		if err := checkpoint(); err != nil {
			return err
		}
	}
	for bit := s.draft.freeCursor.PopPending(); bit != 0; bit = s.draft.freeCursor.PopPending() {
		if err := check(); err != nil {
			return err
		}
		if err := s.freeOne(bit); err != nil {
			return err
		}
	}
	if err := s.releasePrivatePages(checkpoint); err != nil {
		return err
	}
	if err := s.finishBitmapShape(checkpoint); err != nil {
		return err
	}
	if checkpoint != nil {
		if err := checkpoint(); err != nil {
			return err
		}
	}
	if err := s.sealPrivatePages(checkpoint); err != nil {
		return err
	}
	s.draft.meta.PageCount = s.bitmapLimit()
	return nil
}

// releasePrivatePages returns every private page to the allocator
// machinery until the allocator-retired backlog is empty (Rust
// DraftStore::release_private_pages: replenish the reserve, drain the
// backlog, drain the private stack, repeat while the backlog grew).
func (s *DraftStore) releasePrivatePages(checkpoint func() error) error {
	for {
		if checkpoint != nil {
			if err := checkpoint(); err != nil {
				return err
			}
		}
		if err := s.replenishReserve(); err != nil {
			return err
		}
		if err := s.drainAllocatorRetired(); err != nil {
			return err
		}
		if err := s.drainPrivateStack(checkpoint); err != nil {
			return err
		}
		if s.draft.allocatorRetired.Len() == 0 {
			return nil
		}
	}
}

// drainPrivateStack frees every page of the private stack into the free
// bitmap, draining the allocator-retired backlog after each page (Rust
// DraftStore::drain_private_stack).
func (s *DraftStore) drainPrivateStack(checkpoint func() error) error {
	for s.draft.privateHead != 0 {
		if checkpoint != nil {
			if err := checkpoint(); err != nil {
				return err
			}
		}
		pageNumber, err := s.popPrivate()
		if err != nil {
			return err
		}
		if err := s.freeOne(pageNumber); err != nil {
			return err
		}
	}
	return nil
}

// Keep unused private pages available for the next bitmap copy.
func (s *DraftStore) replenishReserve() error {
	for i, slot := range s.draft.meta.AllocatorReserve {
		if s.draft.privateHead == 0 {
			break
		}
		if slot != 0 {
			continue
		}
		page, err := s.popPrivate()
		if err != nil {
			return err
		}
		s.draft.meta.AllocatorReserve[i] = page
	}
	return nil
}

// Empty slots are legal. Never extend the file just to fill them.
func (s *DraftStore) finishBitmapShape(checkpoint func() error) error {
	if checkpoint == nil {
		checkpoint = noopCheck
	}
	if err := s.ensureBitmapShape(checkpoint); err != nil {
		return err
	}
	if err := s.trimFreeTail(checkpoint); err != nil {
		return err
	}
	return s.reserveHoles()
}
func (s *DraftStore) ensureBitmapShape(checkpoint func() error) error {
	if checkpoint != nil {
		if err := checkpoint(); err != nil {
			return err
		}
	}
	meta := &s.draft.meta
	root := meta.FreeBitmapRoot
	if err := bitmap.EnsureLevel(s, &root, meta.PageCount); err != nil {
		return err
	}
	meta.FreeBitmapRoot = root
	return nil
}

func (s *DraftStore) reserveHoles() error {
	meta := &s.draft.meta
	root := meta.FreeBitmapRoot
	next := s.draft.freeCursor.Next
	if s.trimmingLimit == 0 && meta.PageCount != s.committedPageCount {
		if err := bitmap.EnsureLevel(s, &root, meta.PageCount); err != nil {
			return err
		}
		meta.FreeBitmapRoot = root
	}
	for i, slot := range meta.AllocatorReserve {
		if slot != 0 {
			continue
		}
		page, ok, err := bitmap.TakeReserve(s, root, s.bitmapLimit(), next)
		if err != nil {
			return err
		}
		if !ok {
			break
		}
		meta.AllocatorReserve[i] = page
		next = page + 1
	}
	return nil
}

// SelectReclamation selects the bounded oldest-safe retirement work (Rust
// DraftStore::select_reclamation over retirement.rs
// select_reclamation_with_checkpoint; the selected transaction is the one
// before this draft's).
func (s *DraftStore) SelectReclamation(oldestReader *uint64, maxTransactions, maxPages uint64, checkpoint func() error) (*retire.Reclamation, error) {
	return retire.SelectReclamation(s, s.draft.meta.RetirementRoot, s.draft.meta.TxnID-1, oldestReader, maxTransactions, maxPages, checkpoint)
}

// ApplyReclamation replays the selected reclamation against the current
// retirement tree and verifies the selection still matches exactly (Rust
// DraftStore::apply_reclamation: retire every extent through the selected
// transaction, count transactions and pages, fail closed on change).
func (s *DraftStore) ApplyReclamation(selection *retire.Reclamation, checkpoint func() error) error {
	var transactions uint64
	var pages uint64
	var previousTxn uint64
	for {
		if checkpoint != nil {
			if err := checkpoint(); err != nil {
				return err
			}
		}
		extent, hasExtent, err := retire.First(s, s.draft.meta.RetirementRoot)
		if err != nil {
			return err
		}
		if !hasExtent {
			break
		}
		if extent.Transaction() > selection.ThroughTxn {
			break
		}
		if extent.Transaction() != previousTxn {
			transactions++
			previousTxn = extent.Transaction()
		}
		pages, err = checkedAdd(pages, extent.PageCount(), "reclaimed page count")
		if err != nil {
			return err
		}
		if err := s.reclaimExtent(extent, selection.Pages <= 32, checkpoint); err != nil {
			return err
		}
		if s.draft.privateHead == 0 && s.draft.meta.AllocatorReserve == [4]uint32{} {
			if err := s.reserveHoles(); err != nil {
				return err
			}
		}
	}
	if transactions != selection.Transactions || pages != selection.Pages {
		return corrupt("reclamation selection changed")
	}
	s.draft.changed = true
	return nil
}

// reclaimExtent frees every page of one retirement extent and removes the
// extent from the retirement tree, retiring any COW victims the removal
// produced (Rust DraftStore::reclaim_extent).
func (s *DraftStore) reclaimExtent(extent retire.Extent, stage bool, checkpoint func() error) error {
	first, end := extent.Pages()
	for page := first; page < end; page++ {
		if checkpoint != nil {
			if err := checkpoint(); err != nil {
				return err
			}
		}
		// The page-number space is u32 (Rust u32::try_from Corrupt guard);
		// a retirement extent crossing 2^32 must fail closed, never
		// truncate into the live allocator.
		if page > uint64(^uint32(0)) {
			return corrupt("reclaimed page exceeds page-number space")
		}
		bit := uint32(page)
		if s.AllocationForbidden(bit) {
			return corrupt("retired page is still protected")
		}
		for _, v := range s.draft.base.AllocatorReserve {
			if v == bit {
				return corrupt("retired page is still reserved")
			}
		}
		staged := false
		if stage && s.draft.meta.PageCount == s.committedPageCount {
			var err error
			staged, err = s.draft.freeCursor.Stage(s, s.draft.meta.FreeBitmapRoot, s.draft.meta.PageCount, bit)
			if err != nil {
				return err
			}
		}
		if !staged {
			if err := s.freeOne(bit); err != nil {
				return err
			}
		}
		work.PageReclaimed(1)
	}
	root := s.draft.meta.RetirementRoot
	count := s.draft.meta.RetiredExtentCount
	generated, err := retire.RemoveExtent(s, &root, &count, extent)
	if err != nil {
		return err
	}
	s.draft.meta.RetirementRoot = root
	s.draft.meta.RetiredExtentCount = count
	for _, page := range generated.Slice() {
		if err := s.retireOne(page); err != nil {
			return err
		}
	}
	return s.drainAllocatorRetired()
}

// checkedAdd adds two page counts with the Rust ArithmeticOverflow class.
func checkedAdd(a, b uint64, what string) (uint64, error) {
	if ^uint64(0)-a < b {
		return 0, overflow(what)
	}
	return a + b, nil
}
