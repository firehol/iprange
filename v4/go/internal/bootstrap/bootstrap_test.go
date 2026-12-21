package bootstrap

import (
	"errors"
	"testing"

	"github.com/firehol/iprange/v4/go/internal/format"
)

var testDBID = [16]byte{0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10}
var testNonce = [16]byte{0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f, 0x20}

// metaPage builds one valid direct-v4 meta page with the given transaction
// id and declared page count.
func metaPage(txn, pageCount uint64) []byte {
	page := make([]byte, format.PageSize)
	copy(page[0:8], format.MainMagic[:])
	format.PutU16(page[8:10], format.MetaSize)
	page[10] = format.PageShift
	page[11] = format.AddressFamilyIPv4
	page[12] = format.ValueKindDirect
	copy(page[16:32], "direct\x00")
	copy(page[32:48], testDBID[:])
	format.PutU64(page[48:56], txn)
	copy(page[56:72], testNonce[:])
	format.PutU64(page[72:80], pageCount)
	format.PutU32(page[252:256], format.MetaCRC32C(page))
	return page
}

// metaStructured builds a valid empty structured meta page with the given
// structure kind code (nonzero), transaction id, and page count: the empty
// membership/structured dictionary relations (id limits 1, zero roots).
func metaStructured(kind uint8, txn, pageCount uint64) []byte {
	page := make([]byte, format.PageSize)
	copy(page[0:8], format.MainMagic[:])
	format.PutU16(page[8:10], format.MetaSize)
	page[10] = format.PageShift
	page[11] = format.AddressFamilyIPv4
	page[12] = format.ValueKindStructured
	page[13] = kind
	copy(page[16:32], "struct\x00")
	copy(page[32:48], testDBID[:])
	format.PutU64(page[48:56], txn)
	copy(page[56:72], testNonce[:])
	format.PutU64(page[72:80], pageCount)
	format.PutU64(page[112:120], 1) // membership_id_limit
	format.PutU64(page[208:216], 1) // structure_id_limit
	format.PutU32(page[252:256], format.MetaCRC32C(page))
	return page
}

// mustFormatInvalid asserts the open failure carries the FormatInvalid code.
func mustFormatInvalid(t *testing.T, err error) {
	t.Helper()
	if err == nil {
		t.Fatal("expected error, got nil")
	}
	var ferr *format.Error
	if !errors.As(err, &ferr) {
		t.Fatalf("expected *format.Error, got %T", err)
	}
	if ferr.Code != format.CodeFormatInvalid {
		t.Fatalf("code %v want FormatInvalid", ferr.Code)
	}
}

func TestOpenEqualTransactionPair(t *testing.T) {
	p0 := metaPage(1, 4)
	p1 := metaPage(1, 4)
	res, err := Open(p0, p1, 4*format.PageSize, ModeImmutableReader)
	if err != nil {
		t.Fatal(err)
	}
	if res.Selection != SelectionProvenCurrent || res.SelectedMetaPage != 1 {
		t.Fatalf("selection %v page %d, want ProvenCurrent/1", res.Selection, res.SelectedMetaPage)
	}
	if res.CommittedBytes != 4*format.PageSize || res.PhysicalBytes != 4*format.PageSize {
		t.Fatalf("committed %d physical %d, want 4 pages", res.CommittedBytes, res.PhysicalBytes)
	}
	// Writer mode accepts the same provable pair.
	if _, err := Open(p0, p1, 4*format.PageSize, ModeWriter); err != nil {
		t.Fatal("writer open:", err)
	}
}

func TestOpenAdjacentTransactionParity(t *testing.T) {
	// p0 txn=2 (even, page 0) -> p1 txn=1: higher is p0 with parity 0.
	res, err := Open(metaPage(2, 4), metaPage(1, 4), 4*format.PageSize, ModeWriter)
	if err != nil {
		t.Fatal(err)
	}
	if res.SelectedMetaPage != 0 || res.Meta.TxnID != 2 {
		t.Fatalf("selected page %d txn %d, want 0/2", res.SelectedMetaPage, res.Meta.TxnID)
	}
	// p0 txn=1 -> p1 txn=2: higher is p1 with even txn on page 1: swapped.
	mustFormatInvalid(t, mustErr(Open(metaPage(1, 4), metaPage(2, 4), 4*format.PageSize, ModeWriter)))
}

func TestOpenTransactionGap(t *testing.T) {
	mustFormatInvalid(t, mustErr(Open(metaPage(1, 4), metaPage(3, 4), 4*format.PageSize, ModeWriter)))
}

func TestOpenEqualTransactionDisagreement(t *testing.T) {
	p0 := metaPage(1, 4)
	p1 := metaPage(1, 4)
	format.PutU64(p1[48:56], 1) // same txn, different nonce below
	copy(p1[56:72], []byte{0x99})
	format.PutU32(p1[252:256], format.MetaCRC32C(p1))
	mustFormatInvalid(t, mustErr(Open(p0, p1, 4*format.PageSize, ModeImmutableReader)))
}

