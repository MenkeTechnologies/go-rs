package main

import (
	"errors"
	"fmt"
)

type E struct{ code int }

func (e *E) Error() string { return fmt.Sprint("code ", e.code) }

type Quiet struct{}

func (q *Quiet) Error() string { return "quiet" }

type N struct{ v int }

func (n *N) String() string {
	if n == nil {
		return "nil-N"
	}
	return fmt.Sprint("N", n.v)
}

type V struct{ v int }

func (v V) String() string { return "V" }

type plain struct{ a int }

func find(bad bool) error {
	var e *E
	if bad {
		e = &E{3}
	}
	return e
}
func retnil() error { return nil }
func retptr() *E    { return nil }
func show(s fmt.Stringer) {
	fmt.Println(s == nil, s)
}

type holder struct {
	err error
	s   fmt.Stringer
}

func main() {
	err := find(false)
	fmt.Println(err != nil, err == nil)
	fmt.Println(err)
	fmt.Printf("%T %v %+v\n", err, err, err)
	_, ok := err.(*E)
	fmt.Println(ok)
	var t *E
	fmt.Println(errors.As(err, &t), t == nil)
	fmt.Println(find(true), retnil() == nil)
	var err2 error = retptr()
	fmt.Println(err2 == nil, err2 == err)
	var err3 error
	err3 = retptr()
	fmt.Println(err3 == nil)
	var q *Quiet
	var qe error = q
	fmt.Println(qe, qe.Error(), qe == nil)
	var n *N
	show(n)
	fmt.Println(n)
	h := holder{err: q, s: n}
	fmt.Println(h.err == nil, h.s == nil, h.s.String())
	var p *plain
	var a any = p
	fmt.Println(a == nil, a, p == nil)
	switch x := a.(type) {
	case nil:
		fmt.Println("nil")
	case *plain:
		fmt.Println("*plain", x == nil)
	}
	if pp, ok := a.(*plain); ok {
		fmt.Println("asserted", pp == nil)
	}
	list := []any{p, n, nil, 3}
	for _, l := range list {
		fmt.Print(l == nil, " ")
	}
	fmt.Println(list)
	m := map[string]error{"a": t}
	fmt.Println(m["a"] == nil, m["b"] == nil)
	ch := make(chan error, 1)
	ch <- retptr()
	fmt.Println(<-ch == nil)
	e1, e2 := error(retptr()), error(nil)
	fmt.Println(e1 == nil, e2 == nil)
	fmt.Printf("%#v\n", a)
	var v *V
	var vs fmt.Stringer = v
	fmt.Println(vs == nil, vs)
	func() {
		defer func() { fmt.Println("rec", recover()) }()
		fmt.Println(err.Error())
	}()
	func() {
		defer func() { fmt.Println("rec", recover()) }()
		_ = vs.String()
	}()
	fmt.Println("done")
}
