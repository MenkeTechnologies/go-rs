// A method of a generic type works at the type arguments its receiver was
// instantiated with: zero values, make, conversions and dynamic types.
package main

import (
	"errors"
	"fmt"
)

type Number interface{ ~int | ~float64 | ~uint8 }

type Stack[T any] struct{ items []T }

func (s *Stack[T]) Push(v T) { s.items = append(s.items, v) }

func (s *Stack[T]) Pop() (T, bool) {
	var zero T
	if len(s.items) == 0 {
		return zero, false
	}
	v := s.items[len(s.items)-1]
	s.items = s.items[:len(s.items)-1]
	return v, true
}

func (s *Stack[T]) Peek() (v T, err error) {
	if len(s.items) == 0 {
		err = errors.New("empty")
		return
	}
	return s.items[len(s.items)-1], nil
}

type Ring[T Number] struct {
	buf  []T
	next int
}

func NewRing[T Number](n int) *Ring[T] { return &Ring[T]{buf: make([]T, n)} }

func (r *Ring[T]) Add(v T) {
	r.buf[r.next%len(r.buf)] = v
	r.next++
}

func (r *Ring[T]) Mean() T {
	var sum T
	for _, v := range r.buf {
		sum += v
	}
	return sum / T(len(r.buf))
}

func (r *Ring[T]) Any() any {
	var v T
	return v
}

type Point struct{ X, Y int }

func main() {
	var ints Stack[int]
	fmt.Println(ints.Pop())
	ints.Push(3)
	fmt.Println(ints.Pop())
	words := &Stack[string]{}
	w, ok := words.Pop()
	fmt.Printf("%q %v\n", w, ok)
	fmt.Println(words.Peek())
	pts := new(Stack[Point])
	p, ok := pts.Pop()
	fmt.Println(p, p.X, ok)
	ptrs := Stack[*Point]{}
	q, _ := ptrs.Pop()
	fmt.Println(q == nil)

	r := NewRing[int](4)
	f := NewRing[float64](4)
	b := NewRing[uint8](2)
	for i := 1; i <= 6; i++ {
		r.Add(i)
		f.Add(float64(i))
		b.Add(uint8(i * 50))
	}
	fmt.Println(r.Mean(), f.Mean(), b.Mean(), r.buf, f.buf, b.buf)
	fmt.Printf("%T %T %T\n", r.Any(), f.Any(), b.Any())
}
