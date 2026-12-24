// A local shares its name with a variable of `main` or the package that has
// another type: it takes its own type, and an assignment still converts.
package main

import "fmt"

type T struct{ n int }

func (t *T) String() string { return "T" }

var pkg error
var gm map[string]int

func g() {
	h := uint32(0xfffffff0)
	fmt.Println(h + 100)
	s := 5
	fmt.Println(s+1, s)
	p := 3
	p++
	fmt.Println(p)
	m := "x"
	fmt.Println(m + "y")
	pkg := 4
	fmt.Println(pkg + 1)
}

func set(e error) {
	pkg = e
	gm = nil
	fmt.Println(pkg == nil, gm)
}

type E int

func (e E) Error() string { return fmt.Sprint("E", int(e)) }

func two() (int, error) { return 1, E(3) }

func red() {
	var err error
	err, k := E(4), 2
	fmt.Println(err, k)
	_, ok := err.(E)
	n, err := two()
	fmt.Println(n, err, ok)
}

func main() {
	g()
	set(E(2))
	red()
	var h error
	s := []int{1}
	p := &T{1}
	m := map[string]int{}
	fmt.Println(h, s, p, m)
	{
		pkg := 7
		fmt.Println(pkg + 1)
	}
	pkg := 8
	fmt.Println(pkg + 1)
}
