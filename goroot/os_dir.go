// Copyright 2009 The Go Authors. All rights reserved.
// Use of this source code is governed by a BSD-style
// license that can be found in the LICENSE file.

// Directories, file metadata and temporary files: `os.Stat`, `ReadDir`,
// `MkdirAll`, `RemoveAll`, `MkdirTemp`, `Getwd` and the rest of package `os`
// that produces a `fs.FileInfo` or a `fs.DirEntry`.
//
// The second half of `goroot/os_file.go`, linked only into a program that uses
// it: `FileInfo.ModTime` brings package `time` with it. The bodies are Go's own
// `dir.go`, `path.go`, `tempfile.go`, `removeall_noat.go`, `types.go` and the
// Unix files beside them; the syscalls below them are host intrinsics:
//
//	statPath(name, follow, st) int — stat(2) (lstat(2) when follow is 0) into
//	                                 st: size, mode, mtime seconds and
//	                                 nanoseconds, dev, ino; 0, or the errno
//	statFd(fd, st) int             — fstat(2), the same way
//	dirEntries(fd) string          — every entry of the directory open at fd as
//	                                 its d_type digit, name and a NUL; or `!`
//	                                 and the errno
//	mkdirPath, renamePath, symlinkPath, chmodPath, chdirPath — 0, or the errno
//	linkTarget(name), workDir()    — `=` and the path, or `!` and the errno
//	runtimeRand() int              — 64 random bits
package os

import (
	"errors"
	"io"
	"io/fs"
	"path"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"
)

// The os.Mode* names are the [fs] constants.
const (
	ModeDir        = fs.ModeDir        // d: is a directory
	ModeAppend     = fs.ModeAppend     // a: append-only
	ModeExclusive  = fs.ModeExclusive  // l: exclusive use
	ModeTemporary  = fs.ModeTemporary  // T: temporary file; Plan 9 only
	ModeSymlink    = fs.ModeSymlink    // L: symbolic link
	ModeDevice     = fs.ModeDevice     // D: device file
	ModeNamedPipe  = fs.ModeNamedPipe  // p: named pipe (FIFO)
	ModeSocket     = fs.ModeSocket     // S: Unix domain socket
	ModeSetuid     = fs.ModeSetuid     // u: setuid
	ModeSetgid     = fs.ModeSetgid     // g: setgid
	ModeCharDevice = fs.ModeCharDevice // c: Unix character device, when ModeDevice is set
	ModeSticky     = fs.ModeSticky     // t: sticky
	ModeIrregular  = fs.ModeIrregular  // ?: non-regular file; nothing else is known about this file

	// Mask for the type bits. For regular files, none will be set.
	ModeType = fs.ModeType

	ModePerm = fs.ModePerm // Unix permission bits, 0o777
)

// A fileStat is the implementation of FileInfo returned by Stat and Lstat.
type fileStat struct {
	name    string
	size    int64
	mode    fs.FileMode
	modTime time.Time
	dev     int
	ino     int
}

func (fs *fileStat) Name() string       { return fs.name }
func (fs *fileStat) IsDir() bool        { return fs.Mode().IsDir() }
func (fs *fileStat) Size() int64        { return fs.size }
func (fi *fileStat) Mode() fs.FileMode  { return fi.mode }
func (fs *fileStat) ModTime() time.Time { return fs.modTime }

// Sys returns nil: go-rs has no syscall.Stat_t.
func (fs *fileStat) Sys() any { return nil }

// SameFile reports whether fi1 and fi2 describe the same file.
// For example, on Unix this means that the device and inode fields
// of the two underlying structures are identical.
// It returns false if either was not returned by this package's Stat.
func SameFile(fi1, fi2 fs.FileInfo) bool {
	fs1, ok1 := fi1.(*fileStat)
	fs2, ok2 := fi2.(*fileStat)
	if !ok1 || !ok2 {
		return false
	}
	return fs1.dev == fs2.dev && fs1.ino == fs2.ino
}

// newFileStat is fillFileStatFromSys: st as statPath and statFd fill it.
func newFileStat(name string, st []int) *fileStat {
	f := &fileStat{
		name:    path.Base(name),
		size:    int64(st[0]),
		modTime: time.Unix(int64(st[2]), int64(st[3])),
		dev:     st[4],
		ino:     st[5],
	}
	mode := st[1]
	f.mode = fs.FileMode(mode & 0o777)
	f.mode |= typeOfFormat(mode >> 12 & 0o17)
	if mode&0o2000 != 0 {
		f.mode |= fs.ModeSetgid
	}
	if mode&0o4000 != 0 {
		f.mode |= fs.ModeSetuid
	}
	if mode&0o1000 != 0 {
		f.mode |= fs.ModeSticky
	}
	return f
}

