// Copy-on-write free-page bitmap mutation (Rust free_bitmap.rs +
// free_bitmap/mutation.rs). This is the allocation core's free-page
// authority: a hierarchical bitmap of allocatable page numbers over the
// draft store, with COW descent that privatizes committed pages.

package bitmap

import (
	"github.com/firehol/iprange/v4/go/internal/format"
	"github.com/firehol/iprange/v4/go/internal/tree"
	"github.com/firehol/iprange/v4/go/internal/work"
)

// BitmapStore is the draft store surface the free bitmap needs beyond the
// tree Store: bitmap-page allocation and the protected-page predicate
// (Rust free_bitmap::BitmapStore).
type BitmapStore interface {
	tree.Store
	AllocateBitmapPage() (uint32, error)
	RequirePrivateBitmap(uint32, uint16) error
	AllocationForbidden(pageNumber uint32) bool
}

type freeFrame struct {
	pageNumber uint32
	childIndex int
	level      uint16
}

type freeCursor struct {
	pageNumber uint32
	header     Header
}

// SetFree marks one page free in the bitmap, growing the tree as needed
// (Rust free_bitmap::set_free).
func SetFree(store BitmapStore, root *uint32, limit uint64, bit uint32, retired *tree.RetiredPages) error {
	if err := requireFreeBit(limit, bit); err != nil {
		return err
	}
	required, err := RequiredLevel(limit)
	if err != nil {
		return err
	}
	if *root == 0 {
		pageNumber, err := newSubtree(store, required, bit)
		if err != nil {
			return err
		}
		*root = pageNumber
		return nil
	}
	if err := growRoot(store, root, required); err != nil {
		return err
	}
	cursor, err := touchCursor(store, *root, required, retired)
	if err != nil {
		return err
	}
	*root = cursor.pageNumber
	return insertFree(store, cursor, bit, retired)
}

func insertFree(store BitmapStore, cursor *freeCursor, bit uint32, retired *tree.RetiredPages) error {
	for cursor.header.Level > 0 {
		next, descended, err := descendForInsert(store, cursor, bit, retired)
		if err != nil {
			return err
		}
		if !descended {
			return nil
		}
		cursor = next
	}
	return markLeafFree(store, cursor, bit)
}

func descendForInsert(store BitmapStore, cursor *freeCursor, bit uint32, retired *tree.RetiredPages) (*freeCursor, bool, error) {
	index, err := ChildIndex(bit, cursor.header.Level)
	if err != nil {
		return nil, false, err
	}
	limit := store.PageLimit()
	page, err := store.Inspect(cursor.pageNumber)
	if err != nil {
		return nil, false, err
	}
	child, err := CheckedBranchChild(page, cursor.header, index, limit)
	if err != nil {
		return nil, false, err
	}
	if child == 0 {
		subtree, err := newSubtree(store, cursor.header.Level-1, bit)
		if err != nil {
			return nil, false, err
		}
		if err := replaceChild(store, cursor.pageNumber, cursor.header, index, subtree); err != nil {
			return nil, false, err
		}
		return nil, false, nil
	}
	next, err := touchCursor(store, child, cursor.header.Level-1, retired)
	if err != nil {
		return nil, false, err
	}
	if next.pageNumber != child {
		if err := replaceChild(store, cursor.pageNumber, cursor.header, index, next.pageNumber); err != nil {
			return nil, false, err
		}
	}
	return next, true, nil
}

func replaceChild(store BitmapStore, pageNumber uint32, header Header, index int, child uint32) error {
	page, tag, err := store.Update(pageNumber)
	if err != nil {
		return err
	}
	if _, err := ReplaceBranchChild(page, header, index, child, child != 0); err != nil {
		return err
	}
	return store.FinishEdit(page, tag)
}

