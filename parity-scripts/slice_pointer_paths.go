// Every way a pointer to a slice variable reaches a pointer method.
package main

import "fmt"

type list []string

func (l *list) Set(s string) { *l = append(*l, s) }

func main() {
	var l list
	p := &l
	p.Set("a")
	fmt.Println(l, len(*p))
	var k []string
	q := &k
	*q = append(*q, "z")
	fmt.Println(k)
	var m list
	m.Set("x")
	fmt.Println(m)
	var n list
	(&n).Set("x")
	fmt.Println(n)
	var o list
	func(p *list) { p.Set("x") }(&o)
	fmt.Println(o)
	var r list
	var e any = &r
	e.(*list).Set("y")
	fmt.Println(r)
	var t list
	func(a any) { a.(interface{ Set(string) }).Set("w") }(&t)
	fmt.Println(t)
}
