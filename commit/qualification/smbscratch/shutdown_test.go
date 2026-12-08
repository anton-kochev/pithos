package smb_test

import (
	"context"
	"crypto/rand"
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"

	smb "github.com/go-filesystems/smb"
)

// A server worker is inside the backing store. Closing its socket must not
// be mistaken for proof that its already accepted write cannot land later.
type heldDisk struct {
	scratchDisk
	entered, resume, finished chan struct{}
}

func (d heldDisk) WriteFile(p string, b []byte, mode os.FileMode) error {
	if p != "/b.txt" || string(b) != "accepted" {
		return d.scratchDisk.WriteFile(p, b, mode)
	}
	close(d.entered)
	<-d.resume
	e := d.scratchDisk.WriteFile(p, b, mode)
	close(d.finished)
	return e
}
func TestPithosCloseIsNotDrain(t *testing.T) {
	d := heldDisk{scratchDisk{root: t.TempDir()}, make(chan struct{}), make(chan struct{}), make(chan struct{})}
	srv := smb.New()
	srv.EncryptData = true
	srv.RequireSigning = true
	pass := rand.Text()
	srv.AddUser("scratch", pass)
	if e := srv.Share("scratch", d, smb.RequireEncryption()); e != nil {
		t.Fatal(e)
	}
	ln, e := net.Listen("tcp4", "127.0.0.1:0")
	if e != nil {
		t.Fatal(e)
	}
	go srv.Serve(ln)
	defer srv.Close()
	released := false
	defer func() {
		if !released {
			close(d.resume)
		}
	}()
	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	c, e := dialOwnOpts(ctx, ln.Addr().String(), smb.ClientOptions{User: "scratch", Password: pass})
	if e != nil {
		t.Fatal(e)
	}
	defer c.Logoff(ctx)
	sh, e := c.Mount(ctx, "scratch")
	if e != nil {
		t.Fatal(e)
	}
	result := make(chan error, 1)
	go func() { result <- sh.WriteFile(ctx, "b.txt", []byte("accepted")) }()
	select {
	case <-d.entered:
	case <-ctx.Done():
		t.Fatal("write did not enter driver")
	}
	closed := make(chan error, 1)
	go func() { closed <- srv.Close() }()
	select {
	case e := <-closed:
		if e != nil {
			t.Fatal(e)
		}
	case <-ctx.Done():
		t.Fatal("Close did not return before drain")
	}
	select {
	case <-d.finished:
		t.Fatal("write already finished")
	default:
	}
	path := filepath.Join(d.root, "b.txt")
	if b, e := os.ReadFile(path); e != nil && !os.IsNotExist(e) || string(b) == "accepted" {
		t.Fatal("unexpected backing before release")
	}
	close(d.resume)
	released = true
	select {
	case <-d.finished:
	case <-ctx.Done():
		t.Fatal("accepted write did not finish")
	}
	b, e := os.ReadFile(path)
	if e != nil || string(b) != "accepted" {
		t.Fatalf("after close: %q, %v", b, e)
	}
	select {
	case <-result:
	case <-ctx.Done():
		t.Fatal("client did not return")
	}
}
