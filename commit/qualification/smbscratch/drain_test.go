package smb_test

import (
	"context"
	"crypto/rand"
	"errors"
	"net"
	"os"
	"path/filepath"
	"sync"
	"testing"
	"time"

	fs "github.com/go-filesystems/interface"
	smb "github.com/go-filesystems/smb"
)

// Only the mandatory filesystem interface is exposed: optional writable handles
// would give the server another route to the backing store.
type backingWrites struct {
	fs.Filesystem
	mu     sync.Mutex
	active int
	done   chan struct{}
}

func (d *backingWrites) revoke() <-chan struct{} {
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.done == nil {
		d.done = make(chan struct{})
		if d.active == 0 {
			close(d.done)
		}
	}
	return d.done
}
func (d *backingWrites) mutate(op func() error) error {
	d.mu.Lock()
	if d.done != nil {
		d.mu.Unlock()
		return os.ErrClosed
	}
	d.active++
	d.mu.Unlock()
	defer func() {
		d.mu.Lock()
		defer d.mu.Unlock()
		d.active--
		if d.active == 0 && d.done != nil {
			close(d.done)
		}
	}()
	return op()
}
func (d *backingWrites) WriteFile(p string, b []byte, m os.FileMode) error {
	return d.mutate(func() error { return d.Filesystem.WriteFile(p, b, m) })
}
func (d *backingWrites) Rename(p, q string) error {
	return d.mutate(func() error { return d.Filesystem.Rename(p, q) })
}
func (d *backingWrites) DeleteFile(p string) error {
	return d.mutate(func() error { return d.Filesystem.DeleteFile(p) })
}
func (d *backingWrites) MkDir(p string, m os.FileMode) error {
	return d.mutate(func() error { return d.Filesystem.MkDir(p, m) })
}
func (d *backingWrites) DeleteDir(p string) error {
	return d.mutate(func() error { return d.Filesystem.DeleteDir(p) })
}

func TestPithosRevokeWaitsForAcceptedWrite(t *testing.T) {
	held := heldDisk{scratchDisk{root: t.TempDir()}, make(chan struct{}), make(chan struct{}), make(chan struct{})}
	released := false
	defer func() {
		if !released {
			close(held.resume)
		}
	}()
	disk := &backingWrites{Filesystem: held}
	srv := smb.New()
	srv.EncryptData = true
	srv.RequireSigning = true
	pass := rand.Text()
	srv.AddUser("scratch", pass)
	must := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	must(srv.Share("scratch", disk, smb.RequireEncryption()))
	ln, e := net.Listen("tcp4", "127.0.0.1:0")
	must(e)
	go srv.Serve(ln)
	defer srv.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	c, e := dialOwnOpts(ctx, ln.Addr().String(), smb.ClientOptions{User: "scratch", Password: pass})
	must(e)
	defer c.Logoff(ctx)
	sh, e := c.Mount(ctx, "scratch")
	must(e)
	reply := make(chan error, 1)
	go func() { reply <- sh.WriteFile(ctx, "b.txt", []byte("accepted")) }()
	select {
	case <-held.entered:
	case <-ctx.Done():
		t.Fatal("write never reached backing")
	}
	done := disk.revoke()
	must(srv.Close())
	select {
	case <-done:
		t.Fatal("drain reported while accepted write still pending")
	default:
	}
	// Model callbacks already queued in the server before its socket was closed.
	for _, op := range []func() error{
		func() error { return disk.WriteFile("/a.txt", []byte("late"), 0600) },
		func() error { return disk.Rename("/a.txt", "/tmp.txt") },
		func() error { return disk.DeleteFile("/a.txt") },
		func() error { return disk.MkDir("/tmp.txt", 0700) },
		func() error { return disk.DeleteDir("/tmp.txt") },
	} {
		if e := op(); !errors.Is(e, os.ErrClosed) {
			t.Fatalf("late mutation: %v", e)
		}
	}
	close(held.resume)
	released = true
	select {
	case <-done:
	case <-ctx.Done():
		t.Fatal("drain never finished")
	}
	b, e := os.ReadFile(filepath.Join(held.root, "b.txt"))
	must(e)
	if string(b) != "accepted" {
		t.Fatal("accepted bytes not settled")
	}
	if e := disk.WriteFile("/a.txt", []byte("late"), 0600); !errors.Is(e, os.ErrClosed) {
		t.Fatalf("admission reopened: %v", e)
	}
	if _, e := os.Stat(filepath.Join(held.root, "a.txt")); !os.IsNotExist(e) {
		t.Fatalf("unexpected backing file: %v", e)
	}
	select {
	case <-reply:
	case <-ctx.Done():
		t.Fatal("client failed to return")
	}
}
