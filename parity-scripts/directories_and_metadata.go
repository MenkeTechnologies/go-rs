// Directories and metadata: `os.Stat`, `ReadDir`, `MkdirAll`, `Rename`,
// `filepath.WalkDir`, `Glob`, the environment, and their errors.
package main

import (
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
)

func main() {
	d, err := os.MkdirTemp("", "gors")
	if err != nil {
		fmt.Println(err)
		return
	}
	defer os.RemoveAll(d)
	fmt.Println(os.MkdirAll(filepath.Join(d, "a", "b"), 0o755))
	fmt.Println(os.WriteFile(filepath.Join(d, "a", "x.txt"), []byte("hello"), 0o644))
	fmt.Println(os.WriteFile(filepath.Join(d, "a", "b", "y.go"), []byte("hi"), 0o600))
	rel := func(p string) string { return strings.TrimPrefix(p, d) }
	filepath.WalkDir(d, func(p string, e fs.DirEntry, err error) error {
		fmt.Println(rel(p), e.IsDir(), err)
		return nil
	})
	filepath.Walk(d, func(p string, i os.FileInfo, err error) error {
		if i.IsDir() && i.Name() == "b" {
			return filepath.SkipDir
		}
		fmt.Println(rel(p), i.Mode().IsRegular())
		return nil
	})
	fi, err := os.Stat(filepath.Join(d, "a", "x.txt"))
	fmt.Println(fi.Name(), fi.Size(), fi.Mode(), fi.IsDir(), err)
	_, err = os.Stat(filepath.Join(d, "nope"))
	fmt.Println(os.IsNotExist(err), errors.Is(err, fs.ErrNotExist), strings.Replace(err.Error(), d, "", 1))
	es, err := os.ReadDir(filepath.Join(d, "a"))
	for _, e := range es {
		fmt.Println(e.Name(), e.IsDir(), e)
	}
	ms, err := filepath.Glob(filepath.Join(d, "a", "*.txt"))
	fmt.Println(len(ms), rel(ms[0]), err)
	fmt.Println(os.Rename(filepath.Join(d, "a", "x.txt"), filepath.Join(d, "z.txt")))
	err = os.Mkdir(filepath.Join(d, "a"), 0o755)
	fmt.Println(os.IsExist(err), strings.Replace(err.Error(), d, "", 1))
	f, _ := os.Open(filepath.Join(d, "z.txt"))
	st, _ := f.Stat()
	fmt.Println(st.Size(), st.Name())
	f.Close()
	wd, err := os.Getwd()
	fmt.Println(wd != "", err)
	v, ok := os.LookupEnv("NOPE_X")
	fmt.Println(v, ok)
	os.Setenv("NOPE_X", "1")
	fmt.Println(os.Getenv("NOPE_X"), os.ExpandEnv("a${NOPE_X}b"))
	os.Unsetenv("NOPE_X")
	fmt.Println(os.Getenv("NOPE_X") == "")
}