// typeOfFormat maps the S_IFMT bits of a mode, which are also a directory
// entry's d_type, to the mode's type bits.
func typeOfFormat(format int) fs.FileMode {
	switch format {
	case 0o1:
		return fs.ModeNamedPipe
	case 0o2:
		return fs.ModeDevice | fs.ModeCharDevice
	case 0o4:
		return fs.ModeDir
	case 0o6:
		return fs.ModeDevice
	case 0o12:
		return fs.ModeSymlink
	case 0o14:
		return fs.ModeSocket
	}
	return 0
}

// Stat returns a [FileInfo] describing the named file.
// If there is an error, it will be of type [*PathError].
func Stat(name string) (fs.FileInfo, error) {
	st := make([]int, 6)
	if e := statPath(name, 1, st); e != 0 {
		return nil, &fs.PathError{Op: "stat", Path: name, Err: syscall.Errno(e)}
	}
	return newFileStat(name, st), nil
}

// Lstat returns a [FileInfo] describing the named file.
// If the file is a symbolic link, the returned FileInfo
// describes the symbolic link. Lstat makes no attempt to follow the link.
// If there is an error, it will be of type [*PathError].
func Lstat(name string) (fs.FileInfo, error) {
	st := make([]int, 6)
	if e := statPath(name, 0, st); e != 0 {
		return nil, &fs.PathError{Op: "lstat", Path: name, Err: syscall.Errno(e)}
	}
	return newFileStat(name, st), nil
}

// Stat returns the [FileInfo] structure describing file.
// If there is an error, it will be of type [*PathError].
func (f *File) Stat() (fs.FileInfo, error) {
	if err := f.checkValid("stat"); err != nil {
		return nil, err
	}
	if f.closed {
		return nil, &fs.PathError{Op: "stat", Path: f.name, Err: ErrClosed}
	}
	st := make([]int, 6)
	if e := statFd(f.fd, st); e != 0 {
		return nil, &fs.PathError{Op: "stat", Path: f.name, Err: syscall.Errno(e)}
	}
	return newFileStat(f.name, st), nil
}

type unixDirent struct {
	parent string
	name   string
	typ    fs.FileMode
	info   fs.FileInfo
}

func (d *unixDirent) Name() string      { return d.name }
func (d *unixDirent) IsDir() bool       { return d.typ.IsDir() }
func (d *unixDirent) Type() fs.FileMode { return d.typ }

func (d *unixDirent) Info() (fs.FileInfo, error) {
	if d.info != nil {
		return d.info, nil
	}
	return Lstat(d.parent + "/" + d.name)
}

func (d *unixDirent) String() string {
	return fs.FormatDirEntry(d)
}

func newUnixDirent(parent, name string, format int) (fs.DirEntry, error) {
	ude := &unixDirent{
		parent: parent,
		name:   name,
		typ:    typeOfFormat(format),
	}
	if format != 0 { // DT_UNKNOWN
		return ude, nil
	}

	info, err := Lstat(parent + "/" + name)
	if err != nil {
		return nil, err
	}

	ude.typ = info.Mode().Type()
	ude.info = info
	return ude, nil
}

// next returns up to n of the directory's remaining entries, each a d_type
// digit and a name, reading the directory on first use.
func (f *File) next(n int) ([]string, error) {
	if err := f.checkValid("readdir"); err != nil {
		return nil, err
	}
	if f.closed {
		return nil, &fs.PathError{Op: "readdir", Path: f.name, Err: ErrClosed}
	}
	if !f.listed {
		var all string = dirEntries(f.fd)
		if strings.HasPrefix(all, "!") {
			e, _ := strconv.Atoi(all[1:])
			op := "fdopendir"
			return nil, &fs.PathError{Op: op, Path: f.name, Err: syscall.Errno(e)}
		}
		f.listed = true
		if all != "" {
			f.entries = strings.Split(all[:len(all)-1], "\x00")
		}
	}
	if n <= 0 || n > len(f.entries) {
		if n > 0 && len(f.entries) == 0 {
			return nil, io.EOF
		}
		n = len(f.entries)
	}
	got := f.entries[:n]
	f.entries = f.entries[n:]
	return got, nil
}

