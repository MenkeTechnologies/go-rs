package main

import "fmt"

type T struct {
	k    int
	l, r *T
}

func (t *T) String() string { return fmt.Sprint(t.k) }

func insert(root **T, k int) {
	p := root
	for *p != nil {
		if k < (*p).k {
			p = &(*p).l
		} else {
			p = &(*p).r
		}
	}
	*p = &T{k: k}
}
func walk(t *T) {
	if t != nil {
		walk(t.l)
		fmt.Print(t.k, " ")
		walk(t.r)
	}
}
func grow(xs *[]int) { *xs = append(*xs, 1) }

type H struct{ xs []int; m map[string]int; s string }

func setm(m *map[string]int) { *m = map[string]int{"z": 1} }

func main() {
	var root *T
	for _, k := range []int{5, 2, 8, 1} {
		insert(&root, k)
	}
	walk(root)
	fmt.Println()
	var h H
	grow(&h.xs)
	grow(&h.xs)
	setm(&h.m)
	ps := &h.s
	*ps += "hi"
	fmt.Println(h.xs, h.m, h.s)
	arr := []string{"a", "b"}
	q := &arr[1]
	*q = "c"
	fmt.Println(arr)
	var e error
	pe := &e
	*pe = fmt.Errorf("x")
	fmt.Println(e)
	var f func() int
	pf := &f
	*pf = func() int { return 4 }
	fmt.Println(f())
}