func markLeafFree(store BitmapStore, cursor *freeCursor, bit uint32) error {
	wordIndex := LeafWordIndex(bit)
	mask := uint64(1) << (uint64(bit) % 64)
	page, tag, err := store.Update(cursor.pageNumber)
	if err != nil {
		return err
	}
	word, err := LeafWord(page, wordIndex)
	if err != nil {
		return err
	}
	if word&mask != 0 {
		return corrupt("page is already free")
	}
	if err := SetLeafWord(page, wordIndex, word|mask); err != nil {
		return err
	}
	count := cursor.header.ItemCount
	if word == 0 {
		count++
	}
	format.PutU16(page[format.HeaderCount:], uint16(count))
	work.BytesMoved(2) // Rust free_bitmap: page.put_u16 count
	return store.FinishEdit(page, tag)
}

// FreeCursor belongs to one draft and is reset whenever a bit becomes free.
type FreeCursor struct {
	Next     uint32
	isolated bool
	pending  [32]uint32
}

func (c *FreeCursor) ResetSearch() { c.Next = 0; c.isolated = false }

func (c *FreeCursor) PopPending() uint32 {
	for i, v := range c.pending {
		if v != 0 {
			c.pending[i] = 0
			return v
		}
	}
	return 0
}

// Stage records safe retirements only when the leaf is already reachable.
func (c *FreeCursor) Stage(store BitmapStore, root uint32, limit uint64, bit uint32) (bool, error) {
	if err := requireFreeBit(limit, bit); err != nil {
		return false, err
	}
	level, err := RequiredLevel(limit)
	if err != nil {
		return false, err
	}
	for root != 0 {
		if root == bit {
			return false, corrupt("retired page names bitmap path")
		}
		page, err := store.Inspect(root)
		if err != nil {
			return false, err
		}
		header, err := checkedFreePage(store, page, root, level)
		if err != nil {
			return false, err
		}
		if level == 0 {
			word, err := LeafWord(page, LeafWordIndex(bit))
			if err != nil {
				return false, err
			}
			if word&(1<<(bit%64)) != 0 {
				return false, corrupt("retired page is already free")
			}
			slot := -1
			for i, v := range c.pending {
				if v == bit {
					return false, corrupt("duplicate reclaimed page")
				}
				if v == 0 && slot < 0 {
					slot = i
				}
			}
			if slot < 0 {
				return false, corrupt("reclamation exceeds selection")
			}
			c.pending[slot] = bit
			c.ResetSearch()
			return true, nil
		}
		index, err := ChildIndex(bit, level)
		if err != nil {
			return false, err
		}
		root, err = CheckedBranchChild(page, header, index, limit)
		if err != nil {
			return false, err
		}
		level--
	}
	return false, nil
}

// TakeFree chooses a run before isolated holes without copying skipped paths.
func TakeFree(store BitmapStore, root *uint32, limit uint64, retired *tree.RetiredPages, cursor *FreeCursor) (uint32, bool, error) {
	if *root == 0 {
		return 0, false, nil
	}
	level, err := RequiredLevel(limit)
	if err != nil {
		return 0, false, err
	}
	selected, err := choosePage(store, *root, level, limit, cursor, false)
	if err != nil {
		return 0, false, err
	}
	if selected == 0 {
		return 0, false, corrupt("empty free tree")
	}
	for i, v := range cursor.pending {
		if v == selected {
			cursor.pending[i] = 0
			cursor.Next = selected + 1
			return selected, true, nil
		}
	}
	// Fold additions before removing the last mapped bit can prune the leaf.
	for i, v := range cursor.pending {
		if v != 0 && uint64(v)/LeafBits == uint64(selected)/LeafBits {
			cursor.pending[i] = 0
			if err := SetFree(store, root, limit, v, retired); err != nil {
				return 0, false, err
			}
		}
	}
	page, err := takeSelected(store, root, limit, retired, selected)
	if err != nil {
		return 0, false, err
	}
	cursor.Next = page + 1
	return page, true, nil
}

type freeSearch struct {
	pending           *[32]uint32
	limit             uint64
	next, first       uint32
	isolated, reserve bool
	path              [MaxLevel + 1]freeFrame
}