// format is the d_type of an entry [File.next] returned.
func format(entry string) int { return int(entry[0] - '0') }

// Readdir reads the contents of the directory associated with file and
// returns a slice of up to n [FileInfo] values, as would be returned
// by [Lstat], in directory order. Subsequent calls on the same file will yield
// further FileInfos.
//
// If n > 0, Readdir returns at most n FileInfo structures. In this case, if
// Readdir returns an empty slice, it will return a non-nil error
// explaining why. At the end of a directory, the error is [io.EOF].
//
// If n <= 0, Readdir returns all the FileInfo from the directory in
// a single slice.
//
// Most clients are better served by the more efficient ReadDir method.
func (f *File) Readdir(n int) ([]fs.FileInfo, error) {
	entries, err := f.next(n)
	infos := []fs.FileInfo{}
	for _, e := range entries {
		info, err := Lstat(f.name + "/" + e[1:])
		if IsNotExist(err) {
			// File disappeared between readdir + stat.
			// Treat as if it didn't exist.
			continue
		}
		if err != nil {
			return infos, err
		}
		infos = append(infos, info)
	}
	return infos, err
}

// Readdirnames reads the contents of the directory associated with file
// and returns a slice of up to n names of files in the directory,
// in directory order. Subsequent calls on the same file will yield
// further names.
func (f *File) Readdirnames(n int) (names []string, err error) {
	entries, err := f.next(n)
	names = []string{}
	for _, e := range entries {
		names = append(names, e[1:])
	}
	return names, err
}

// ReadDir reads the contents of the directory associated with the file f
// and returns a slice of [DirEntry] values in directory order.
// Subsequent calls on the same file will yield later DirEntry records in the directory.
//
// If n > 0, ReadDir returns at most n DirEntry records.
// In this case, if ReadDir returns an empty slice, it will return an error explaining why.
// At the end of a directory, the error is [io.EOF].
//
// If n <= 0, ReadDir returns all the DirEntry records remaining in the directory.
// When it succeeds, it returns a nil error (not io.EOF).
func (f *File) ReadDir(n int) ([]fs.DirEntry, error) {
	entries, err := f.next(n)
	dirents := []fs.DirEntry{}
	for _, e := range entries {
		de, err := newUnixDirent(f.name, e[1:], format(e))
		if IsNotExist(err) {
			continue
		}
		if err != nil {
			return dirents, err
		}
		dirents = append(dirents, de)
	}
	return dirents, err
}

// ReadDir reads the named directory,
// returning all its directory entries sorted by filename.
// If an error occurs reading the directory,
// ReadDir returns the entries it was able to read before the error,
// along with the error.
func ReadDir(name string) ([]fs.DirEntry, error) {
	f, err := Open(name)
	if err != nil {
		return nil, err
	}
	defer f.Close()

	dirs, err := f.ReadDir(-1)
	slices.SortFunc(dirs, func(a, b fs.DirEntry) int {
		return strings.Compare(a.Name(), b.Name())
	})
	return dirs, err
}

// PathSeparator and PathListSeparator are the Unix ones.
const (
	PathSeparator     = '/' // OS-specific path separator
	PathListSeparator = ':' // OS-specific path list separator
	DevNull           = "/dev/null"
)

// IsPathSeparator reports whether c is a directory separator character.
func IsPathSeparator(c uint8) bool {
	return PathSeparator == c
}

// Mkdir creates a new directory with the specified name and permission
// bits (before umask).
// If there is an error, it will be of type [*PathError].
func Mkdir(name string, perm fs.FileMode) error {
	if e := mkdirPath(name, int(perm.Perm())); e != 0 {
		return &fs.PathError{Op: "mkdir", Path: name, Err: syscall.Errno(e)}
	}
	return nil
}

// LinkError records an error during a link or symlink or rename
// system call and the paths that caused it.
type LinkError struct {
	Op  string
	Old string
	New string
	Err error
}

func (e *LinkError) Error() string {
	return e.Op + " " + e.Old + " " + e.New + ": " + e.Err.Error()
}

func (e *LinkError) Unwrap() error {
	return e.Err
}

