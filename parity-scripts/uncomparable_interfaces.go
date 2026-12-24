// Comparing two interfaces that hold the same uncomparable type, or using one
// as a map key, is a run-time panic; different types compare unequal.
package main

import "fmt"

type Bag struct{ items []int }
type Box struct{ v any }

func try(name string, f func() bool) {
	defer func() {
		if r := recover(); r != nil {
			fmt.Println(name, "panic:", r)
		}
	}()
	fmt.Println(name, f())
}

func main() {
	var a, b any = []int{1}, []int{1}
	try("slices", func() bool { return a == b })
	var c, d any = map[string]int{}, map[string]bool{}
	try("different maps", func() bool { return c == d })
	try("same map", func() bool { return c != c })
	var e, f any = Bag{}, Bag{}
	try("structs", func() bool { return e == f })
	try("pointers", func() bool { return any(&Bag{}) == any(&Bag{[]int{1}}) })
	var g, h any = Box{1}, Box{1}
	try("boxes", func() bool { return g == h })
	try("func and nil", func() bool { return any(try) == nil })
	try("key", func() bool { return len(map[any]int{a: 1}) == 1 })
	try("assign", func() bool {
		m := map[any]int{}
		m[Bag{}] = 1
		return true
	})
	try("conversions", func() bool { return any(1) == any("1") || any(1) == any(1.0) })
}
