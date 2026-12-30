package format

import (
	"bytes"
	"crypto/sha256"
	"hash"
)

const closeMarker = "IP4CLOSE"
const linkedMagic = "IP4L"

func HasPageMagic(p []byte) bool {
	return len(p) >= 4 && (magic4(p, PageMagic[:]) || string(p[:4]) == linkedMagic)
}
func PageLevel(p []byte) uint16 {
	if string(p[:4]) == linkedMagic {
		return uint16(p[18])
	}
	return U16(p[18:20])
}

func HasProof(p []byte) bool { return len(p) == PageSize && string(p[256:264]) == closeMarker }

type CloseProof struct {
	Counts      OwnerCounts
	head, count uint32
	digest      hash.Hash
}

func (proof *CloseProof) include(n uint32, p []byte) {
	if proof.digest == nil {
		proof.digest = sha256.New()
	}
	var number [4]byte
	PutU32(number[:], n)
	proof.digest.Write(number[:])
	proof.digest.Write(p)
	if proof.count == 0 {
		proof.head = n
	}
	proof.count++
}

func (proof *CloseProof) Seal(n, next uint32, p []byte) error {
	if !PageCommonValid(p) || PageLevel(p) > 255 {
		return badProof()
	}
	copy(p, linkedMagic)
	p[5], p[6], p[7], p[19] = byte(next), byte(next>>8), byte(next>>16), byte(next>>24)
	if err := SealPageChecksum(p); err != nil {
		return err
	}
	proof.include(n, p)
	return nil
}

func (proof *CloseProof) finish(h []byte) []byte {
	if proof.digest == nil {
		proof.digest = sha256.New()
	}
	proof.digest.Write(h[:252])
	proof.digest.Write(h[256:272])
	if end := ownerEnd(h); end > ownerStart {
		proof.digest.Write(h[ownerStart:end])
	}
	return proof.digest.Sum(nil)
}

func badProof() error {
	return &Error{Code: CodeFormatInvalid, Detail: "incomplete changed-page publication"}
}

// VerifyClose follows only the selected generation under stable ownership.
func VerifyClose(h []byte, page func(uint32) ([]byte, error), check func() error) error {
	if !HasProof(h) {
		return nil
	}
	if !validCounts(h) {
		return badProof()
	}
	count, n, limit := U32(h[268:]), U32(h[264:]), U64(h[72:])
	if limit < 2 || uint64(count) > limit-2 {
		return badProof()
	}
	var proof CloseProof
	for range count {
		if check != nil {
			if err := check(); err != nil {
				return err
			}
		}
		if n < 2 || uint64(n) >= limit {
			return badProof()
		}
		p, err := page(n)
		if err != nil {
			return err
		}
		if len(p) != PageSize || string(p[:4]) != linkedMagic || U64(p[8:]) != U64(h[48:]) || !PageChecksumValid(p) {
			return badProof()
		}
		proof.include(n, p)
		n = uint32(p[5]) | uint32(p[6])<<8 | uint32(p[7])<<16 | uint32(p[19])<<24
	}
	if n != 0 || !bytes.Equal(h[272:304], proof.finish(h)) {
		return badProof()
	}
	return nil
}