// Rename renames (moves) oldpath to newpath.
// If newpath already exists and is not a directory, Rename replaces it.
// If newpath already exists and is a directory, Rename returns an error.
// If there is an error, it will be of type *LinkError.
func Rename(oldpath, newpath string) error {
	// If newname names a directory, we rewrite the error,
	// as rename(2) reports a directory in more than one way.
	fi, err := Lstat(newpath)
	if err == nil && fi.IsDir() {
		// There are two independent errors this function can return:
		// one for a bad oldpath and one for a bad newpath.
		// At this point we've determined the newpath is bad.
		// But just in case oldpath is also bad, prioritize returning
		// the oldpath error because that's what we did historically.
		// However, if the old name and new name are not the same, yet
		// they refer to the same file, it implies a case-only
		// rename on a case-insensitive filesystem, which is ok.
		if ofi, err := Lstat(oldpath); err != nil {
			if pe, ok := err.(*fs.PathError); ok {
				err = pe.Err
			}
			return &LinkError{"rename", oldpath, newpath, err}
		} else if newpath == oldpath || !SameFile(fi, ofi) {
			return &LinkError{"rename", oldpath, newpath, syscall.EEXIST}
		}
	}
	if e := renamePath(oldpath, newpath); e != 0 {
		return &LinkError{"rename", oldpath, newpath, syscall.Errno(e)}
	}
	return nil
}

// Symlink creates newname as a symbolic link to oldname.
// If there is an error, it will be of type *LinkError.
func Symlink(oldname, newname string) error {
	if e := symlinkPath(oldname, newname); e != 0 {
		return &LinkError{"symlink", oldname, newname, syscall.Errno(e)}
	}
	return nil
}

// orErrno splits an intrinsic's `=text` or `!errno` answer.
func orErrno(s string) (string, int) {
	if strings.HasPrefix(s, "!") {
		e, _ := strconv.Atoi(s[1:])
		return "", e
	}
	return s[1:], 0
}

// Readlink returns the destination of the named symbolic link.
// If there is an error, it will be of type [*PathError].
func Readlink(name string) (string, error) {
	target, e := orErrno(linkTarget(name))
	if e != 0 {
		return "", &fs.PathError{Op: "readlink", Path: name, Err: syscall.Errno(e)}
	}
	return target, nil
}

// Chmod changes the mode of the named file to mode.
// If the file is a symbolic link, it changes the mode of the link's target.
// If there is an error, it will be of type [*PathError].
func Chmod(name string, mode fs.FileMode) error {
	o := int(mode.Perm())
	if mode&fs.ModeSetuid != 0 {
		o |= 0o4000
	}
	if mode&fs.ModeSetgid != 0 {
		o |= 0o2000
	}
	if mode&fs.ModeSticky != 0 {
		o |= 0o1000
	}
	if e := chmodPath(name, o); e != 0 {
		return &fs.PathError{Op: "chmod", Path: name, Err: syscall.Errno(e)}
	}
	return nil
}

// Chdir changes the current working directory to the named directory.
// If there is an error, it will be of type [*PathError].
func Chdir(dir string) error {
	if e := chdirPath(dir); e != 0 {
		return &fs.PathError{Op: "chdir", Path: dir, Err: syscall.Errno(e)}
	}
	return nil
}

// Getwd returns an absolute path name corresponding to the
// current directory. If the current directory can be
// reached via multiple paths (due to symbolic links),
// Getwd may return any one of them.
//
// On Unix platforms, if the environment variable PWD
// provides an absolute name, and it is a name of the
// current directory, it is returned.
func Getwd() (dir string, err error) {
	// Clumsy but widespread kludge:
	// if $PWD is set and matches ".", use it.
	dir = getenv("PWD")
	if len(dir) > 0 && dir[0] == '/' {
		dot, err := Stat(".")
		if err != nil {
			return "", err
		}
		d, err := Stat(dir)
		if err == nil && SameFile(dot, d) {
			return dir, nil
		}
	}
	dir, e := orErrno(workDir())
	if e != 0 {
		return "", NewSyscallError("getwd", syscall.Errno(e))
	}
	return dir, nil
}

// TempDir returns the default directory to use for temporary files.
//
// On Unix systems, it returns $TMPDIR if non-empty, else /tmp.
//
// The directory is neither guaranteed to exist nor have accessible
// permissions.
func TempDir() string {
	dir := getenv("TMPDIR")
	if dir == "" {
		dir = "/tmp"
	}
	return dir
}

