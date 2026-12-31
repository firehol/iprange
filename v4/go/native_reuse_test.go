package iprangedb

import (
	"os"
	"path/filepath"
	"testing"
)

func TestNativeReuseAfterPinnedShrink(t *testing.T) {
	exerciseNativeShrink(t, filepath.Join(t.TempDir(), "shrink.v4"), "")
}
func exerciseNativeShrink(t *testing.T, path, fail string) {
	requireLiveCreation(t)
	failed := false
	if _, err := CreateLive(path, AddressFamilyIPv4, ValueKindDirect, StructureKindNone, ValueTagLastSeen(), 4, nil, true); err != nil {
		t.Fatal(err)
	}
	size := func() int64 {
		f, err := os.Stat(path)
		if err != nil {
			t.Fatal(err)
		}
		return f.Size()
	}
	edit := func(value uint32) {
		w := openTestGeneration(t, path)
		tx, err := w.BeginDirect(nil)
		if err != nil {
			t.Fatal(err)
		}
		switch value {
		case 1:
			for n := 0; n < 4096; n += 2 {
				if _, err = tx.AssignV4(IPv4(n), IPv4(n), 1); err != nil {
					t.Fatal(err)
				}
			}
		case 2:
			_, err = tx.ClearV4(0, 4095)
		case 3:
			_, err = tx.AssignV4(10000, 10000, 2)
		default:
			_, err = tx.AssignV4(10, 20, value)
		}
		if err != nil {
			t.Fatal(err)
		}
		result, err := tx.Commit()
		if fail != "" && err == nil && result.Cause != nil {
			if failed || result.Status != CommitCommitted || result.CoordinationCleanup != CoordinationCleanupRetainedWriterCloseRequired || result.Cleanup.Empty() != (fail == "commit.tail_remap") {
				t.Fatalf("trim failure: %+v", result)
			}
			failed = true
			closeResult, err := w.Close()
			if err != nil || closeResult.Outcome != CloseOutcomeClosed || closeResult.Cause != nil {
				t.Fatalf("retry: %+v %v", closeResult, err)
			}
			return
		}
		if err != nil || result.Status != CommitCommitted || result.Cause != nil {
			t.Fatalf("commit %d: %+v %v", value, result, err)
		}
	}
	edit(1)
	pinned, err := OpenLiveReader(path, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer pinned.Close()
	edit(2)
	edit(3)
	if v, ok, err := pinned.LookupDirectV4(4094); err != nil || !ok || v != 1 {
		t.Fatalf("old reader: %d %v %v", v, ok, err)
	}
	if _, err := pinned.Close(); err != nil {
		t.Fatal(err)
	}
	before := size()
	if fail != "" {
		t.Setenv("IPRANGE_V4_TEST_FAIL_AT", fail)
	}
	smallest := before
	for n := uint32(123); n < 155; n++ {
		edit(n)
		smallest = min(smallest, size())
		r, err := OpenLiveReader(path, nil)
		if err != nil {
			t.Fatal(err)
		}
		v, ok, err := r.LookupDirectV4(10)
		if err != nil || !ok || v != n {
			t.Fatalf("new reader: %d %v %v", v, ok, err)
		}
		if _, err := r.Close(); err != nil {
			t.Fatal(err)
		}
	}
	if fail != "" && !failed {
		t.Fatal("trim failure not reached")
	}
	t.Logf("before=%d min=%d final=%d", before, smallest, size())
	if smallest >= before || size() >= before {
		t.Fatalf("no sustained shrink after reader release: before=%d min=%d final=%d", before, smallest, size())
	}
}
