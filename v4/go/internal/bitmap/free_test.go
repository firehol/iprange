// Free bitmap tests across leaf and branch boundaries (Rust
// free_bitmap_tests.rs).

package bitmap

import (
	"bytes"
	"testing"

	"github.com/firehol/iprange/v4/go/internal/format"
	"github.com/firehol/iprange/v4/go/internal/tree"
)

type bitmapMemoryStore struct {
	txn       uint64
	pages     [][format.PageSize]byte
	discarded []uint32
	forbidden uint32
}

func newBitmapMemoryStore(txn uint64) *bitmapMemoryStore {
	return &bitmapMemoryStore{txn: txn, pages: make([][format.PageSize]byte, 2)}
}

func (m *bitmapMemoryStore) RequirePrivateBitmap(uint32, uint16) error { return nil }
func (m *bitmapMemoryStore) TargetTxn() uint64                         { return m.txn }
func (m *bitmapMemoryStore) PageLimit() uint64                         { return uint64(len(m.pages)) }

func (m *bitmapMemoryStore) pageView(pageNumber uint32) ([]byte, error) {
	if int(pageNumber) >= len(m.pages) {
		return nil, corrupt("test page is out of bounds")
	}
	return m.pages[pageNumber][:], nil
}

func (m *bitmapMemoryStore) Inspect(pageNumber uint32) ([]byte, error) {
	return m.pageView(pageNumber)
}

func (m *bitmapMemoryStore) Update(pageNumber uint32) ([]byte, uint32, error) {
	page, err := m.pageView(pageNumber)
	if err != nil {
		return nil, 0, err
	}
	return page, 0, nil
}

func (m *bitmapMemoryStore) FinishEdit(page []byte, tag uint32) error {
	return nil
}

func (m *bitmapMemoryStore) Allocate() (uint32, error) { return m.AllocateBitmapPage() }

func (m *bitmapMemoryStore) CopyPage(source, destination uint32) ([]byte, []byte, uint32, error) {
	src, err := m.pageView(source)
	if err != nil {
		return nil, nil, 0, err
	}
	dst, err := m.pageView(destination)
	if err != nil {
		return nil, nil, 0, err
	}
	return src, dst, 0, nil
}

func (m *bitmapMemoryStore) DiscardPrivate(pageNumber uint32) error {
	m.discarded = append(m.discarded, pageNumber)
	return nil
}

func (m *bitmapMemoryStore) AllocateBitmapPage() (uint32, error) {
	if uint64(len(m.pages)) >= 1<<32 {
		return 0, invalid("test page space exhausted")
	}
	pageNumber := uint32(len(m.pages))
	m.pages = append(m.pages, [format.PageSize]byte{})
	return pageNumber, nil
}

func (m *bitmapMemoryStore) AllocationForbidden(pageNumber uint32) bool {
	return pageNumber == m.forbidden
}

// sealCurrent stamps the checksum of every private draft page (Rust
// MemoryStore::seal_current).
func (m *bitmapMemoryStore) sealCurrent() error {
	for index := 2; index < len(m.pages); index++ {
		page := m.pages[index][:]
		if bytes.Equal(page[:4], format.PageMagic[:]) && format.U64(page[format.HeaderBorn:]) == m.txn {
			if err := format.SealPageChecksum(page); err != nil {
				return err
			}
		}
	}
	return nil
}

func TestPairsPrecedeIsolatedHolesAcrossSparseSubtrees(t *testing.T) {
	m := newBitmapMemoryStore(2)
	root := uint32(0)
	limit := uint64(9_000_000)
	for _, bit := range []uint32{8_500_000, 64, 32_001, 3, 32_000} {
		if err := SetFree(m, &root, limit, bit, tree.NewRetiredPages()); err != nil {
			t.Fatal(err)
		}
	}
	var selected []uint32
	for {
		page, ok, err := TakeFree(m, &root, limit, tree.NewRetiredPages(), &FreeCursor{Next: 0})
		if err != nil {
			t.Fatal(err)
		}
		if !ok {
			break
		}
		selected = append(selected, page)
	}
	want := []uint32{32_000, 3, 64, 32_001, 8_500_000}
	if len(selected) != len(want) {
		t.Fatalf("selected %v, want %v", selected, want)
	}
	for index := range want {
		if selected[index] != want[index] {
			t.Fatalf("selected %v, want %v", selected, want)
		}
	}
	if root != 0 {
		t.Fatalf("root after full drain is %d, want 0", root)
	}
	if len(m.discarded) == 0 {
		t.Fatal("full drain discarded no pages")
	}
}