func choosePage(store BitmapStore, root uint32, level uint16, limit uint64, cursor *FreeCursor, reserve bool) (uint32, error) {
	search := freeSearch{pending: &cursor.pending, limit: limit, next: cursor.Next, reserve: reserve, isolated: cursor.isolated}
	if cursor.isolated {
		search.next = 0
	}
	selected, err := search.visit(store, root, level, 0, 0)
	if err != nil || selected != 0 {
		return selected, err
	}
	cursor.isolated = true
	if search.next == 0 || reserve {
		return search.first, nil
	}
	search.next = 0
	search.isolated = true
	return search.visit(store, root, level, 0, 0)
}

func checkedFreePage(store BitmapStore, page []byte, number uint32, level uint16) (Header, error) {
	private := format.U64(page[format.HeaderBorn:]) == store.TargetTxn()
	if private {
		if err := store.RequirePrivateBitmap(number, level); err != nil {
			return Header{}, err
		}
	}
	header, err := InspectHeader(page, store.TargetTxn(), KindFree, &level)
	if err != nil {
		return Header{}, err
	}
	if !private {
		if !format.PageChecksumValid(page) {
			return Header{}, corrupt("free bitmap checksum is invalid")
		}
		if err := validateBody(page, header); err != nil {
			return Header{}, err
		}
	}
	return header, nil
}

func (s *freeSearch) visit(store BitmapStore, number uint32, level uint16, base uint64, depth int) (uint32, error) {
	page, err := store.Inspect(number)
	if err != nil {
		return 0, err
	}
	private := format.U64(page[format.HeaderBorn:]) == store.TargetTxn()
	if s.reserve && !private {
		return 0, nil
	}
	header, err := checkedFreePage(store, page, number, level)
	if err != nil {
		return 0, err
	}
	if level == 0 {
		return s.candidate(store, page, number, header, base, depth)
	}
	// Removing pages cannot introduce an earlier pair. A free resets next.
	start := 0
	if !s.reserve && uint64(s.next) > base {
		start, err = ChildIndex(s.next, level)
		if err != nil {
			return 0, err
		}
	}
	for {
		index, found, err := FirstSummary(page, start)
		if err != nil {
			return 0, err
		}
		if !found {
			if start == 0 {
				return 0, corrupt("free summary is empty")
			}
			return 0, nil
		}
		child, err := CheckedBranchChild(page, header, index, store.PageLimit())
		if err != nil {
			return 0, err
		}
		if child == 0 {
			return 0, corrupt("free summary names an absent child")
		}
		s.path[depth] = freeFrame{pageNumber: number, childIndex: index, level: level}
		offset, err := addChildBase(base, level, index)
		if err != nil {
			return 0, err
		}
		selected, err := s.visit(store, child, level-1, offset, depth+1)
		if err != nil || selected != 0 {
			return selected, err
		}
		start = index + 1
	}
}

func (s *freeSearch) candidate(store BitmapStore, page []byte, number uint32, header Header, base uint64, depth int) (uint32, error) {
	index, word, err := FirstLeafWord(page)
	if err != nil {
		return 0, err
	}
	if word == 0 {
		return 0, corrupt("free leaf is empty")
	}
	if s.reserve && header.ItemCount == 1 && word&(word-1) == 0 {
		return 0, nil
	}
	mappedLow := index*64 + trailingZeros(word)
	low := mappedLow
	pair := -1
	for _, bit := range s.pending {
		at := uint64(bit) - base
		if bit == 0 || at >= LeafBits {
			continue
		}
		low = min(low, int(at))
		present := func(i uint64) bool {
			word, _ := LeafWord(page, int(i/64))
			if word&(1<<(i%64)) != 0 {
				return true
			}
			for _, v := range s.pending {
				if uint64(v) == base+i {
					return true
				}
			}
			return false
		}
		start := int(at)
		if bit != s.next {
			if at > 0 && present(at-1) {
				start--
			} else if at+1 >= LeafBits || !present(at+1) {
				continue
			}
		}
		if pair < 0 || start < pair {
			pair = start
		}
	}
	if low != mappedLow {
		if _, err := validateSelected(store, number, s.path[:depth], base+uint64(mappedLow), s.limit); err != nil {
			return 0, err
		}
	}
	first, err := validateSelected(store, number, s.path[:depth], base+uint64(low), s.limit)
	if err != nil {
		return 0, err
	}
	if s.isolated {
		return first, nil
	}
	if s.first == 0 {
		s.first = first
	}
	offset, err := preferredOffset(page, low, uint64(s.next)-base, s.reserve)
	if pair >= 0 && (offset < 0 || pair < offset) {
		offset = pair
	}
	if err != nil || offset < 0 {
		return 0, err
	}
	return validateSelected(store, number, s.path[:depth], base+uint64(offset), s.limit)
}

