package legacy

import (
	"encoding/binary"
	"os/exec"
	"strings"
	"testing"
)

// The recorded C outputs came from a little-endian host. C stores the
// marker and complete records in native order, leaving trailing junk alone.
func nativeCFixture(text string) string {
	return cFixtureOrder(text, binary.NativeEndian)
}

// Under emulation the installed C executable may use a different byte order.
func referenceOrder(t *testing.T) binary.ByteOrder {
	t.Helper()
	cmd := exec.Command(cReference, "--print-binary")
	cmd.Stdin = strings.NewReader("192.0.2.1\n")
	out, err := cmd.Output()
	if err != nil || len(out) < 12 {
		t.Fatalf("C reference byte order: %v, %q", err, out)
	}
	marker := out[len(out)-12:]
	for _, order := range []binary.ByteOrder{binary.LittleEndian, binary.BigEndian} {
		if order.Uint32(marker) == 0x1a2b3c4d {
			return order
		}
	}
	t.Fatalf("C reference marker: %x", marker)
	return nil
}

func cFixtureOrder(text string, order binary.ByteOrder) string {
	const marker = "M<+\x1a"
	i := strings.Index(text, marker)
	if i < 0 || !strings.HasPrefix(text, "iprange binary format ") {
		return text
	}
	b := []byte(text)
	order.PutUint32(b[i:], 0x1a2b3c4d)
	data := b[i+len(marker):]
	if strings.HasPrefix(text, "iprange binary format v2.") {
		for len(data) >= 32 {
			for j := 0; j < 32; j += 8 {
				order.PutUint64(data[j:], binary.LittleEndian.Uint64(data[j:]))
			}
			data = data[32:]
		}
	} else {
		for len(data) >= 8 {
			for j := 0; j < 8; j += 4 {
				order.PutUint32(data[j:], binary.LittleEndian.Uint32(data[j:]))
			}
			data = data[8:]
		}
	}
	return string(b)
}

func referenceFixtures(t *testing.T, dir string, write func(*testing.T, string, binary.ByteOrder)) (string, binary.ByteOrder) {
	t.Helper()
	if cOracleUnavailable(t) {
		return dir, binary.NativeEndian
	}
	order := referenceOrder(t)
	if order.Uint16([]byte{0, 1}) != binary.NativeEndian.Uint16([]byte{0, 1}) {
		dir = t.TempDir()
		write(t, dir, order)
	}
	return dir, order
}