func TestCommittedPathIsCopiedOnceAndChecksumChecked(t *testing.T) {
	m := newBitmapMemoryStore(2)
	root := uint32(0)
	if err := SetFree(m, &root, 100_000, 40_000, tree.NewRetiredPages()); err != nil {
		t.Fatal(err)
	}
	if err := m.sealCurrent(); err != nil {
		t.Fatal(err)
	}
	committed := make([][format.PageSize]byte, len(m.pages))
	copy(committed, m.pages)
	m.txn = 3

	retired := tree.NewRetiredPages()
	if err := SetFree(m, &root, 100_000, 40_001, retired); err != nil {
		t.Fatal(err)
	}
	if retired.Len() != 2 {
		t.Fatalf("cross-draft set_free retired %d pages, want 2", retired.Len())
	}
	for index := range committed {
		if committed[index] != m.pages[index] {
			t.Fatalf("committed page %d changed during the draft", index)
		}
	}

	second := tree.NewRetiredPages()
	if err := SetFree(m, &root, 100_000, 40_002, second); err != nil {
		t.Fatal(err)
	}
	if second.Len() != 0 {
		t.Fatalf("same-path set_free retired %v", second.Slice())
	}

	corruptStore := newBitmapMemoryStore(2)
	corruptRoot := uint32(0)
	if err := SetFree(corruptStore, &corruptRoot, 100, 50, tree.NewRetiredPages()); err != nil {
		t.Fatal(err)
	}
	if err := corruptStore.sealCurrent(); err != nil {
		t.Fatal(err)
	}
	corruptStore.pages[corruptRoot][100] ^= 1
	corruptStore.txn = 3
	if _, _, err := TakeFree(corruptStore, &corruptRoot, 100, tree.NewRetiredPages(), &FreeCursor{Next: 0}); err == nil {
		t.Fatal("corrupted committed bitmap body was accepted")
	}
}

func TestProtectedPageIsRejectedBeforeOverwrite(t *testing.T) {
	m := newBitmapMemoryStore(2)
	root := uint32(0)
	if err := SetFree(m, &root, 100, 50, tree.NewRetiredPages()); err != nil {
		t.Fatal(err)
	}
	m.forbidden = 50
	if _, _, err := TakeFree(m, &root, 100, tree.NewRetiredPages(), &FreeCursor{Next: 0}); err == nil {
		t.Fatal("protected page was allocated")
	}
}

func TestFreeBitGuardsRejectSelfAncestorAndLimit(t *testing.T) {
	store := newBitmapMemoryStore(2)
	ancestor := []freeFrame{{pageNumber: 7, childIndex: 0, level: 1}}
	if _, err := validateSelected(store, 4, nil, 9, 9); err == nil {
		t.Fatal("limit guard accepted the bitmap limit")
	}
	if _, err := validateSelected(store, 4, nil, 1, 100); err == nil {
		t.Fatal("limit guard accepted a meta page")
	}
	if _, err := validateSelected(store, 4, nil, 4, 100); err == nil {
		t.Fatal("self guard accepted the leaf page")
	}
	if _, err := validateSelected(store, 4, ancestor, 7, 100); err == nil {
		t.Fatal("ancestor guard accepted a path page")
	}
	got, err := validateSelected(store, 4, ancestor, 8, 100)
	if err != nil || got != 8 {
		t.Fatalf("unprotected page = %d %v, want 8", got, err)
	}
}

func TestFreeRunCrossesWordsAndRechecksContinuation(t *testing.T) {
	m := newBitmapMemoryStore(2)
	var root uint32
	for _, bit := range []uint32{12, 63, 64, 65, 81, 82, 32001, 32002} {
		if err := SetFree(m, &root, 64000, bit, tree.NewRetiredPages()); err != nil {
			t.Fatal(err)
		}
	}
	hint := uint32(0)
	for _, want := range []uint32{63, 64, 65, 81, 82, 32001, 32002, 12} {
		got, ok, err := TakeFree(m, &root, 64000, tree.NewRetiredPages(), &FreeCursor{Next: hint})
		if err != nil || !ok || got != want {
			t.Fatalf("want %d got %d ok=%v err=%v", want, got, ok, err)
		}
		hint = want + 1
	}
	if root != 0 {
		t.Fatal("empty leaf retained")
	}
}

func TestRunPreferenceChecksSkippedAndSelectedPages(t *testing.T) {
	for _, tc := range [][2]uint32{{12, 0}, {63, 0}, {64, 64}} {
		m := newBitmapMemoryStore(2)
		var root uint32
		for _, bit := range []uint32{12, 63, 64} {
			if err := SetFree(m, &root, 100, bit, tree.NewRetiredPages()); err != nil {
				t.Fatal(err)
			}
		}
		m.forbidden = tc[0]
		if _, _, err := TakeFree(m, &root, 100, tree.NewRetiredPages(), &FreeCursor{Next: tc[1]}); err == nil {
			t.Fatalf("protected page %d missed", tc[0])
		}
	}
}

