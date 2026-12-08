package smb2

import (
	"encoding/binary"
	wire "github.com/macos-fuse-t/go-smb2/internal/smb2"
	"github.com/macos-fuse-t/go-smb2/vfs"
	"testing"
)

func TestPithosAppleModeField(t *testing.T) {
	tree := new(fileTree)
	tree.aaplExtensions = true
	for _, mode := range []uint32{0644, 0755} {
		var a vfs.Attributes
		a.SetFileType(vfs.FileTypeRegularFile)
		a.SetInodeNumber(42)
		a.SetUnixMode(mode)
		a.SetPermissions(vfs.NewPermissionsFromMode(mode))
		entry := tree.makeItem(wire.FileIdBothDirectoryInformation, vfs.DirInfo{Name: "same", Attributes: a}, nil)
		buf := make([]byte, entry.Size())
		entry.Encode(buf)
		if got := binary.LittleEndian.Uint16(buf[94:96]); got != uint16(mode)|0100000 {
			t.Fatalf("mode %o encoded as %o", mode, got)
		}
	}
}
