// The capacity operand of `make([]T, n, c)` is an expression like any other:
// a closure, a deferred call or a goroutine that names a variable only there
// captures it.
package main

import "fmt"

func main() {
	n := 5
	f := func() []int { return make([]int, 0, n) }
	s := f()
	fmt.Println(len(s), cap(s))

	g := func(k int) func() int {
		return func() int { return cap(make([]byte, 1, k*2)) }
	}
	fmt.Println(g(4)())

	for i := 1; i < 3; i++ {
		defer func() { fmt.Println("deferred", cap(make([]int, 0, i))) }()
	}

	done := make(chan int)
	m := 7
	go func() { done <- cap(make([]string, 0, m)) }()
	fmt.Println(<-done)
}
