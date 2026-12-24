// A pointer to a slice or map variable rebinds the variable wherever the
// pointer went: a struct field, a map, a closure, a goroutine, a second pointer.
package main

import "fmt"

type W struct{ out *[]int }

var g []int
var gm = map[string]int{"a": 1}

func add(p *[]int, v int) { *p = append(*p, v) }

func main() {
	var s []int
	w := W{&s}
	*w.out = append(*w.out, 1)
	fmt.Println(s)
	m := map[string]*[]int{"k": &s}
	*m["k"] = append(*m["k"], 2)
	fmt.Println(s)
	p1, p2 := &s, &s
	*p1 = append(*p1, 3)
	fmt.Println(*p2, p1 == p2)
	t := s
	func() { *p1 = append(*p1, 4) }()
	fmt.Println(s, t)
	done := make(chan bool)
	go func(p *[]int) { add(p, 5); done <- true }(&s)
	<-done
	func() { defer add(&s, 6) }()
	fmt.Println(s)
	add(&g, 1)
	pg := &g
	*pg = append(*pg, 2)
	fmt.Println(g)
	q := &gm
	*q = map[string]int{"z": 2}
	fmt.Println(gm)
}