// MkdirAll creates a directory named path,
// along with any necessary parents, and returns nil,
// or else returns an error.
// The permission bits perm (before umask) are used for all
// directories that MkdirAll creates.
// If path is already a directory, MkdirAll does nothing
// and returns nil.
func MkdirAll(path string, perm fs.FileMode) error {
	// Fast path: if we can tell whether path is a directory or file, stop with success or error.
	dir, err := Stat(path)
	if err == nil {
		if dir.IsDir() {
			return nil
		}
		return &fs.PathError{Op: "mkdir", Path: path, Err: syscall.ENOTDIR}
	}

	// Slow path: make sure parent exists and then call Mkdir for path.

	// Extract the parent folder from path by first removing any trailing
	// path separator and then scanning backward until finding a path
	// separator or reaching the beginning of the string.
	i := len(path) - 1
	for i >= 0 && IsPathSeparator(path[i]) {
		i--
	}
	for i >= 0 && !IsPathSeparator(path[i]) {
		i--
	}
	if i < 0 {
		i = 0
	}

	// If there is a parent directory, and it is not the volume name,
	// recurse to ensure parent directory exists.
	if parent := path[:i]; len(parent) > 0 {
		err = MkdirAll(parent, perm)
		if err != nil {
			return err
		}
	}

	// Parent now exists; invoke Mkdir and use its result.
	err = Mkdir(path, perm)
	if err != nil {
		// Handle arguments like "foo/." by
		// double-checking that directory doesn't exist.
		dir, err1 := Lstat(path)
		if err1 == nil && dir.IsDir() {
			return nil
		}
		return err
	}
	return nil
}

// RemoveAll removes path and any children it contains.
// It removes everything it can but returns the first error
// it encounters. If the path does not exist, RemoveAll
// returns nil (no error).
// If there is an error, it will be of type [*PathError].
func RemoveAll(path string) error {
	if path == "" {
		// fail silently to retain compatibility with previous behavior
		// of RemoveAll. See issue 28830.
		return nil
	}

	// Consistency with Root.RemoveAll: Strip trailing /s from the path,
	// so RemoveAll("not_a_directory/") succeeds.
	for len(path) > 1 && IsPathSeparator(path[len(path)-1]) {
		path = path[:len(path)-1]
	}

	// The rmdir system call permits removing "." on Plan 9,
	// so we don't permit it to remain consistent with the
	// "at" implementation of RemoveAll.
	if endsWithDot(path) {
		return &fs.PathError{Op: "RemoveAll", Path: path, Err: syscall.EINVAL}
	}

	// Simple case: if Remove works, we're done.
	err := Remove(path)
	if err == nil || IsNotExist(err) {
		return nil
	}

	// Otherwise, is this a directory we need to recurse into?
	dir, serr := Lstat(path)
	if serr != nil {
		if serr, ok := serr.(*fs.PathError); ok && (IsNotExist(serr.Err) || serr.Err == syscall.ENOTDIR) {
			return nil
		}
		return serr
	}
	if !dir.IsDir() {
		// Not a directory; return the error from Remove.
		return err
	}

	// Remove contents & return first error.
	err = nil
	for {
		fd, err := Open(path)
		if err != nil {
			if IsNotExist(err) {
				// Already deleted by someone else.
				return nil
			}
			return err
		}

		const reqSize = 1024
		var names []string
		var readErr error

		for {
			numErr := 0
			names, readErr = fd.Readdirnames(reqSize)

			for _, name := range names {
				err1 := RemoveAll(path + string(PathSeparator) + name)
				if err == nil {
					err = err1
				}
				if err1 != nil {
					numErr++
				}
			}

			// If we can delete any entry, break to start new iteration.
			// Otherwise, we discard current names, get next entries and try deleting them.
			if numErr != reqSize {
				break
			}
		}

		// Removing files from the directory may have caused
		// the OS to reshuffle it. Simply calling Readdirnames
		// again may skip some entries. The only reliable way
		// to avoid this is to close and re-open the
		// directory. See issue 20841.
		fd.Close()

		if readErr == io.EOF {
			break
		}
		// If Readdirnames returned an error, use it.
		if err == nil {
			err = readErr
		}
		if len(names) == 0 {
			break
		}

		// We don't want to re-open unnecessarily, so if we
		// got fewer than request names from Readdirnames, try
		// simply removing the directory now. If that
		// succeeds, we are done.
		if len(names) < reqSize {
			err1 := Remove(path)
			if err1 == nil || IsNotExist(err1) {
				return nil
			}

			if err != nil {
				// We got some error removing the
				// directory contents, and since we
				// read fewer names than we requested
				// there probably aren't more files to
				// remove. Don't loop around to read
				// the directory again. We'll probably
				// just get the same error.
				return err
			}
		}
	}

	// Remove directory.
	err1 := Remove(path)
	if err1 == nil || IsNotExist(err1) {
		return nil
	}
	if err == nil {
		err = err1
	}
	return err
}

