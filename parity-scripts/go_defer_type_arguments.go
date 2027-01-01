package main

import (
	"fmt"
	"iter"
	"sync"
)

func zeroOf[T any](out chan T) { var z T; out <- z }
func show[T any](v T)          { var z T; fmt.Println(v, z) }
func Count(n int) iter.Seq[int] {
	return func(yield func(int) bool) {
		for i := range n {
			if !yield(i) {
				return
			}
		}
	}
}
func Apply[T any](v T, f func(T) T) T { return f(v) }
func id[T any](v T) T                 { var z T; _ = z; return v }

type Num interface{ ~int | ~float64 }

func dbl[T Num](v T) T { return v * 2 }

func main() {
	c := make(chan int)
	go zeroOf(c)
	fmt.Println(<-c)
	go zeroOf[int](c)
	fmt.Println(<-c)
	func() { defer show("x") }()
	func() { defer show[int](3) }()
	next, stop := iter.Pull(Count(1))
	fmt.Println(next())
	fmt.Println(next())
	stop()
	fmt.Println(Apply(3, dbl), Apply(1.5, dbl[float64]), Apply("s", id))
	fs := []func(int) int{dbl[int], id[int]}
	fmt.Println(fs[0](4), fs[1](5))
	p := sync.Pool{New: func() any { return new(int) }}
	fmt.Println(*p.Get().(*int))
	var once = sync.OnceValue(func() int { return 7 })
	fmt.Println(once())
}
