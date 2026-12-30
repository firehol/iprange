package mapping

import (
	"github.com/firehol/iprange/v4/go/internal/format"
	"os"
)

// VerifyClose requires a stable selected slot and a mapped committed extent.
func (m *Mapping) VerifyClose(slot uint8, check func() error) error {
	return m.Probe(RoleSource, func() error {
		h, err := m.Page(uint32(slot))
		if err != nil {
			return err
		}
		if format.HasProof(h) && format.U64(h[72:]) > m.Size()/format.PageSize {
			return &format.Error{Code: format.CodeFormatInvalid, Detail: "changed pages exceed mapped extent"}
		}
		return format.VerifyClose(h, func(n uint32) ([]byte, error) {
			if SessionPageUnreadable(n) {
				return nil, &format.Error{Code: format.CodeIO, Detail: "changed page unreadable"}
			}
			return m.Page(n)
		}, check)
	})
}

// VerifyFileClose uses an independent view while header slices are borrowed.
func VerifyFileClose(file *os.File, slot uint8, check func() error) error {
	st, err := file.Stat()
	if err != nil {
		return err
	}
	m, err := MapFile(file, (uint64(slot)+1)*format.PageSize, false)
	if err != nil {
		return err
	}
	defer m.Close()
	if err := m.SetUnreadablePages(SessionUnreadablePages()); err != nil {
		return err
	}
	var count uint64
	err = m.Probe(RoleSource, func() error {
		h, err := m.Page(uint32(slot))
		if err != nil {
			return err
		}
		if format.HasProof(h) {
			count = format.U64(h[72:])
			if count < 2 || count > uint64(st.Size())/format.PageSize {
				return &format.Error{Code: format.CodeFormatInvalid, Detail: "invalid changed extent"}
			}
		}
		return nil
	})
	if err != nil || count == 0 {
		return err
	}
	if err = m.Remap(count * format.PageSize); err != nil {
		return err
	}
	return m.VerifyClose(slot, check)
}
