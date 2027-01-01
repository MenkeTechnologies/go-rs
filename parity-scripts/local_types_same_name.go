package main

import "fmt"

func f() {
	type T struct{ X int }
	fmt.Printf("%+v %T\n", T{1}, T{1})
}
func g() {
	type T struct{ Y string }
	fmt.Printf("%+v %T\n", T{"a"}, T{"a"})
}

type Pair[K comparable, V any] struct {
	Key K
	Val V
}
type Node[T any] struct{ v T }

func Ptr[T any](v T) *T { return &v }

func main() {
	p := Ptr(3)
	*p = 4
	*p++
	q := Ptr("s")
	*q += "x"
	fmt.Println(*p, *q, *Ptr(2.5))
	f()
	g()
	fmt.Printf("%T\n", []Pair[string, int]{})
	var v any = &Node[float64]{}
	_, ok := v.(*Node[int])
	fmt.Println(ok)
	switch v.(type) {
	case *Node[int]:
		fmt.Println("int")
	case *Node[float64]:
		fmt.Println("float")
	}
	fmt.Printf("%w\n", fmt.Errorf("gone"))
	fmt.Println(-float32(0))
	x := map[string]Pair[int, []string]{}
	fmt.Printf("%T %T\n", x, x["a"])
}
