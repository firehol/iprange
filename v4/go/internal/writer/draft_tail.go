package writer

import (
	"github.com/firehol/iprange/v4/go/internal/bitmap"
	"github.com/firehol/iprange/v4/go/internal/tree"
)

// The dirty chain can still pass through discarded suffix pages.
func (s *DraftStore) bitmapLimit() uint64 {
	if s.trimmingLimit != 0 {
		return s.trimmingLimit
	}
	return s.draft.meta.PageCount
}
func (s *DraftStore) takeLast(limit uint64) (bool, error) {
	m := &s.draft.meta
	for i, page := range m.AllocatorReserve {
		if uint64(page) == limit-1 {
			m.AllocatorReserve[i] = 0
			return true, nil
		}
	}
	var retired tree.RetiredPages
	ok, err := bitmap.TakeTail(s, &m.FreeBitmapRoot, limit, &retired)
	if err != nil || !ok {
		return false, err
	}
	return true, s.draft.allocatorRetired.Extend(retired.Slice())
}
func (s *DraftStore) trimFreeTail(check func() error) error {
	initial := s.draft.meta.PageCount
	for limit := initial; limit > 2; limit-- {
		if err := check(); err != nil {
			return err
		}
		ok, err := s.takeLast(limit)
		if err != nil || !ok {
			return err
		}
		if err = s.releasePrivatePages(check); err != nil {
			return err
		}
		if s.draft.meta.PageCount > initial {
			return s.restoreHoles(limit-1, initial, check)
		}
		var retired tree.RetiredPages
		if err = bitmap.LowerRoot(s, &s.draft.meta.FreeBitmapRoot, limit, &retired); err != nil {
			return err
		}
		s.trimmingLimit = limit - 1
		if err = s.draft.allocatorRetired.Extend(retired.Slice()); err != nil {
			return err
		}
		if s.draft.allocatorRetired.Len() != 0 || s.draft.privateHead != 0 {
			if err = s.releasePrivatePages(check); err != nil {
				return err
			}
			if s.draft.meta.PageCount > initial {
				return s.restoreHoles(limit-1, initial, check)
			}
		}
	}
	return nil
}

// A bitmap path copy can require growth, making the suffix interior again.
func (s *DraftStore) restoreHoles(from, to uint64, check func() error) error {
	for i := from; i < to; i++ {
		if err := check(); err != nil {
			return err
		}
		if err := s.freeOne(uint32(i)); err != nil {
			return err
		}
	}
	if err := s.releasePrivatePages(check); err != nil {
		return err
	}
	return s.ensureBitmapShape(check)
}