func takeSelected(store BitmapStore, root *uint32, limit uint64, retired *tree.RetiredPages, next uint32) (uint32, error) {
	required, err := RequiredLevel(limit)
	if err != nil {
		return 0, err
	}
	cursor, err := touchChecked(store, *root, required, retired)
	if err != nil {
		return 0, err
	}
	*root = cursor.pageNumber
	var path [MaxLevel + 1]freeFrame
	leaf, depth, base, err := descendSelected(store, cursor, retired, &path, next)
	if err != nil {
		return 0, err
	}
	selected, wordIndex, word, bitInWord, err := selectFreeLeaf(store, leaf, path[:depth], base, limit, next, retired)
	if err != nil {
		return 0, err
	}
	nonempty, err := clearLeafBit(store, leaf, wordIndex, word, bitInWord)
	if err != nil {
		return 0, err
	}
	if !nonempty {
		if err := pruneEmptyPath(store, root, path[:depth], depth); err != nil {
			return 0, err
		}
	}
	return selected, nil
}

func descendSelected(store BitmapStore, cursor *freeCursor, retired *tree.RetiredPages, path *[MaxLevel + 1]freeFrame, selected uint32) (*freeCursor, int, uint64, error) {
	depth := 0
	base := uint64(0)
	for cursor.header.Level > 0 {
		index, err := ChildIndex(selected, cursor.header.Level)
		if err != nil {
			return nil, 0, 0, err
		}
		path[depth] = freeFrame{pageNumber: cursor.pageNumber, childIndex: index, level: cursor.header.Level}
		offset, err := addChildBase(base, cursor.header.Level, index)
		if err != nil {
			return nil, 0, 0, err
		}
		base = offset
		limit := store.PageLimit()
		branchPage, err := store.Inspect(cursor.pageNumber)
		if err != nil {
			return nil, 0, 0, err
		}
		child, err := CheckedBranchChild(branchPage, cursor.header, index, limit)
		if err != nil {
			return nil, 0, 0, err
		}
		if child == 0 {
			return nil, 0, 0, corrupt("free summary names an absent child")
		}
		next, err := touchChecked(store, child, cursor.header.Level-1, retired)
		if err != nil {
			return nil, 0, 0, err
		}
		if next.pageNumber != child {
			if err := replaceChild(store, cursor.pageNumber, cursor.header, index, next.pageNumber); err != nil {
				return nil, 0, 0, err
			}
		}
		cursor = next
		depth++
	}
	return cursor, depth, base, nil
}

func addChildBase(base uint64, level uint16, index int) (uint64, error) {
	coverage, err := Coverage(level - 1)
	if err != nil {
		return 0, err
	}
	return base + coverage*uint64(index), nil
}