func TestOpenSoleMeta(t *testing.T) {
	p0 := metaPage(1, 4)
	p0[0] = 'X' // damaged magic: not identity-readable
	p1 := metaPage(1, 4)
	res, err := Open(p0, p1, 4*format.PageSize, ModeImmutableReader)
	if err != nil {
		t.Fatal(err)
	}
	if res.Selection != SelectionSoleMeta1 || res.SelectedMetaPage != 1 {
		t.Fatalf("selection %v page %d, want SoleMeta1/1", res.Selection, res.SelectedMetaPage)
	}
	// A writer cannot prove the current generation from a sole meta.
	_, err = Open(p0, p1, 4*format.PageSize, ModeWriter)
	if err == nil {
		t.Fatal("writer accepted a sole meta")
	}
	var ferr *format.Error
	if !errors.As(err, &ferr) || ferr.Code != format.CodeFormatInvalid {
		t.Fatalf("writer sole-meta error %v, want FormatInvalid", err)
	}
}

func TestOpenNoBootstrapMeta(t *testing.T) {
	p0 := metaPage(1, 4)
	p1 := metaPage(1, 4)
	p0[0] = 'X'
	p1[0] = 'X'
	mustFormatInvalid(t, mustErr(Open(p0, p1, 4*format.PageSize, ModeImmutableReader)))
}

func TestOpenIdentityMismatch(t *testing.T) {
	p0 := metaPage(1, 4)
	p1 := metaPage(1, 4)
	copy(p1[32:48], []byte{0x99})
	format.PutU32(p1[252:256], format.MetaCRC32C(p1))
	mustFormatInvalid(t, mustErr(Open(p0, p1, 4*format.PageSize, ModeImmutableReader)))
}

func TestOpenImmutableRequiresExactLength(t *testing.T) {
	p0 := metaPage(1, 4)
	p1 := metaPage(1, 4)
	// A 6-page physical file with a 4-page committed generation: the
	// immutable reader refuses, the writer accepts (tail to be trimmed).
	_, err := Open(p0, p1, 6*format.PageSize, ModeImmutableReader)
	var ferr *format.Error
	if !errors.As(err, &ferr) || ferr.Code != format.CodeFormatInvalid {
		t.Fatalf("immutable tail error %v, want FormatInvalid", err)
	}
	res, err := Open(p0, p1, 6*format.PageSize, ModeWriter)
	if err != nil {
		t.Fatal("writer with tail:", err)
	}
	if res.CommittedBytes != 4*format.PageSize || res.PhysicalBytes != 6*format.PageSize {
		t.Fatalf("committed %d physical %d, want 4/6 pages", res.CommittedBytes, res.PhysicalBytes)
	}
}

func TestOpenStructuredUnknownKind(t *testing.T) {
	// Empty structured file with an unknown nonzero kind: count/root
	// validation passes, the open reports UnsupportedStructure after pair
	// selection (Rust finish_open).
	p0 := metaStructured(2, 1, 4)
	p1 := metaStructured(2, 1, 4)
	_, err := Open(p0, p1, 4*format.PageSize, ModeImmutableReader)
	if err == nil {
		t.Fatal("expected error for unknown structure kind")
	}
	var ferr *format.Error
	if !errors.As(err, &ferr) || ferr.Code != format.CodeUnsupportedStructure {
		t.Fatalf("error %v, want UnsupportedStructure", err)
	}
	// Zero structure kind on a structured file is a validation failure.
	p0 = metaStructured(0, 1, 4)
	p1 = metaStructured(0, 1, 4)
	mustFormatInvalid(t, mustErr(Open(p0, p1, 4*format.PageSize, ModeImmutableReader)))
}

func TestOpenGeometry(t *testing.T) {
	p0 := metaPage(1, 4)
	p1 := metaPage(1, 4)
	mustFormatInvalid(t, mustErr(Open(p0, p1, 1*format.PageSize, ModeImmutableReader)))
	mustFormatInvalid(t, mustErr(Open(p0, p1, 2*format.PageSize+100, ModeImmutableReader)))
	mustFormatInvalid(t, mustErr(Open(p0[:100], p1, 4*format.PageSize, ModeImmutableReader)))
}

func TestOpenPerMetaPhysicalLength(t *testing.T) {
	// pageCount 5 on a 4-page physical file: the meta is not
	// bootstrap-valid, so both candidates fail and no meta selects.
	p0 := metaPage(1, 5)
	p1 := metaPage(1, 5)
	mustFormatInvalid(t, mustErr(Open(p0, p1, 4*format.PageSize, ModeImmutableReader)))
	// With one valid candidate, immutable selection falls to the sole
	// valid meta (Rust select_candidates); writer refuses.
	p0 = metaPage(1, 5)
	p1 = metaPage(2, 4)
	res, err := Open(p0, p1, 4*format.PageSize, ModeImmutableReader)
	if err != nil {
		t.Fatal(err)
	}
	if res.Selection != SelectionSoleMeta1 || res.Meta.TxnID != 2 {
		t.Fatalf("selection %v txn %d, want SoleMeta1/2", res.Selection, res.Meta.TxnID)
	}
	_, err = Open(p0, p1, 4*format.PageSize, ModeWriter)
	if err == nil {
		t.Fatal("writer accepted a sole valid meta")
	}
}

