// `&s` of a slice variable outlives the call it is handed to: stored in an
// interface, a struct and a map, it still rebinds `s`.
package main

import "fmt"

type list []string

func (l *list) String() string     { return fmt.Sprint(len(*l)) }
func (l *list) Set(s string) error { *l = append(*l, s); return nil }

type Value interface {
	String() string
	Set(string) error
}

type Flag struct {
	Name  string
	Value Value
}

type FS struct{ m map[string]*Flag }

func (f *FS) Var(v Value, n string) {
	fl := &Flag{n, v}
	f.m[n] = fl
}

func main() {
	var l list
	var v Value = &l
	v.Set("a")
	fmt.Println(l, v)
	fs := &FS{m: map[string]*Flag{}}
	fs.Var(&l, "l")
	fs.m["l"].Value.Set("b")
	fmt.Println(l)
	var k list
	fs.Var(&k, "k")
	fs.m["k"].Value.Set("b")
	fs.m["k"].Value.Set("c")
	fmt.Println(k, len(k))
}