func selectFreeLeaf(store BitmapStore, leaf *freeCursor, path []freeFrame, base uint64, limit uint64, next uint32, retired *tree.RetiredPages) (uint32, int, uint64, uint64, error) {
	page, err := store.Inspect(leaf.pageNumber)
	if err != nil {
		return 0, 0, 0, 0, err
	}
	wordIndex, word, err := FirstLeafWord(page)
	if err != nil {
		return 0, 0, 0, 0, err
	}
	if word == 0 {
		return 0, 0, 0, 0, corrupt("free leaf is empty")
	}
	lowest := wordIndex*64 + int(trailingZeros(word))
	check := func(offset int) (uint32, error) {
		selected, err := validateSelected(store, leaf.pageNumber, path, base+uint64(offset), limit)
		if err != nil {
			return 0, err
		}
		for _, old := range retired.Slice() {
			if old == selected {
				return 0, corrupt("free bit names the original bitmap path")
			}
		}
		return selected, nil
	}
	selected, err := check(lowest)
	if err != nil {
		return 0, 0, 0, 0, err
	}
	offset := LeafWordIndex(next)*64 + int(next%64)
	if offset != lowest {
		selected, err = check(offset)
		if err != nil {
			return 0, 0, 0, 0, err
		}
		wordIndex = offset / 64
		word, err = LeafWord(page, wordIndex)
		if err != nil {
			return 0, 0, 0, 0, err
		}
	}
	if selected != next || word&(1<<(offset%64)) == 0 {
		return 0, 0, 0, 0, corrupt("selected free bit disappeared")
	}
	return selected, wordIndex, word, uint64(offset % 64), nil
}

// A hint never reserves space. Recheck it against the current private leaf.
func preferredOffset(page []byte, lowest int, hint uint64, reserve bool) (int, error) {
	if hint < LeafWords*64 && hint >= uint64(lowest) {
		word, err := LeafWord(page, int(hint/64))
		if err != nil {
			return 0, err
		}
		if word&(1<<(hint%64)) != 0 {
			return int(hint), nil
		}
	}
	if !reserve && hint < LeafWords*64 && hint > uint64(lowest) {
		lowest = int(hint)
	}
	previousHigh := false
	for index := lowest / 64; index < LeafWords; index++ {
		word, err := LeafWord(page, index)
		if err != nil {
			return 0, err
		}
		if previousHigh && word&1 != 0 {
			return index*64 - 1, nil
		}
		if pairs := word & (word >> 1); pairs != 0 {
			return index*64 + int(trailingZeros(pairs)), nil
		}
		previousHigh = word>>63 != 0
	}
	return -1, nil
}

func validateSelected(store BitmapStore, leafPage uint32, path []freeFrame, selected uint64, limit uint64) (uint32, error) {
	if selected < 2 || selected >= limit || selected >= 1<<32 {
		return 0, corrupt("free bit is outside allocatable bounds")
	}
	selected32 := uint32(selected)
	protects := store.AllocationForbidden(selected32)
	if !protects {
		for _, frame := range path {
			if frame.pageNumber == selected32 {
				protects = true
				break
			}
		}
	}
	if selected32 == leafPage || protects {
		return 0, corrupt("free bit names protected allocator state")
	}
	return selected32, nil
}

// clearLeafBit clears one bit of the private leaf and reports whether the
// leaf still has set bits. An emptied leaf is discarded (Rust
// take_from_nonempty + clear_leaf_bit).
func clearLeafBit(store BitmapStore, leaf *freeCursor, wordIndex int, word uint64, bitInWord uint64) (bool, error) {
	next := word &^ (uint64(1) << bitInWord)
	page, tag, err := store.Update(leaf.pageNumber)
	if err != nil {
		return false, err
	}
	if err := SetLeafWord(page, wordIndex, next); err != nil {
		return false, err
	}
	count := leaf.header.ItemCount
	if next == 0 {
		count--
	}
	if count < 0 {
		return false, corrupt("free bitmap leaf count underflows")
	}
	format.PutU16(page[format.HeaderCount:], uint16(count))
	work.BytesMoved(2) // Rust free_bitmap: page.put_u16 count
	nonempty := count != 0
	if err := store.FinishEdit(page, tag); err != nil {
		return false, err
	}
	if !nonempty {
		if err := store.DiscardPrivate(leaf.pageNumber); err != nil {
			return false, err
		}
	}
	return nonempty, nil
}

func pruneEmptyPath(store BitmapStore, root *uint32, path []freeFrame, depth int) error {
	for depth > 0 {
		depth--
		nonempty, err := pruneParent(store, path[depth])
		if err != nil {
			return err
		}
		if nonempty {
			return nil
		}
	}
	*root = 0
	return nil
}

