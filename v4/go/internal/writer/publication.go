// Physical preparation and alternate-meta publication. Linux fsync covers
// the shared pages, file growth and proof-bearing header together.
package writer

import (
	"runtime"

	"github.com/firehol/iprange/v4/go/internal/bootstrap"
	"github.com/firehol/iprange/v4/go/internal/fault"
	"github.com/firehol/iprange/v4/go/internal/format"
)

// CommitAttempt is the identity of one prepared commit (Rust
// writer_core::CommitAttempt).
type CommitAttempt struct {
	DatabaseID    [16]byte
	TransactionID uint64
	CommitNonce   [16]byte
}

// PublishStatus classifies the outcome of one publish attempt (Rust
// PublishOutcome): the error arose before any publication step (the
// committed generation is untouched), after the outcome became unknown
// (the file may have advanced), or the commit landed.
type PublishStatus uint8

const (
	PublishCommitted PublishStatus = iota
	PublishBeforePublication
	PublishOutcomeUnknown
)

// PublishResult is one publish outcome (Rust PublishOutcome).
type PublishResult struct {
	Status PublishStatus
	Err    error
}

// StartDraft begins one COW draft over the committed generation with the
// caller's nonce (Rust workflow draft installation: Draft::new over
// base.meta). The all-zero nonce is refused exactly like Rust
// random::nonzero_128 refuses an all-zero draw: the commit nonce is the
// crash-recovery operation identity and a constant zero generation is a
// class Rust's API cannot produce. The public workflows draw the nonce
// from randomNonce when they arrive.
func (c *Core) StartDraft(nonce [16]byte) error { return c.startDraft(nonce, nil) }
func (c *Core) startDraft(nonce [16]byte, check func() error) error {
	if err := c.requireHealthy(); err != nil {
		return err
	}
	if c.draft != nil {
		return &format.Error{Code: format.CodeWrongState, Detail: "a draft is already open"}
	}
	if nonce == [16]byte{} {
		return &format.Error{Code: format.CodeFormatInvalid, Detail: "commit nonce must be nonzero"}
	}
	draft, err := c.newDraft(nonce)
	if err != nil {
		return err
	}
	c.draft = draft
	if c.recycleDraft != nil && c.base.Meta.RetirementRoot != 0 {
		return c.recycleDraft(check)
	}
	return nil
}

func (c *Core) newDraft(nonce [16]byte) (*Draft, error) {
	d, err := NewDraft(c.base.Meta, nonce)
	if err != nil {
		return nil, err
	}
	p, err := c.SelectedHeader()
	if err != nil {
		return nil, err
	}
	if err = d.proof.Counts.Read(p); err != nil {
		return nil, err
	}
	return d, nil
}

// BeginDraft starts one COW draft over the committed generation and
// draws the commit nonce (Rust WriterCore::begin_transaction: nonzero_128
// then Draft::new). The public workflows use this instead of accepting a
// caller nonce; the all-zero draw refusal of StartDraft stays in force
// (Rust random::nonzero_128 parity).
func (c *Core) BeginDraft() error {
	_, err := c.BeginTransaction()
	return err
}

// BeginTransaction starts one COW draft and returns its operation nonce
// (Rust WriterCore::begin_transaction parity: the nonce is the
// crash-recovery operation identity that transaction references pin, so
// the advanced transaction surfaces keep it).
func (c *Core) BeginTransaction() ([16]byte, error) { return c.BeginTransactionChecked(nil) }
func (c *Core) BeginTransactionChecked(check func() error) ([16]byte, error) {
	if err := c.requireHealthy(); err != nil {
		return [16]byte{}, err
	}
	if c.draft != nil {
		return [16]byte{}, &format.Error{Code: format.CodeWrongState, Detail: "a writer transaction is already pending"}
	}
	nonce, err := randomNonce()
	if err != nil {
		return [16]byte{}, err
	}
	if err := c.startDraft(nonce, check); err != nil {
		return [16]byte{}, err
	}
	return nonce, nil
}

// Draft returns the open draft, or nil (Rust WriterCore::draft).
func (c *Core) Draft() *Draft { return c.draft }

// CommitAttempt names the pending commit while the workflow input is
// closed (Rust WriterCore::commit_attempt). The workflow-input-open gate
// is structurally closed: editor workflow states arrive with their public
// workflows. Exported for the public facade's commit orchestration.
func (c *Core) CommitAttempt() (CommitAttempt, error) {
	if err := c.requireHealthy(); err != nil {
		return CommitAttempt{}, err
	}
	if c.draft == nil || !c.draft.changed {
		return CommitAttempt{}, &format.Error{Code: format.CodeNoPendingTransaction, Detail: "no changed transaction is pending"}
	}
	return CommitAttempt{
		DatabaseID:    c.draft.meta.DatabaseID,
		TransactionID: c.draft.meta.TxnID,
		CommitNonce:   c.draft.meta.CommitNonce,
	}, nil
}

// Prepare stages the draft for publication (Rust WriterCore::prepare):
// the draft store runs the full prepare-with-checkpoint sequence (private
// page release, bitmap shape, checksum sealing).
func (c *Core) Prepare(checkpoint func() error) error {
	if err := c.requireHealthy(); err != nil {
		return err
	}
	if err := fault.Fail("commit.prepare"); err != nil {
		return err
	}
	if c.draft == nil {
		return &format.Error{Code: format.CodeNoPendingTransaction, Detail: "no changed transaction is pending"}
	}
	store := NewDraftStore(c.m, c.base.Meta.PageCount, c.budget, c.draft)
	return store.PrepareWithCheckpoint(checkpoint)
}

