// Only value-free timestamp coverage may reorder records.
package iprangedb

import (
	"cmp"
	"container/heap"
	"slices"
	"strconv"

	"github.com/firehol/iprange/v4/go/internal/writer"
)

const timestampSample = 32
const timestampRun = 4096

type timestampInput[T AddressRange4 | AddressRange6] struct {
	sample    [timestampSample]T
	count     int
	streaming bool
	rows      []T
	budget    uint64
	width     uint64
	value     uint32
}

func compareStart4(a, b AddressRange4) int { return cmp.Compare(a.From, b.From) }
func compareStart6(a, b AddressRange6) int {
	if c := cmp.Compare(a.FromHi, b.FromHi); c != 0 {
		return c
	}
	return cmp.Compare(a.FromLo, b.FromLo)
}

func (s *directWorkflowState) emit4(edit *writer.WriterEdit, r AddressRange4, value uint32) error {
	if s.coverage.IsGeneral() {
		_, err := edit.AssignV4(uint32(r.From), uint32(r.To), value)
		return err
	}
	return edit.AddPrivateConstantRangeV4(uint32(r.From), uint32(r.To), value, s.coverage)
}

func (s *directWorkflowState) emit6(edit *writer.WriterEdit, r AddressRange6, value uint32) error {
	if s.coverage.IsGeneral() {
		_, err := edit.AssignV6(r.FromHi, r.FromLo, r.ToHi, r.ToLo, value)
		return err
	}
	return edit.AddPrivateConstantRangeV6(r.FromHi, r.FromLo, r.ToHi, r.ToLo, value, s.coverage)
}

type timestampEmit[T any] func(*writer.WriterEdit, T, uint32) error

func (in *timestampInput[T]) grow(token *CancellationToken) (bool, error) {
	old := cap(in.rows)
	if old > int(^uint(0)>>1)/2 {
		return false, nil
	}
	n := max(timestampSample, 2*old)
	// Both slices are live while copying. Keep the locator allowance separate.
	if uint64(n)+uint64(old) > in.budget/in.width {
		return false, nil
	}
	next := make([]T, len(in.rows), n)
	for i := 0; i < len(in.rows); i += timestampRun {
		if err := token.check(); err != nil {
			return false, err
		}
		copy(next[i:], in.rows[i:min(i+timestampRun, len(in.rows))])
	}
	in.rows = next
	return true, nil
}

func (in *timestampInput[T]) push(edit *writer.WriterEdit, r T, value uint32, token *CancellationToken, compare func(T, T) int, emit timestampEmit[T]) error {
	if in.streaming {
		return emit(edit, r, value)
	}
	in.value = value
	if in.count < timestampSample {
		in.sample[in.count] = r
		in.count++
		if in.count < timestampSample {
			return nil
		}
		buffer := false
		if !slices.IsSortedFunc(in.sample[:], compare) {
			var err error
			buffer, err = in.grow(token)
			if err != nil {
				return err
			}
		}
		if !buffer {
			in.streaming = true
			return in.flushSample(edit, emit)
		}
		in.rows = append(in.rows, in.sample[:]...)
		return nil
	}
	if len(in.rows) == cap(in.rows) {
		grown, err := in.grow(token)
		if err != nil {
			return err
		}
		if grown {
			in.rows = append(in.rows, r)
			return nil
		}
		in.streaming = true
		if err := in.replay(edit, token, nil, emit); err != nil {
			return err
		}
		return emit(edit, r, value)
	}
	in.rows = append(in.rows, r)
	return nil
}

func (in *timestampInput[T]) flushSample(edit *writer.WriterEdit, emit timestampEmit[T]) error {
	for _, r := range in.sample[:in.count] {
		if err := emit(edit, r, in.value); err != nil {
			return err
		}
	}
	return nil
}

func (in *timestampInput[T]) finish(edit *writer.WriterEdit, token *CancellationToken, compare func(T, T) int, emit timestampEmit[T]) error {
	if in.streaming {
		return nil
	}
	if in.count < timestampSample {
		return in.flushSample(edit, emit)
	}
	return in.replay(edit, token, compare, emit)
}

// One offset per sorted run. Advance the winning offset in place.
type timestampHeads[T any] struct {
	rows    []T
	indexes []int
	compare func(T, T) int
}

func (h *timestampHeads[T]) Len() int { return len(h.indexes) }
func (h *timestampHeads[T]) Less(i, j int) bool {
	return h.compare(h.rows[h.indexes[i]], h.rows[h.indexes[j]]) < 0
}
func (h *timestampHeads[T]) Swap(i, j int) { h.indexes[i], h.indexes[j] = h.indexes[j], h.indexes[i] }
func (h *timestampHeads[T]) Push(any)      { panic("timestamp runs are fixed") }
func (h *timestampHeads[T]) Pop() any      { h.indexes = h.indexes[:h.Len()-1]; return nil }

func (in *timestampInput[T]) replay(edit *writer.WriterEdit, token *CancellationToken, compare func(T, T) int, emit timestampEmit[T]) error {
	rows := in.rows
	in.rows = nil
	runs := 1 + (len(rows)-1)/timestampRun
	remaining := in.budget - uint64(cap(rows))*in.width
	if compare == nil || uint64(runs) > remaining/(strconv.IntSize/8) {
		for i, r := range rows {
			if i%timestampRun == 0 {
				if err := token.check(); err != nil {
					return err
				}
			}
			if err := emit(edit, r, in.value); err != nil {
				return err
			}
		}
		return nil
	}
	h := timestampHeads[T]{rows: rows, indexes: make([]int, 0, runs), compare: compare}
	for j := 0; j < runs; j++ {
		if err := token.check(); err != nil {
			return err
		}
		start := j * timestampRun
		h.indexes = append(h.indexes, start)
		slices.SortFunc(rows[start:min(start+timestampRun, len(rows))], compare)
		heap.Fix(&h, j)
	}

	for emitted := 0; h.Len() > 0; emitted++ {
		if emitted%timestampRun == 0 {
			if err := token.check(); err != nil {
				return err
			}
		}
		i := h.indexes[0]
		if err := emit(edit, rows[i], in.value); err != nil {
			return err
		}
		if i+1 == len(rows) || (i+1)%timestampRun == 0 {
			heap.Pop(&h)
		} else {
			h.indexes[0]++
			heap.Fix(&h, 0)
		}
	}
	return nil
}

func (s *directWorkflowState) releaseTimestamp() {
	s.input4 = nil
	s.input6 = nil
}