func pruneParent(store BitmapStore, frame freeFrame) (bool, error) {
	targetTxn := store.TargetTxn()
	page, tag, err := store.Update(frame.pageNumber)
	if err != nil {
		return false, err
	}
	header, err := InspectHeader(page, targetTxn, KindFree, &frame.level)
	if err != nil {
		return false, err
	}
	count, err := ReplaceBranchChild(page, header, frame.childIndex, 0, false)
	if err != nil {
		return false, err
	}
	nonempty := count != 0
	if err := store.FinishEdit(page, tag); err != nil {
		return false, err
	}
	if nonempty {
		return true, nil
	}
	if err := store.DiscardPrivate(frame.pageNumber); err != nil {
		return false, err
	}
	return false, nil
}

// EnsureLevel grows the free bitmap root until it covers the page limit
// (Rust free_bitmap::ensure_level).
func EnsureLevel(store BitmapStore, root *uint32, limit uint64) error {
	if *root == 0 {
		return nil
	}
	for {
		effective := limit
		if store.PageLimit() > effective {
			effective = store.PageLimit()
		}
		required, err := RequiredLevel(effective)
		if err != nil {
			return err
		}
		before := store.PageLimit()
		if err := growRoot(store, root, required); err != nil {
			return err
		}
		if store.PageLimit() == before {
			return nil
		}
	}
}

// validateBody verifies the reserved tail, the first set entry, and the
// header count against the body of one committed free bitmap page (Rust
// free_bitmap.rs validate_body).
func validateBody(page []byte, header Header) error {
	if header.Level == 0 {
		if !ReservedZero(page, header.Level) {
			return corrupt("free bitmap leaf is invalid")
		}
		if _, word, err := FirstLeafWord(page); err != nil {
			return err
		} else if word == 0 {
			return corrupt("free bitmap leaf is invalid")
		}
		count, err := NonzeroLeafWords(page)
		if err != nil {
			return err
		}
		if count != header.ItemCount {
			return corrupt("free bitmap leaf is invalid")
		}
		return nil
	}
	if !ReservedZero(page, header.Level) {
		return corrupt("free bitmap branch is invalid")
	}
	if _, found, err := FirstSummary(page, 0); err != nil {
		return err
	} else if !found {
		return corrupt("free bitmap branch is invalid")
	}
	count, err := NonzeroChildren(page)
	if err != nil {
		return err
	}
	if count != header.ItemCount {
		return corrupt("free bitmap branch is invalid")
	}
	return nil
}

func touchCursor(store BitmapStore, pageNumber uint32, expectedLevel uint16, retired *tree.RetiredPages) (*freeCursor, error) {
	return touchImpl(store, pageNumber, expectedLevel, retired, true)
}

// Selection verified the full path immediately before this descent.
func touchChecked(store BitmapStore, pageNumber uint32, expectedLevel uint16, retired *tree.RetiredPages) (*freeCursor, error) {
	return touchImpl(store, pageNumber, expectedLevel, retired, false)
}

func touchImpl(store BitmapStore, pageNumber uint32, expectedLevel uint16, retired *tree.RetiredPages, verify bool) (*freeCursor, error) {
	targetTxn := store.TargetTxn()
	page, err := store.Inspect(pageNumber)
	if err != nil {
		return nil, err
	}
	born := format.U64(page[format.HeaderBorn:])
	header, err := InspectHeader(page, targetTxn, KindFree, &expectedLevel)
	if err != nil {
		return nil, err
	}
	if verify && born != targetTxn {
		if !format.PageChecksumValid(page) {
			return nil, corrupt("free bitmap checksum is invalid")
		}
		if err := validateBody(page, header); err != nil {
			return nil, err
		}
	}
	private := born == targetTxn
	if private {
		if err := store.RequirePrivateBitmap(pageNumber, expectedLevel); err != nil {
			return nil, err
		}
		return &freeCursor{pageNumber: pageNumber, header: header}, nil
	}
	privatePage, err := store.AllocateBitmapPage()
	if err != nil {
		return nil, err
	}
	if err := tree.CopyForCow(store, pageNumber, privatePage); err != nil {
		return nil, err
	}
	if err := retired.Push(pageNumber); err != nil {
		return nil, err
	}
	return &freeCursor{pageNumber: privatePage, header: header}, nil
}

