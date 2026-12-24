package main

import "fmt"

type Node[K comparable, V any] struct {
	key  K
	val  V
	next *Node[K, V]
}

type Pair[A, B any] struct {
	First  A
	Second B
}

// An unnamed parameter list whose types carry several type arguments.
type visitor[K comparable, V any] func(*Node[K, V], Pair[K, V]) bool

type base[T any] struct{ items []T }

func (b *base[T]) add(v T)  { b.items = append(b.items, v) }
func (base[T]) kind() string { return "base" }

// Embedded generic fields are named for the bare type.
type named[T any] struct {
	base[T]
	*Pair[string, T]
	label string
}

func walk(n *Node[string, int], f visitor[string, int]) int {
	c := 0
	for ; n != nil; n = n.next {
		if !f(n, Pair[string, int]{n.key, n.val}) {
			break
		}
		c++
	}
	return c
}

func apply(
	f func(Pair[string, int], int) int,
	p Pair[string, int],
) int {
	return f(p, 10)
}

func main() {
	list := &Node[string, int]{"a", 1, &Node[string, int]{"b", 2, &Node[string, int]{"c", 3, nil}}}
	n := walk(list, func(n *Node[string, int], p Pair[string, int]) bool {
		fmt.Println(n.key, n.val, p)
		return n.val < 2
	})
	fmt.Println(n)
	x := named[int]{label: "L", Pair: &Pair[string, int]{"k", 9}}
	x.add(4)
	x.add(5)
	fmt.Println(x.items, x.base.items, x.kind(), x.label, x.First, x.Pair.Second)
	fmt.Println(apply(func(p Pair[string, int], k int) int { return p.Second * k }, Pair[string, int]{"z", 6}))
}
