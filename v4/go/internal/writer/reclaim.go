// Bounded reclamation draft preparation (Rust writer_core/reclaim.rs).
// Reclamation selects the oldest reader-safe retired transactions within
// the work limits, installs a reclamation draft, applies the selection
// physically, and prepares it for publication exactly like a normal
// commit.

package writer

import (
	"github.com/firehol/iprange/v4/go/internal/random"
)

// PreparedReclamation is the installed, prepared reclamation draft (Rust
// writer_core::PreparedReclamation).
type PreparedReclamation struct {
	TransactionCount uint64
	PageCount        uint64
	Attempt          CommitAttempt
}

// PrepareReclamation selects bounded reclamation work and leaves a
// prepared draft ready for Publish (Rust WriterCore::prepare_reclamation).
// oldestReader, when non-nil, is the oldest active reader transaction;
// extents retired by that transaction or later are never reclaimed.
func (c *Core) PrepareReclamation(oldestReader *uint64, maxTransactions, maxPages uint64, checkpoint func() error) (*PreparedReclamation, error) {
	if err := c.requireHealthy(); err != nil {
		return nil, err
	}
	nonce, err := randomNonce()
	if err != nil {
		return nil, err
	}
	draft, err := c.newDraft(nonce)
	if err != nil {
		return nil, err
	}
	store := NewDraftStore(c.m, c.base.Meta.PageCount, c.budget, draft)
	selection, err := store.SelectReclamation(oldestReader, maxTransactions, maxPages, checkpoint)
	if err != nil {
		return nil, err
	}
	if selection == nil {
		return nil, nil
	}
	attempt := CommitAttempt{
		DatabaseID:    draft.meta.DatabaseID,
		TransactionID: draft.meta.TxnID,
		CommitNonce:   draft.meta.CommitNonce,
	}
	c.draft = draft
	transactionCount := selection.Transactions
	pageCount := selection.Pages
	if err := store.ApplyReclamation(selection, checkpoint); err != nil {
		return nil, err
	}
	if err := c.Prepare(checkpoint); err != nil {
		return nil, err
	}
	if checkpoint != nil {
		if err := checkpoint(); err != nil {
			return nil, err
		}
	}
	return &PreparedReclamation{
		TransactionCount: transactionCount,
		PageCount:        pageCount,
		Attempt:          attempt,
	}, nil
}

// randomNonce draws one nonzero 128-bit commit nonce (Rust
// random::nonzero_128) through the shared identity draw.
func randomNonce() ([16]byte, error) {
	return random.Nonzero128()
}

// SetDraftRecycler binds ordinary drafts to the owning live writer's reader gate.
func (c *Core) SetDraftRecycler(recycle func(func() error) error) { c.recycleDraft = recycle }

// Recycle transfers only committed groups safe for every pinned reader.
func (c *Core) Recycle(bound uint64, check func() error) error {
	store := NewDraftStore(c.m, c.base.Meta.PageCount, c.budget, c.draft)
	selection, err := store.SelectReclamation(&bound, ^uint64(0), ^uint64(0), check)
	if err != nil || selection == nil {
		return err
	}
	if err = store.ApplyReclamation(selection, check); err != nil {
		return err
	}
	// Maintenance must not turn a no-op into a publication.
	c.draft.changed = false
	return nil
}