func TestRunSearchCopiesOnlySelectedPath(t *testing.T) {
	m := newBitmapMemoryStore(2)
	var root uint32
	for _, bit := range []uint32{100, 8500000, 8500001, 8600000} {
		if err := SetFree(m, &root, 9000000, bit, tree.NewRetiredPages()); err != nil {
			t.Fatal(err)
		}
	}
	if err := m.sealCurrent(); err != nil {
		t.Fatal(err)
	}
	m.txn++
	before := len(m.pages)
	retired := tree.NewRetiredPages()
	for _, bit := range []uint32{100, 8500000} {
		m.forbidden = bit
		if _, _, err := TakeFree(m, &root, 9000000, retired, &FreeCursor{}); err == nil || len(m.pages) != before {
			t.Fatal("protected hole passed search")
		}
	}
	m.forbidden = 0
	var cursor FreeCursor
	for _, want := range []uint32{8500000, 8500001, 100, 8600000} {
		got, ok, err := TakeFree(m, &root, 9000000, retired, &cursor)
		if err != nil || !ok || got != want {
			t.Fatalf("got %d %v %v want %d", got, ok, err, want)
		}
		if want == 8500000 && retired.Len() != 3 {
			t.Fatal("copied skipped path")
		}
		if want == 100 && !cursor.isolated {
			t.Fatal("forgot isolated fallback")
		}
	}
}

func TestPendingRunAcrossMappedWord(t *testing.T) {
	m := newBitmapMemoryStore(2)
	var root uint32
	for _, bit := range []uint32{12, 64, 100, 101} {
		if err := SetFree(m, &root, 64000, bit, tree.NewRetiredPages()); err != nil {
			t.Fatal(err)
		}
	}
	if err := m.sealCurrent(); err != nil {
		t.Fatal(err)
	}
	m.txn++
	original := root
	var c FreeCursor
	if ok, err := c.Stage(m, root, 64000, 32001); ok || err != nil {
		t.Fatal(ok, err)
	}
	if _, err := c.Stage(m, root, 64000, 64); err == nil {
		t.Fatal("already free")
	}
	for _, bit := range []uint32{63, 65, 21, 22} {
		if ok, err := c.Stage(m, root, 64000, bit); !ok || err != nil {
			t.Fatal(ok, err)
		}
		if _, err := c.Stage(m, root, 64000, bit); err == nil {
			t.Fatal("duplicate")
		}
	}
	retired := tree.NewRetiredPages()
	for i, bit := range []uint32{21, 22, 63, 64, 65, 100, 101, 12} {
		got, ok, err := TakeFree(m, &root, 64000, retired, &c)
		if got != bit || !ok || err != nil {
			t.Fatal(got, ok, err)
		}
		if i < 3 && (root != original || retired.Len() != 0) {
			t.Fatal("copied cancelled leaf")
		}
	}
	if root != 0 || c.PopPending() != 0 {
		t.Fatal("incomplete drain")
	}
}

func TestPendingPairCannotHideProtectedMappedBit(t *testing.T) {
	m := newBitmapMemoryStore(2)
	var root uint32
	retired := tree.NewRetiredPages()
	if err := SetFree(m, &root, 100, 50, retired); err != nil {
		t.Fatal(err)
	}
	var c FreeCursor
	for _, bit := range []uint32{12, 13} {
		if ok, err := c.Stage(m, root, 100, bit); err != nil || !ok {
			t.Fatal(ok, err)
		}
	}
	m.forbidden = 50
	if _, _, err := TakeFree(m, &root, 100, retired, &c); err == nil {
		t.Fatal("protected mapped bit accepted")
	}
}

func TestShrinkAcrossLeafBoundary(t *testing.T) {
	m := newBitmapMemoryStore(2)
	var root uint32
	limit := uint64(LeafBits) + 1
	for _, bit := range []uint32{64, uint32(limit - 1)} {
		if err := SetFree(m, &root, limit, bit, tree.NewRetiredPages()); err != nil {
			t.Fatal(err)
		}
	}
	if err := m.sealCurrent(); err != nil {
		t.Fatal(err)
	}
	old := root
	m.txn++
	retired := tree.NewRetiredPages()
	if ok, err := TakeTail(m, &root, limit, retired); !ok || err != nil {
		t.Fatalf("tail %v %v", ok, err)
	}
	if err := LowerRoot(m, &root, limit, retired); err != nil {
		t.Fatal(err)
	}
	if ok, err := TakeTail(m, &root, limit-1, retired); ok || err != nil {
		t.Fatalf("occupied tail %v %v", ok, err)
	}
	if bit, ok, err := TakeFree(m, &root, limit-1, retired, &FreeCursor{}); bit != 64 || !ok || err != nil || root != 0 {
		t.Fatalf("survivor %d %v %v root %d", bit, ok, err, root)
	}
	if ok, err := TakeTail(m, &old, limit, tree.NewRetiredPages()); !ok || err != nil {
		t.Fatalf("old tail %v %v", ok, err)
	}
}
