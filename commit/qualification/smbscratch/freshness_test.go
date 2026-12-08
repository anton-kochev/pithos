// Qualification overlay for the pinned upstream smb_test package, not a Pithos dependency.
package smb_test

import (
	"context"
	"crypto/rand"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"

	fs "github.com/go-filesystems/interface"
	smb "github.com/go-filesystems/smb"
)

// Only these generated flat names are mapped to disk. No caller-supplied root.
var slots = [...]string{"a.txt", "b.txt", "tmp.txt"}

type scratchDisk struct {
	stubFS
	root string
}

func (d scratchDisk) slot(p string) (string, error) {
	for _, s := range slots {
		if p == "/"+s {
			return filepath.Join(d.root, s), nil
		}
	}
	return "", os.ErrNotExist
}
func (d scratchDisk) ReadFile(p string) ([]byte, error) {
	f, e := d.slot(p)
	if e != nil {
		return nil, e
	}
	return os.ReadFile(f)
}
func (d scratchDisk) WriteFile(p string, b []byte, _ os.FileMode) error {
	f, e := d.slot(p)
	if e != nil {
		return e
	}
	if len(b) > 4096 {
		return os.ErrInvalid
	}
	return os.WriteFile(f, b, 0600)
}
func (d scratchDisk) Truncate(p string, n int64) error {
	f, e := d.slot(p)
	if e != nil {
		return e
	}
	if n < 0 || n > 4096 {
		return os.ErrInvalid
	}
	return os.Truncate(f, n)
}
func (d scratchDisk) DeleteFile(p string) error {
	f, e := d.slot(p)
	if e != nil {
		return e
	}
	return os.Remove(f)
}
func (d scratchDisk) Rename(p, q string) error {
	f, e := d.slot(p)
	if e != nil {
		return e
	}
	g, e := d.slot(q)
	if e != nil {
		return e
	}
	return os.Rename(f, g)
}
func (d scratchDisk) Stat(p string) (fs.Stat, error) {
	if p == "/" {
		return fs.NewStat(0040700, 0, 1), nil
	}
	f, e := d.slot(p)
	if e != nil {
		return nil, e
	}
	s, e := os.Stat(f)
	if e != nil {
		return nil, e
	}
	for i, k := range slots {
		if p == "/"+k {
			return fs.NewStat(0100600, uint64(s.Size()), uint64(i+2)), nil
		}
	}
	return nil, os.ErrNotExist
}
func (d scratchDisk) ListDir(p string) ([]fs.DirEntry, error) {
	if p != "/" {
		return nil, os.ErrNotExist
	}
	var r []fs.DirEntry
	for i, k := range slots {
		_, e := os.Stat(filepath.Join(d.root, k))
		if e == nil {
			r = append(r, fs.NewDirEntry(uint64(i+2), k, 1))
		} else if !errors.Is(e, os.ErrNotExist) {
			return nil, e
		}
	}
	return r, nil
}

func TestPithosScratchExchange(t *testing.T) {
	d := scratchDisk{root: t.TempDir()}
	local := func(s string) string { return filepath.Join(d.root, s) }
	must := func(e error) {
		t.Helper()
		if e != nil {
			t.Fatal(e)
		}
	}
	must(os.Mkdir(local(".git"), 0700))
	must(os.WriteFile(local(".git/sentinel"), []byte("private"), 0600))
	must(os.WriteFile(local("a.txt"), []byte("before"), 0600))
	srv := smb.New()
	srv.RequireSigning = true
	srv.EncryptData = true
	pass := rand.Text()
	srv.AddUser("scratch", pass)
	must(srv.Share("scratch", d, smb.RequireEncryption()))
	ln, e := net.Listen("tcp4", "127.0.0.1:0")
	must(e)
	go srv.Serve(ln)
	defer srv.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 12*time.Second)
	defer cancel()
	c, e := dialOwnOpts(ctx, ln.Addr().String(), smb.ClientOptions{User: "scratch", Password: pass})
	must(e)
	defer c.Logoff(ctx)
	sh, e := c.Mount(ctx, "scratch")
	must(e)
	defer sh.Close(ctx)
	check := func(name, want string) {
		t.Helper()
		f, e := sh.Open(ctx, name)
		must(e)
		b, e := io.ReadAll(f)
		must(e)
		must(f.Close())
		if string(b) != want {
			t.Fatalf("%s: %q, want %q", name, b, want)
		}
	}
	names := func(want string) {
		t.Helper()
		entries, e := sh.ReadDir(ctx, ".")
		must(e)
		var got []string
		for _, v := range entries {
			if v.Name != "." && v.Name != ".." {
				got = append(got, v.Name)
			}
		}
		if fmt.Sprint(got) != want {
			t.Fatalf("names %v, want %s", got, want)
		}
	}
	check("a.txt", "before")
	names("[a.txt]")
	if _, e = sh.Stat(ctx, "b.txt"); e == nil {
		t.Fatal("missing name found")
	}
	must(os.WriteFile(local("tmp.txt"), []byte("AFTER!"), 0600))
	must(os.Rename(local("tmp.txt"), local("a.txt")))
	check("a.txt", "AFTER!")
	must(os.Rename(local("a.txt"), local("b.txt")))
	names("[b.txt]")
	check("b.txt", "AFTER!")
	must(sh.WriteFile(ctx, "tmp.txt", []byte("guest")))
	b, e := os.ReadFile(local("tmp.txt"))
	must(e)
	if string(b) != "guest" {
		t.Fatal("backing differs")
	}
	must(sh.Remove(ctx, "tmp.txt"))
	if _, e = os.Stat(local("tmp.txt")); !errors.Is(e, os.ErrNotExist) {
		t.Fatal("backing deletion not confirmed")
	}
	must(os.Remove(local("b.txt")))
	names("[]")
	if _, e = sh.Stat(ctx, ".git/sentinel"); e == nil {
		t.Fatal("scratch sentinel visible")
	}
	b, e = os.ReadFile(local(".git/sentinel"))
	must(e)
	if string(b) != "private" {
		t.Fatal("scratch sentinel changed")
	}
}
