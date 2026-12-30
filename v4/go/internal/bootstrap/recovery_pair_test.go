package bootstrap

// Order-proof boundary tests (Rust classify_tests adjacent_order arm):
// the adjacent transaction proof must refuse a wrapping lower
// transaction exactly like the Rust checked_add.

import (
	"testing"

	"github.com/firehol/iprange/v4/go/internal/format"
)

// TestAdjacentOrderRefusesTransactionWrap pins the checked_add
// boundary (the Rust adjacent_order authority): a lower transaction
// of 2^64-1 can never be the predecessor of a higher transaction.
func TestAdjacentOrderRefusesTransactionWrap(t *testing.T) {
	var states [2]RecoveryMetaState
	states[0] = RecoveryMetaState{Order: format.Meta{TxnID: 0}, OrderValid: true}
	states[1] = RecoveryMetaState{Order: format.Meta{TxnID: ^uint64(0)}, OrderValid: true}
	pair := ClassifyRecoveryMetaPair(states, [2]bool{true, true})
	if pair.Proven() {
		t.Fatalf("order %+v, want unproven (the lower transaction cannot wrap)", pair)
	}
}

func TestEqualGenerationRequiresSameCountBytes(t *testing.T) {
	m := format.Meta{AddressFamily: format.AddressFamilyIPv4, ValueKind: format.ValueKindMembership, TxnID: 1, DatabaseID: [16]byte{1}, CommitNonce: [16]byte{2}, MembershipEntryCount: 1, MembershipIDLimit: 2, RangeRecordCount: 3}
	var proof format.CloseProof
	proof.Counts.Set(1, 2)
	h := make([]byte, format.PageSize)
	if err := m.EncodeClose(h, &proof); err != nil {
		t.Fatal(err)
	}
	a := ClassifyRecoveryMeta(h)
	format.PutU64(h[312:], 3)
	format.PutU32(h[252:], format.MetaCRC32C(h))
	b := ClassifyRecoveryMeta(h)
	if !a.OrderValid || !b.OrderValid || ClassifyRecoveryMetaPair([2]RecoveryMetaState{a, b}, [2]bool{true, true}).Proven() {
		t.Fatal("different counts treated as equal")
	}
}
