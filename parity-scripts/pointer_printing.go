package main

import (
	"errors"
	"fmt"
	"strconv"
)

type point struct {
	X int
	S string
}

type counter struct{ N int }

func (c *counter) Inc()    { c.N++ }
func (c counter) Get() int { return c.N }

func main() {
	// A pointer operand prints as `&` and its pointee; `%T` names it `*T`.
	p := &point{1, "a"}
	q := new(point)
	fmt.Printf("%T %T\n", p, q)
	fmt.Printf("%v %+v\n", p, q)
	fmt.Printf("%#v\n", p)
	fmt.Println(p, *p)
	fmt.Print(p, "\n")
	fmt.Println(fmt.Sprint(p), fmt.Sprintln(q) == "&{0 }\n")

	// `&x` of a slice or map variable, and `*p` read back through it.
	s := []int{1, 2}
	ps := &s
	t := *ps
	fmt.Println(ps, *ps, t)
	m := map[string]int{"a": 1}
	pm := &m
	fmt.Println(pm, *pm)
	fmt.Printf("%T %T\n", pm, *pm)

	// `(*p).f` and `(*p).M()` act on the pointee.
	c := &counter{1}
	(*c).N = 5
	(*c).Inc()
	v := *c
	v.N = 100
	fmt.Println(c.N, (*c).Get(), v.N, *c, c)

	// The error types `errors.New`, `fmt.Errorf` and `strconv` return.
	base := errors.New("base")
	e1 := fmt.Errorf("plain %d", 1)
	e2 := fmt.Errorf("wrap: %w", base)
	e3 := fmt.Errorf("two: %w %w", base, e1)
	_, err := strconv.Atoi("x")
	fmt.Printf("%T %T %T %T %T %T\n", base, e1, e2, e3, err, strconv.ErrSyntax)
}