// mustErr returns the error half of an Open call.
func mustErr(_ *Result, err error) error { return err }

func TestOpenLiveReaderFinishRules(t *testing.T) {
	// ModeLiveReader shares the ModeWriter finish rules (Rust
	// finish_open OpenMode::LiveReader): a proven current generation is
	// required and an unpublished physical tail is tolerated, because
	// the live reader pins the committed generation and remaps to it.
	p0 := metaPage(1, 4)
	p1 := metaPage(1, 4)

	// Tail tolerated: committed 4 pages on a 6-page physical file.
	res, err := Open(p0, p1, 6*format.PageSize, ModeLiveReader)
	if err != nil {
		t.Fatal("live reader with tail:", err)
	}
	if res.CommittedBytes != 4*format.PageSize || res.PhysicalBytes != 6*format.PageSize {
		t.Fatalf("committed %d physical %d, want 4/6 pages", res.CommittedBytes, res.PhysicalBytes)
	}

	// A sole meta can never prove currency for the live reader, exactly
	// like the writer (Rust finish_open CurrentGenerationUnprovable).
	damaged := metaPage(1, 4)
	damaged[0] = 'X' // damaged magic: not identity-readable
	if _, err := Open(damaged, p1, 4*format.PageSize, ModeLiveReader); err == nil {
		t.Fatal("live reader accepted a sole meta")
	} else {
		mustFormatInvalid(t, err)
	}

	// The immutable exact-length rule still does not apply to the live
	// reader (it is not the immutable reader).
	res, err = Open(p0, p1, 4*format.PageSize, ModeLiveReader)
	if err != nil {
		t.Fatal("live reader exact length:", err)
	}
	if res.Selection != SelectionProvenCurrent {
		t.Fatalf("selection %v, want ProvenCurrent", res.Selection)
	}
}

func TestDatabaseIDFromPages(t *testing.T) {
	p0 := metaPage(1, 4)
	p1 := metaPage(1, 4)
	// Both pages identity-readable and identical: the pair binds the
	// database id (Rust database_id_from_meta_pages happy arm).
	id, err := DatabaseIDFromPages(p0, p1)
	if err != nil || id != testDBID {
		t.Fatalf("identical pair: id %v err %v", id, err)
	}
	// A sole identity-readable page binds its id (the live bootstrap
	// arm over one checksum-broken page).
	broken := metaPage(1, 4)
	format.PutU32(broken[252:256], 0) // identity no longer readable
	id, err = DatabaseIDFromPages(broken, p1)
	if err != nil || id != testDBID {
		t.Fatalf("sole pair: id %v err %v", id, err)
	}
	// Both pages readable with the same database id but a different
	// static identity: the StaticIdentityMismatch class, exactly like
	// bootstrap.Open over the same pair (Rust require_same_identity).
	other := metaPage(1, 4)
	other[12] = format.ValueKindMembership // identity still readable
	format.PutU32(other[252:256], format.MetaCRC32C(other))
	if _, err := DatabaseIDFromPages(p0, other); err == nil {
		t.Fatal("static identity disagreement accepted")
	} else {
		problem, ok := AsProblem(err)
		if !ok || problem.Kind != ProblemStaticIdentityMismatch {
			t.Fatalf("class %v (%T), want StaticIdentityMismatch", err, err)
		}
	}
	// A pair with no identity-readable page is the NoBootstrapMeta class.
	if _, err := DatabaseIDFromPages(broken, broken); err == nil {
		t.Fatal("no identity-readable page accepted")
	} else {
		problem, ok := AsProblem(err)
		if !ok || problem.Kind != ProblemNoBootstrapMeta {
			t.Fatalf("class %v (%T), want NoBootstrapMeta", err, err)
		}
	}
}

func TestLiveShrinkProof(t *testing.T) {
	old, current := metaPage(2, 5), metaPage(3, 4)
	for _, txn := range []uint64{2, 3} {
		result, err := ResolveCommitAttempt(old, current, 4*format.PageSize, testDBID, txn, testNonce)
		if err != nil || result != CommitAttemptCommitted {
			t.Fatalf("resolution for %d: %v %v", txn, result, err)
		}
	}
	for _, mode := range []Mode{ModeLiveReader, ModeWriter} {
		result, err := Open(old, current, 4*format.PageSize, mode)
		if err != nil || result.Meta.TxnID != 3 {
			t.Fatalf("valid shrink: %v", err)
		}
		mustFormatInvalid(t, mustErr(Open(current, old, 4*format.PageSize, mode)))
		mustFormatInvalid(t, mustErr(Open(old, metaPage(1, 4), 4*format.PageSize, mode)))
	}
}
