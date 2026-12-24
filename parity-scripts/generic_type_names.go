// %T and %#v of an instantiated generic struct list its type arguments.
package main

import "fmt"

type Point struct{ X, Y int }

type Pair[K comparable, V any] struct {
	Key K
	Val V
}

func (p Pair[K, V]) Swap() Pair[string, K] { return Pair[string, K]{fmt.Sprint(p.Val), p.Key} }

type Node[T any] struct {
	val  T
	next *Node[T]
}

func Cons[T any](v T, n *Node[T]) *Node[T] { return &Node[T]{v, n} }

func (n *Node[T]) String() string { return fmt.Sprintf("%T(%v)", n.val, n.val) }

func main() {
	p := Pair[string, int]{"a", 1}
	fmt.Printf("%T %#v\n", p, p)
	fmt.Printf("%T %v\n", p.Swap(), Pair[Point, []byte]{Val: []byte("x")})
	q := p
	fmt.Printf("%T %T\n", q, &q)
	fmt.Printf("%T\n", Pair[*Point, map[string][]Point]{})
	n := Cons(Point{1, 2}, nil)
	fmt.Printf("%T %v\n", n, n)
	fmt.Printf("%T %v\n", Cons(int8(3), nil), Cons("s", Cons("t", nil)))
	var v any = Cons(2.5, nil)
	f, ok := v.(*Node[float64])
	fmt.Println(f, ok)
}
