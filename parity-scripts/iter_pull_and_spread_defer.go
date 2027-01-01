package main

import (
	"fmt"
	"iter"
	"maps"
	"slices"
)

func sum(xs ...int) {
	t := 0
	for _, x := range xs {
		t += x
	}
	fmt.Println("sum", len(xs), t)
}

type L[T any] struct{ xs []T }

func (l *L[T]) All() iter.Seq2[int, T] {
	return func(yield func(int, T) bool) {
		for i, x := range l.xs {
			if !yield(i, x) {
				return
			}
		}
	}
}
func Filter[T any](s iter.Seq[T], f func(T) bool) iter.Seq[T] {
	return func(yield func(T) bool) {
		for v := range s {
			if f(v) && !yield(v) {
				return
			}
		}
	}
}
func first[T any](s iter.Seq[T]) (T, bool) {
	for v := range s {
		return v, true
	}
	var z T
	return z, false
}

func main() {
	xs := []int{1, 2, 3}
	defer sum(xs...)
	done := make(chan bool)
	go func() { sum(xs...); done <- true }()
	<-done
	go func(ys ...int) { sum(ys...); done <- true }(xs...)
	<-done
	l := &L[string]{[]string{"a", "b"}}
	for i, s := range l.All() {
		fmt.Println(i, s)
	}
	next, stop := iter.Pull2(l.All())
	defer stop()
	for range 3 {
		i, s, ok := next()
		fmt.Printf("%d %q %v\n", i, s, ok)
	}
	ev := Filter(slices.Values(xs), func(i int) bool { return i > 9 })
	fmt.Println(first(ev))
	fmt.Println(slices.Collect(ev) == nil)
	m := map[string]int{"z": 1, "y": 2}
	fmt.Println(slices.Sorted(maps.Keys(m)))
	n2, s2 := iter.Pull(maps.Values(map[string]float64{}))
	fmt.Println(n2())
	s2()
}