func growRoot(store BitmapStore, root *uint32, required uint16) error {
	targetTxn := store.TargetTxn()
	page, err := store.Inspect(*root)
	if err != nil {
		return err
	}
	header, err := InspectHeader(page, targetTxn, KindFree, nil)
	if err != nil {
		return err
	}
	level := header.Level
	if level > required {
		return corrupt("free bitmap root level is too high")
	}
	for level < required {
		parent, err := store.AllocateBitmapPage()
		if err != nil {
			return err
		}
		child := *root
		nextLevel := level + 1
		page, tag, err := store.Update(parent)
		if err != nil {
			return err
		}
		Initialize(page, targetTxn, nextLevel, KindFree)
		if _, err := ReplaceBranchChild(page, Header{Level: nextLevel}, 0, child, true); err != nil {
			return err
		}
		if err := store.FinishEdit(page, tag); err != nil {
			return err
		}
		*root = parent
		level = nextLevel
	}
	return nil
}

func newSubtree(store BitmapStore, level uint16, bit uint32) (uint32, error) {
	if level == 0 {
		pageNumber, err := store.AllocateBitmapPage()
		if err != nil {
			return 0, err
		}
		txn := store.TargetTxn()
		wordIndex := LeafWordIndex(bit)
		page, tag, err := store.Update(pageNumber)
		if err != nil {
			return 0, err
		}
		Initialize(page, txn, 0, KindFree)
		if err := SetLeafWord(page, wordIndex, uint64(1)<<(uint64(bit)%64)); err != nil {
			return 0, err
		}
		format.PutU16(page[format.HeaderCount:], 1)
		work.BytesMoved(2) // Rust free_bitmap: page.put_u16 count
		if err := store.FinishEdit(page, tag); err != nil {
			return 0, err
		}
		return pageNumber, nil
	}
	child, err := newSubtree(store, level-1, bit)
	if err != nil {
		return 0, err
	}
	pageNumber, err := store.AllocateBitmapPage()
	if err != nil {
		return 0, err
	}
	txn := store.TargetTxn()
	index, err := ChildIndex(bit, level)
	if err != nil {
		return 0, err
	}
	page, tag, err := store.Update(pageNumber)
	if err != nil {
		return 0, err
	}
	Initialize(page, txn, level, KindFree)
	if _, err := ReplaceBranchChild(page, Header{Level: level}, index, child, true); err != nil {
		return 0, err
	}
	if err := store.FinishEdit(page, tag); err != nil {
		return 0, err
	}
	return pageNumber, nil
}

func requireFreeBit(limit uint64, bit uint32) error {
	if _, err := RequiredLevel(limit); err != nil {
		return err
	}
	if bit < 2 || uint64(bit) >= limit {
		return invalid("free page is outside the bitmap limit")
	}
	return nil
}

// TakeReserve moves a hole without copying any part of the path or pruning a leaf.
func TakeReserve(store BitmapStore, root uint32, limit uint64, next uint32) (uint32, bool, error) {
	if root == 0 {
		return 0, false, nil
	}
	level, err := RequiredLevel(limit)
	if err != nil {
		return 0, false, err
	}
	candidate, err := choosePage(store, root, level, limit, &FreeCursor{Next: next}, true)
	if err != nil || candidate == 0 {
		return 0, false, err
	}
	var retired tree.RetiredPages
	unchanged := root
	selected, err := takeSelected(store, &unchanged, limit, &retired, candidate)
	if err != nil {
		return 0, false, err
	}
	if unchanged != root || retired.Len() != 0 {
		return 0, false, corrupt("reserve changed bitmap path")
	}
	return selected, true, nil
}
