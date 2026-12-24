package main

import "fmt"

type Value any
type Num float64
type Day int

func (d Day) String() string { return [...]string{"Mon", "Tue"}[d] }

type E interface{ Eval() (Value, error) }
type S interface{ Log(f string, args ...any) string }
type L struct{}

func (L) Log(f string, args ...any) string { return fmt.Sprintf(f, args...) }

func (n Num) Eval() (Value, error) { return n, nil }

type T struct{ n int }

func main() {
	v, err := []E{Num(1)}[0].Eval()
	fmt.Printf("%T %v\n", v, err)
	var s S = L{}
	fmt.Println(s.Log("%v-%T", Day(1), uint8(3)), s.Log("x"))
	m := map[Day]int{0: 5}
	for k, v := range m {
		var a any = k
		_, ok := a.(Day)
		fmt.Println(k, v, ok)
	}
	for _, p := range []*T{{1}, {2}} {
		var a any = p
		_, ok := a.(*T)
		p.n *= 2
		fmt.Println(*p, ok)
	}
	for i := range uint8(2) {
		fmt.Printf("%T %v;", i, i)
	}
	for i, r := range "hé" {
		var a, b any = i, r
		fmt.Printf("%T %T;", a, b)
	}
	fmt.Println()
}
