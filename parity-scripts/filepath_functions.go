// `path/filepath` string functions.
package main

import (
	"fmt"
	"path/filepath"
)

func main() {
	fmt.Println(filepath.Join("a", "b", "../c"), filepath.Base("/x/y.txt"), filepath.Dir("/x/y"), filepath.Ext("a.b.c"))
	fmt.Println(filepath.Clean("/a/../b//c"), filepath.IsAbs("/a"), filepath.IsAbs("a"))
	fmt.Println(filepath.Split("/x/y.txt"))
	fmt.Println(filepath.Rel("/a/b", "/a/c/d"))
	fmt.Println(filepath.Match("*.go", "x.go"))
	fmt.Println(filepath.SplitList("/a:/b"), filepath.ToSlash("a/b"), string(filepath.Separator))
}
