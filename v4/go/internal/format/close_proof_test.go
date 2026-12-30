package format_test

import (
	"bytes"
	"crypto/sha256"
	"os"
	"testing"

	"github.com/firehol/iprange/v4/go/internal/format"
	"github.com/firehol/iprange/v4/go/internal/mapping"
)

// Independent candidate decoder for Rust's cross_language_close_record.
func TestCloseProofInterop(t *testing.T) {
	path := os.Getenv("IPRANGE_CLOSE_PROOF_PATH")
	if path == "" {
		t.Skip("requires Rust parent")
	}
	m, err := mapping.OpenMutable(path, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := m.Close(); err != nil {
			t.Error(err)
		}
	}()
	if err := m.Remap(m.PhysicalSize()); err != nil {
		t.Fatal(err)
	}
	h, err := m.Page(0)
	if err != nil {
		t.Fatal(err)
	}
	if _, ok := format.ParseIdentity(h); !ok {
		t.Fatal("revised header was rejected")
	}
	if !validCloseExtension(h) || h[56] != 4 {
		t.Fatal("bad fixture")
	}
	limit := format.U64(h[72:])
	count := format.U32(h[268:])
	if limit < 2 || limit > m.Size()/format.PageSize || count < 3 || uint64(count) > limit-2 {
		t.Fatal("bad geometry")
	}
	digest := func() []byte {
		hash := sha256.New()
		n := format.U32(h[264:])
		for range count {
			if n < 2 || uint64(n) >= limit {
				t.Fatal("bad link")
			}
			p, err := m.Page(n)
			if err != nil {
				t.Fatal(err)
			}
			if string(p[:4]) != "IP4L" || !format.PageChecksumValid(p) || format.U64(p[8:]) != format.U64(h[48:]) {
				t.Fatal("bad changed page")
			}
			var number [4]byte
			format.PutU32(number[:], n)
			hash.Write(number[:])
			hash.Write(p)
			n = nextClosePage(p)
		}
		if n != 0 {
			t.Fatal("unterminated chain")
		}
		hash.Write(h[:252])
		hash.Write(h[256:272])
		return hash.Sum(nil)
	}
	if !bytes.Equal(h[272:304], digest()) {
		t.Fatal("wrong proof")
	}
	h[304] = 1
	format.PutU32(h[252:], format.MetaCRC32C(h))
	if validCloseExtension(h) {
		t.Fatal("accepted nonzero reserved byte")
	}
	h[304] = 0
	h[56] = 5
	copy(h[272:304], digest())
	format.PutU32(h[252:], format.MetaCRC32C(h))
	if err := m.SyncFile(); err != nil {
		t.Fatal(err)
	}
}

func validCloseExtension(h []byte) bool {
	if string(h[256:264]) != "IP4CLOSE" || format.MetaCRC32C(h) != format.U32(h[252:]) {
		return false
	}
	for _, b := range h[304:] {
		if b != 0 {
			return false
		}
	}
	return true
}

func nextClosePage(p []byte) uint32 {
	return uint32(p[5]) | uint32(p[6])<<8 | uint32(p[7])<<16 | uint32(p[19])<<24
}

func TestCloseLinkOrder(t *testing.T) {
	var p [20]byte
	p[5], p[6], p[7], p[18], p[19] = 1, 2, 3, 31, 4
	if nextClosePage(p[:]) != 0x04030201 {
		t.Fatal("bad link order")
	}
}

func TestOwnerCountProofAndCapacity(t *testing.T) {
	var proof format.CloseProof
	for i := 128; i > 0; i-- {
		if !proof.Counts.Set(uint32(i), 2) {
			t.Fatal(i)
		}
	}
	if proof.Counts.Set(129, 2) || !proof.Counts.Set(64, 0) || !proof.Counts.Set(129, 3) || proof.Counts.Get(65) != 2 {
		t.Fatal("capacity")
	}
	meta := format.Meta{ValueKind: format.ValueKindMembership, MembershipEntryCount: 128, MembershipIDLimit: 130, RangeRecordCount: 257, PageCount: 2}
	h := make([]byte, format.PageSize)
	if err := meta.EncodeClose(h, &proof); err != nil {
		t.Fatal(err)
	}
	if err := format.VerifyClose(h, nil, nil); err != nil {
		t.Fatal(err)
	}
	var counts format.OwnerCounts
	if err := counts.Read(h); err != nil || counts.Get(129) != 3 || counts.Get(64) != 0 {
		t.Fatal(err)
	}
	format.PutU64(h[312:], 5)
	format.PutU32(h[252:], format.MetaCRC32C(h))
	if format.VerifyClose(h, nil, nil) == nil {
		t.Fatal("altered count with repaired CRC")
	}
	format.PutU32(h[304:], 129)
	if counts.Read(h) == nil {
		t.Fatal("overlong table")
	}
}
