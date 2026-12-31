package iprangedb

import (
	"path/filepath"
	"testing"
)

func TestTimestampOrderAndFallback(t *testing.T) {
	requireLiveCreation(t)
	for _, limit := range []uint64{1, 256<<10 + 1024, 2 << 20} {
		path := directWorkflowDB(t, ValueTagLastSeen())
		budget := DefaultBudget()
		budget.MaxHeapBytes = limit
		w, err := OpenLiveWriter(path, budget, nil)
		if err != nil {
			t.Fatal(err)
		}
		input, err := w.BeginLastSeenRefresh(20, 0, nil)
		if err != nil {
			t.Fatal(err)
		}
		var block [17]AddressRange4
		batches := 250
		if limit < 2<<20 {
			batches = 8
		}
		count := batches * len(block)
		for i := 0; i < batches; i++ {
			for j := range block {
				n := IPv4((count - i*len(block) - j) * 4)
				block[j] = AddressRange4{From: n, To: n + 1}
			}
			if err := input.AddRangesV4(block[:]); err != nil {
				t.Fatal(err)
			}
		}
		if err := input.AddRangesV4([]AddressRange4{{From: 4, To: 9}}); err != nil {
			t.Fatal(err)
		}
		if input.state.input4.streaming != (limit < 2<<20) {
			t.Fatalf("unexpected routing at %d", limit)
		}
		done, err := input.FinishInput()
		if err != nil {
			t.Fatal(err)
		}
		report := done.Report()
		if report.InputRecordCount != uint64(count+1) || report.InputNormalizedIntervalCount != uint64(count-1) {
			t.Fatal(report)
		}
		finishWorkflowCommit(t, done, "unordered timestamp")
		if _, err := w.Close(); err != nil {
			t.Fatal(err)
		}
	}
}

func TestTimestampDraftLifetime(t *testing.T) {
	requireLiveCreation(t)
	path := directWorkflowDB(t, ValueTagFirstSeen())
	w, err := OpenLiveWriter(path, DefaultBudget(), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer w.Close()
	a, err := w.BeginFirstSeenRefresh(1, nil)
	if err != nil {
		t.Fatal(err)
	}
	stale := *a
	for i := 100; i > 0; i-- {
		if err := a.AddRangesV4([]AddressRange4{{From: IPv4(i * 2), To: IPv4(i * 2)}}); err != nil {
			t.Fatal(err)
		}
	}
	if err := w.Abort(); err != nil {
		t.Fatal(err)
	}
	if stale.state.input4 != nil {
		t.Fatal("buffer survived abort")
	}
	b, err := w.BeginFirstSeenRefresh(2, nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := stale.FinishInput(); err == nil {
		t.Fatal("stale refresh reused later draft")
	}
	if err := b.AddRangesV4([]AddressRange4{{From: 1, To: 1}}); err != nil {
		t.Fatal(err)
	}
	done, err := b.FinishInput()
	if err != nil {
		t.Fatal(err)
	}
	if done.Report().AfterRangeRecordCount != 1 {
		t.Fatal(done.Report())
	}
	finishWorkflowCommit(t, done, "fresh draft")
}

func TestTimestampSortV6(t *testing.T) {
	requireLiveCreation(t)
	path := filepath.Join(t.TempDir(), "sorted.iprdb")
	if _, err := CreateLive(path, AddressFamilyIPv6, ValueKindDirect, StructureKindNone, ValueTagFirstSeen(), 4, nil, true); err != nil {
		t.Fatal(err)
	}
	w, err := OpenLiveWriter(path, DefaultBudget(), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer w.Close()
	rows := make([]AddressRange6, 4160)
	for i := range rows {
		n := uint64(len(rows) - i)
		rows[i] = AddressRange6{FromHi: n % 4, ToHi: n % 4, FromLo: n * 3, ToLo: n * 3}
	}
	token := NewCancellationToken()
	a, err := w.BeginFirstSeenRefresh(12, token)
	if err != nil {
		t.Fatal(err)
	}
	if err := a.AddRangesV6(rows); err != nil {
		t.Fatal(err)
	}
	token.Cancel()
	if _, err := a.FinishInput(); err == nil {
		t.Fatal("cancelled refresh finished")
	}
	b, err := w.BeginFirstSeenRefresh(13, nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := b.AddRangesV6(rows); err != nil {
		t.Fatal(err)
	}
	done, err := b.FinishInput()
	if err != nil {
		t.Fatal(err)
	}
	if done.Report().InputNormalizedIntervalCount != uint64(len(rows)) {
		t.Fatal(done.Report())
	}
	finishWorkflowCommit(t, done, "sorted v6")
}
