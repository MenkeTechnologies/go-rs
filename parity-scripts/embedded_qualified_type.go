// A struct that embeds a type from another package promotes that type's
// fields by its unqualified name: `e.PathError = …` then `e.Op`, and the
// zero value's promoted fields read as their zeros.
package main

import (
	"errors"
	"fmt"
	"io/fs"
	"strings"
)

type opError struct {
	fs.PathError
	Retries int
}

type logger struct {
	strings.Builder
	lines int
}

func main() {
	var zero opError
	fmt.Printf("%q %q %v\n", zero.Op, zero.Path, zero.Err == nil)

	e := opError{Retries: 2}
	e.PathError = fs.PathError{Op: "open", Path: "/tmp/x", Err: errors.New("denied")}
	fmt.Println(e.Op, e.Path, e.Err, e.Retries)
	fmt.Println(e.PathError.Op == e.Op)

	e.Op = "stat"
	fmt.Println(e.PathError.Op, e.Error())

	var l logger
	l.WriteString("a")
	l.WriteString("b")
	l.lines++
	fmt.Println(l.String(), l.Len(), l.lines)
}
