//go:build v4work && (linux || darwin)

package iprangedb

import (
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
)

func TestNativeTrimFailure(t *testing.T) {
	for _, fail := range []string{"commit.tail_trim", "commit.tail_remap"} {
		t.Run(fail, func(t *testing.T) { exerciseNativeShrink(t, filepath.Join(t.TempDir(), "test.v4"), fail) })
	}
}
func TestNativeTrimCrash(t *testing.T) {
	if path := os.Getenv("IPRANGE_SHRINK_CHILD"); path != "" {
		exerciseNativeShrink(t, path, "")
		return
	}
	requireLiveCreation(t)
	for _, point := range []string{"commit.before_tail_trim", "commit.after_tail_trim"} {
		t.Run(point, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "shrink.v4")
			cmd := exec.Command(os.Args[0], "-test.run=^TestNativeTrimCrash$")
			cmd.Env = append(os.Environ(), "IPRANGE_SHRINK_CHILD="+path, "IPRANGE_V4_TEST_CRASH_AT="+point)
			out, err := cmd.CombinedOutput()
			var exit *exec.ExitError
			if !errors.As(err, &exit) || exit.ExitCode() != 86 {
				t.Fatalf("child: %v %s", err, out)
			}
			w := openTestGeneration(t, path)
			if res, err := w.Close(); err != nil || res.Cause != nil {
				t.Fatalf("close: %+v %v", res, err)
			}
			r, err := OpenLiveReader(path, nil)
			if err != nil {
				t.Fatal(err)
			}
			defer r.Close()
			v, ok, err := r.LookupDirectV4(10)
			if err != nil || !ok || v < 123 {
				t.Fatalf("committed value: %v %v %v", v, ok, err)
			}
		})
	}
}
