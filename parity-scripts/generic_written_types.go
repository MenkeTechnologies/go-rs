package main

import (
	"fmt"
	"sort"
)

type Stack[T any] struct{ xs []T }

func (s *Stack[T]) Push(x T) { s.xs = append(s.xs, x) }

func Drain[T any](s *Stack[T]) (out []T, last T) {
	for _, x := range s.xs {
		out = append(out, x)
	}
	s.xs = nil
	return
}
func FirstOr[T any](s *Stack[T]) T {
	if len(s.xs) > 0 {
		return s.xs[0]
	}
	var z T
	return z
}
func SortedKeys[M ~map[K]V, K ~string, V any](m M) []K {
	ks := make([]K, 0, len(m))
	for k := range m {
		ks = append(ks, k)
	}
	sort.Slice(ks, func(i, j int) bool { return ks[i] < ks[j] })
	return ks
}
func Lookup[M ~map[K]V, K comparable, V any](m M, k K) (V, bool) {
	v, ok := m[k]
	return v, ok
}
func Compose[A, B, C any](f func(A) B, g func(B) C) func(A) C {
	return func(a A) C { return g(f(a)) }
}
func Fold[T, A any](xs []T, f func(A, T) A) A {
	var acc A
	for _, x := range xs {
		acc = f(acc, x)
	}
	return acc
}
func Must[T any](v T, err error) T {
	if err != nil {
		panic(err)
	}
	return v
}

type P struct{ X, Y int }

func Find[T any](xs []T, pred func(T) bool) (T, bool) {
	for _, x := range xs {
		if pred(x) {
			return x, true
		}
	}
	var zero T
	return zero, false
}
func Memo[K comparable, V any](f func(K) V) func(K) V {
	c := map[K]V{}
	return func(k K) V {
		if v, ok := c[k]; ok {
			return v
		}
		v := f(k)
		c[k] = v
		return v
	}
}

func main() {
	s := &Stack[int]{}
	fmt.Println(FirstOr(s))
	s.Push(4)
	fmt.Println(Drain(s))
	o, l := Drain(&Stack[P]{})
	fmt.Println(o == nil, l, l.X)
	fmt.Println(SortedKeys(map[string]int{"b": 1, "a": 2}))
	v, ok := Lookup(map[string]float64{}, "x")
	fmt.Println(v, ok)
	pv, ok := Lookup(map[string]P{}, "x")
	fmt.Println(pv, ok)
	f := Compose(func(i int) string { return fmt.Sprint(i) }, func(s string) []byte { return []byte(s + "!") })
	fmt.Println(string(f(4)))
	fmt.Println(Fold([]int{1, 2, 3}, func(a string, x int) string { return a + fmt.Sprint(x) }))
	fmt.Println(Fold([]string{"a", "bc"}, func(a int, x string) int { return a + len(x) }))
	fmt.Println(Fold([]P{}, func(a P, x P) P { return x }))
	fmt.Println(Must(fmt.Sprint("ok"), nil))
	p, ok := Find([]P{{1, 2}, {3, 4}}, func(p P) bool { return p.X == 9 })
	fmt.Println(p, ok)
	n, ok := Find([]string{"a"}, func(s string) bool { return s == "q" })
	fmt.Printf("%q %v\n", n, ok)
	var fib func(int) int
	fib = Memo(func(n int) int {
		if n < 2 {
			return n
		}
		return fib(n-1) + fib(n-2)
	})
	fmt.Println(fib(50))
	a, b := Fold([]int{}, func(a float64, x int) float64 { return a }), Fold([]int{}, func(a bool, x int) bool { return a })
	fmt.Println(a, b)
}