// RequireDraftLength verifies the locked file and the mapping both cover
// the draft's committed length (Rust WriterCore::require_draft_length:
// page_count * PAGE_SIZE, checked).
func (c *Core) RequireDraftLength() error {
	if c.draft == nil {
		return &format.Error{Code: format.CodeNoPendingTransaction, Detail: "no changed transaction is pending"}
	}
	expected, err := checkedMul(c.draft.meta.PageCount, format.PageSize, "committed file length")
	if err != nil {
		return err
	}
	fileLen, err := c.m.FileSize()
	if err != nil {
		return err
	}
	if fileLen < expected || c.m.Size() < expected {
		return corrupt("draft file length is inconsistent")
	}
	return nil
}

// Publish commits the prepared draft by publishing the alternate meta
// page (Rust WriterCore::publish). On success the base becomes the new
// generation with ProvenCurrent selection and the draft is cleared; a
// failure before the meta write leaves the committed generation
// untouched, a failure after it reports OutcomeUnknown with the draft
// abandoned (no further use of this Core is safe).
func (c *Core) Publish(checkpoint func() error) PublishResult {
	if err := c.requireHealthy(); err != nil {
		return PublishResult{Status: PublishBeforePublication, Err: err}
	}
	if checkpoint != nil {
		if err := checkpoint(); err != nil {
			return PublishResult{Status: PublishBeforePublication, Err: err}
		}
	}
	fault.Crash("commit.before_private_sync")
	if c.draft == nil {
		return PublishResult{Status: PublishBeforePublication, Err: &format.Error{Code: format.CodeNoPendingTransaction, Detail: "no changed transaction is pending"}}
	}
	committedBytes := c.draft.meta.PageCount * format.PageSize
	if err := c.m.Shrink(max(committedBytes, c.base.CommittedBytes)); err != nil {
		return PublishResult{Status: PublishBeforePublication, Err: err}
	}
	if runtime.GOOS != "linux" {
		dataOffset := uint64(2 * format.PageSize)
		if committedBytes > dataOffset {
			if err := c.m.FlushRange(dataOffset, committedBytes-dataOffset); err != nil {
				return PublishResult{Status: PublishBeforePublication, Err: err}
			}
		}
		if err := c.m.SyncFile(); err != nil {
			return PublishResult{Status: PublishBeforePublication, Err: err}
		}
	}
	fault.Crash("commit.after_private_sync")
	if checkpoint != nil {
		if err := checkpoint(); err != nil {
			return PublishResult{Status: PublishBeforePublication, Err: err}
		}
	}

	meta := c.draft.meta
	target := uint8(1) - c.base.SelectedMetaPage
	page, err := c.m.Page(uint32(target))
	if err != nil {
		return c.outcomeUnknown(err)
	}
	if err := meta.EncodeClose(page, &c.draft.proof); err != nil {
		return c.outcomeUnknown(err)
	}
	fault.Crash("commit.after_meta_write")
	if err := fault.Fail("commit.after_meta_write"); err != nil {
		return c.outcomeUnknown(err)
	}
	if runtime.GOOS != "linux" {
		if err := c.m.FlushPage(uint32(target)); err != nil {
			return c.outcomeUnknown(err)
		}
	}
	if err := c.m.SyncFile(); err != nil {
		return c.outcomeUnknown(err)
	}
	fault.Crash("commit.after_meta_sync")
	// The physical extent is the value observed by the shrink step above
	// (Rust publish reuses the shrink_or_retain result): under the
	// lifetime lock no legitimate actor can change the extent between
	// the shrink and this final sync, so the tracked value avoids a
	// redundant stat on every commit.
	previous := c.base.CommittedBytes
	physical := c.m.PhysicalSize()
	c.base = bootstrap.Result{
		Meta:             meta,
		Selection:        bootstrap.SelectionProvenCurrent,
		SelectedMetaPage: target,
		CommittedBytes:   committedBytes,
		PhysicalBytes:    physical,
	}
	c.draft = nil
	c.unprovedTailEnd = nil
	if committedBytes < previous && committedBytes < physical {
		fault.Crash("commit.before_tail_trim")
		if err := fault.Fail("commit.tail_trim"); err != nil {
			return PublishResult{Status: PublishCommitted, Err: err}
		}
		if err := c.m.Shrink(committedBytes); err != nil {
			return PublishResult{Status: PublishCommitted, Err: err}
		}
		c.base.PhysicalBytes = c.m.PhysicalSize()
		fault.Crash("commit.after_tail_trim")
	}
	return PublishResult{Status: PublishCommitted}
}

// outcomeUnknown abandons the draft after a publication step whose effect
// on the file is unknown (Rust WriterCore::outcome_unknown) and brands
// the core unusable: the durability state of the file is unknown, so
// every mutating entry point fails closed until Close.
func (c *Core) outcomeUnknown(err error) PublishResult {
	c.draft = nil
	c.unprovedTailEnd = nil
	c.unresolved = err
	return PublishResult{Status: PublishOutcomeUnknown, Err: err}
}

// checkedMul multiplies with the Rust ArithmeticOverflow class.
func checkedMul(a, b uint64, what string) (uint64, error) {
	if a != 0 && b > ^uint64(0)/a {
		return 0, overflow(what)
	}
	return a * b, nil
}
