package iprangedb

import (
	"path/filepath"
	"testing"
)

func TestPublicationClosesWriter(t *testing.T) {
	requireLiveCreation(t)
	path := filepath.Join(t.TempDir(), "double.iprdb")
	if _, err := CreateLive(path, AddressFamilyIPv4, ValueKindDirect, StructureKindNone, ValueTagLastSeen(), 4, nil, true); err != nil {
		t.Fatal(err)
	}
	w, err := OpenLiveWriter(path, DefaultBudget(), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer w.Close()

	commit := func(step string, lo uint32, value uint32) {
		t.Helper()
		tx, err := w.BeginDirect(nil)
		if err != nil {
			t.Fatalf("%s BeginDirect: %v", step, err)
		}
		if _, err := tx.AssignV4(IPv4(lo), IPv4(lo), value); err != nil {
			t.Fatalf("%s AssignV4: %v", step, err)
		}
		res, err := tx.Commit()
		if err != nil {
			t.Fatalf("%s Commit: %v", step, err)
		}
		if res.Status != CommitCommitted {
			t.Fatalf("%s commit = %+v, want committed", step, res)
		}
	}
	commit("first", 1, 5)
	if _, err := w.BeginDirect(nil); !isPubCode(err, ErrorWrongState) {
		t.Fatalf("reuse after commit: %v", err)
	}
	w = openTestGeneration(t, path)
	commit("second", 2, 6)

	r, err := OpenLiveReader(path, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	info, err := r.Info()
	if err != nil {
		t.Fatal(err)
	}
	if info.TransactionID != 3 {
		t.Fatalf("transaction id after two commits = %d, want 3", info.TransactionID)
	}
}

func openTestGeneration(t *testing.T, path string) *LiveWriter {
	t.Helper()
	w, err := OpenLiveWriter(path, DefaultBudget(), nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if _, err := w.Close(); err != nil {
			t.Error(err)
		}
	})
	return w
}
