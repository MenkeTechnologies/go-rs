// The result of a method called through an interface has the method's declared
// result type, so a variable declared from it dispatches that type's methods —
// even when another type declares a method of the same name.
package main

import "fmt"

type lazyFlag uint64

func newLazyFlag(r1, r2 rune) lazyFlag {
	return lazyFlag(uint64(r1)<<32 | uint64(uint32(r2)))
}

func (f lazyFlag) match(op uint8) bool {
	r2 := rune(f)
	return op == 0 || r2 < 0
}

type machine struct{ n int }

func (m *machine) match(i input, pos int) bool { return false }

type input interface {
	context(pos int) lazyFlag
	name() string
}

type inputString struct{ s string }

func (i *inputString) context(pos int) lazyFlag {
	r2 := rune(-1)
	if pos < len(i.s) {
		r2 = rune(i.s[pos])
	}
	return newLazyFlag(-1, r2)
}

func (i *inputString) name() string { return "string" }

type label string

func (l label) Shout() string { return string(l) + "!" }

type namer interface{ Label() label }

type thing struct{}

func (thing) Label() label { return "thing" }

func main() {
	var in input = &inputString{"ab"}
	for pos := 0; pos <= 2; pos++ {
		flag := in.context(pos)
		fmt.Println(pos, flag.match(1), uint64(flag)>>32)
	}
	n := in.name()
	fmt.Println(n, len(n))
	var nm namer = thing{}
	l := nm.Label()
	fmt.Println(l.Shout())
	fmt.Printf("%T\n", l)
	fmt.Println((&machine{}).match(in, 0))
}