// endsWithDot reports whether the final component of path is ".".
func endsWithDot(path string) bool {
	if path == "." {
		return true
	}
	if len(path) >= 2 && path[len(path)-1] == '.' && IsPathSeparator(path[len(path)-2]) {
		return true
	}
	return false
}

func nextRandom() string {
	return strconv.FormatUint(uint64(uint32(runtimeRand())), 10)
}

// CreateTemp creates a new temporary file in the directory dir,
// opens the file for reading and writing, and returns the resulting file.
// The filename is generated by taking pattern and adding a random string to the end.
// If pattern includes a "*", the random string replaces the last "*".
// The file is created with mode 0o600 (before umask).
// If dir is the empty string, CreateTemp uses the default directory for temporary files, as returned by [TempDir].
// Multiple programs or goroutines calling CreateTemp simultaneously will not choose the same file.
// The caller can use the file's Name method to find the pathname of the file.
// It is the caller's responsibility to remove the file when it is no longer needed.
func CreateTemp(dir, pattern string) (*File, error) {
	if dir == "" {
		dir = TempDir()
	}

	prefix, suffix, err := prefixAndSuffix(pattern)
	if err != nil {
		return nil, &fs.PathError{Op: "createtemp", Path: pattern, Err: err}
	}
	prefix = joinPath(dir, prefix)

	try := 0
	for {
		name := prefix + nextRandom() + suffix
		f, err := OpenFile(name, O_RDWR|O_CREATE|O_EXCL, 0600)
		if IsExist(err) {
			if try++; try < 10000 {
				continue
			}
			return nil, &fs.PathError{Op: "createtemp", Path: prefix + "*" + suffix, Err: ErrExist}
		}
		return f, err
	}
}

var errPatternHasSeparator = errors.New("pattern contains path separator")

// prefixAndSuffix splits pattern by the last wildcard "*", if applicable,
// returning prefix as the part before "*" and suffix as the part after "*".
func prefixAndSuffix(pattern string) (prefix, suffix string, err error) {
	for i := 0; i < len(pattern); i++ {
		if IsPathSeparator(pattern[i]) {
			return "", "", errPatternHasSeparator
		}
	}
	if pos := strings.LastIndexByte(pattern, '*'); pos != -1 {
		prefix, suffix = pattern[:pos], pattern[pos+1:]
	} else {
		prefix = pattern
	}
	return prefix, suffix, nil
}

// MkdirTemp creates a new temporary directory in the directory dir
// and returns the pathname of the new directory.
// The new directory's name is generated by adding a random string to the end of pattern.
// If pattern includes a "*", the random string replaces the last "*" instead.
// The directory is created with mode 0o700 (before umask).
// If dir is the empty string, MkdirTemp uses the default directory for temporary files, as returned by TempDir.
// Multiple programs or goroutines calling MkdirTemp simultaneously will not choose the same directory.
// It is the caller's responsibility to remove the directory when it is no longer needed.
func MkdirTemp(dir, pattern string) (string, error) {
	if dir == "" {
		dir = TempDir()
	}

	prefix, suffix, err := prefixAndSuffix(pattern)
	if err != nil {
		return "", &fs.PathError{Op: "mkdirtemp", Path: pattern, Err: err}
	}
	prefix = joinPath(dir, prefix)

	try := 0
	for {
		name := prefix + nextRandom() + suffix
		err := Mkdir(name, 0700)
		if err == nil {
			return name, nil
		}
		if IsExist(err) {
			if try++; try < 10000 {
				continue
			}
			return "", &fs.PathError{Op: "mkdirtemp", Path: prefix + "*" + suffix, Err: ErrExist}
		}
		if IsNotExist(err) {
			if _, err := Stat(dir); IsNotExist(err) {
				return "", err
			}
		}
		return "", err
	}
}

func joinPath(dir, name string) string {
	if len(dir) > 0 && IsPathSeparator(dir[len(dir)-1]) {
		return dir + name
	}
	return dir + string(PathSeparator) + name
}
