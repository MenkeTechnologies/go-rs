package main

import (
	"errors"
	f "fmt"
	str "strings"
	u8 "unicode/utf8"
)

// strings is an ordinary identifier here: the package is bound as str.
func strings(n int) string { return str.Repeat("ab", n) }

func main() {
	f.Println(strings(3), str.ToUpper("x"))
	f.Printf("%d %v\n", u8.RuneCountInString("héllo"), str.Fields(" a b  c "))
	err := f.Errorf("wrap: %w", errors.New("inner"))
	f.Println(err, errors.Unwrap(err))
	var b str.Builder
	f.Fprintf(&b, "%03d", 7)
	f.Println(b.String(), b.Len())
}
