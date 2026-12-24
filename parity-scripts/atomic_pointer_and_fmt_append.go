// `atomic.Pointer[T]` and the `fmt.Append` family.
package main

import (
	"fmt"
	"sync"
	"sync/atomic"
)

type L struct {
	mu     sync.Mutex
	prefix atomic.Pointer[string]
	flag   atomic.Int32
	b      atomic.Bool
}

func (l *L) Prefix() string {
	if p := l.prefix.Load(); p != nil {
		return *p
	}
	return ""
}

func NewL(p string) *L {
	l := new(L)
	l.prefix.Store(&p)
	return l
}

func main() {
	line := fmt.Appendf([]byte("> "), "%d-%s", 7, "x")
	line = fmt.Appendln(fmt.Append(line, 1, 2, "a"), true)
	fmt.Printf("%q\n", line)
	l := NewL("a")
	fmt.Println(l.Prefix(), l.flag.Load(), l.b.Load())
	var z L
	fmt.Println(z.Prefix() == "")
}
