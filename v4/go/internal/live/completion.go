package live

import (
	"bytes"
	"crypto/sha256"

	"github.com/firehol/iprange/v4/go/internal/format"
	"github.com/firehol/iprange/v4/go/internal/mapping"
	"github.com/firehol/iprange/v4/go/internal/writer"
)

// completion binds the selected header to this exact pair of local files.
func (s *Sidecar) completion(main FileIdentity, page []byte) [sha256.Size]byte {
	hash := sha256.New()
	hash.Write([]byte("IP4SYNC1"))
	for _, file := range [...]FileIdentity{main, s.identity} {
		id := localIdentityFromDeviceInode(file.device, file.inode)
		var kind [2]byte
		format.PutU16(kind[:], id.Kind)
		hash.Write(kind[:])
		hash.Write(id.Bytes[:])
	}
	hash.Write(s.header.sidecarID[:])
	hash.Write(page)
	var digest [sha256.Size]byte
	hash.Sum(digest[:0])
	return digest
}

// Caller holds the admission gate. Legacy tables have no completion record.
func (s *Sidecar) completionRecord(main FileIdentity, core *writer.Core, publish bool) (bool, error) {
	page, err := core.SelectedHeader()
	if err != nil {
		return false, err
	}
	return s.record(main, page, publish)
}

func (s *Sidecar) verifySelected(main FileIdentity, m *mapping.Mapping, slot uint8, check func() error) error {
	var confirmed bool
	err := m.Probe(mapping.RoleSource, func() error {
		h, err := m.Page(uint32(slot))
		if err != nil {
			return err
		}
		if !format.HasProof(h) {
			confirmed = true
			return nil
		}
		confirmed, err = s.record(main, h, false)
		return err
	})
	if err != nil || confirmed {
		return err
	}
	return m.VerifyClose(slot, check)
}

func (s *Sidecar) record(main FileIdentity, page []byte, publish bool) (bool, error) {
	offset, err := sidecarLength(s.header.capacity)
	if err != nil {
		return false, err
	}
	if s.mapping.Size() == offset {
		return false, nil
	}
	digest := s.completion(main, page)
	var matched bool
	err = s.mapping.Probe(mapping.RoleCoordination, func() error {
		trailer, err := s.mapping.View(offset, sha256.Size)
		if err != nil {
			return err
		}
		if publish {
			copy(trailer, digest[:])
		}
		matched = bytes.Equal(trailer, digest[:])
		return nil
	})
	return matched, err
}
