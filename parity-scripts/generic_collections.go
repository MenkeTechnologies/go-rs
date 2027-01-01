package main

import (
	"cmp"
	"errors"
	"fmt"
	"iter"
	"slices"
	"sort"
	"strings"
)

type Stack[T any] struct{ items []T }

func (s *Stack[T]) Push(v T) { s.items = append(s.items, v) }
func (s *Stack[T]) Pop() (T, error) {
	var zero T
	if len(s.items) == 0 {
		return zero, errors.New("empty")
	}
	v := s.items[len(s.items)-1]
	s.items = s.items[:len(s.items)-1]
	return v, nil
}

type LinkedList[T comparable] struct {
	head *lnode[T]
	size int
}
type lnode[T comparable] struct {
	val  T
	next *lnode[T]
}

func (l *LinkedList[T]) Add(v T) {
	n := &lnode[T]{val: v}
	if l.head == nil {
		l.head = n
	} else {
		c := l.head
		for c.next != nil {
			c = c.next
		}
		c.next = n
	}
	l.size++
}
func (l *LinkedList[T]) Find(v T) (int, bool) {
	i := 0
	for c := l.head; c != nil; c = c.next {
		if c.val == v {
			return i, true
		}
		i++
	}
	return -1, false
}
func (l *LinkedList[T]) All() iter.Seq2[int, T] {
	return func(yield func(int, T) bool) {
		i := 0
		for c := l.head; c != nil; c = c.next {
			if !yield(i, c.val) {
				return
			}
			i++
		}
	}
}

type Map[K cmp.Ordered, V any] struct {
	m    map[K]V
	keys []K
}

func NewMap[K cmp.Ordered, V any]() *Map[K, V] { return &Map[K, V]{m: make(map[K]V)} }
func (m *Map[K, V]) Set(k K, v V) {
	if _, ok := m.m[k]; !ok {
		m.keys = append(m.keys, k)
		sort.Slice(m.keys, func(i, j int) bool { return m.keys[i] < m.keys[j] })
	}
	m.m[k] = v
}
func (m *Map[K, V]) Get(k K) V { return m.m[k] }
func (m *Map[K, V]) Each(f func(K, V)) {
	for _, k := range m.keys {
		f(k, m.m[k])
	}
}

type Optional[T any] struct {
	v  *T
	ok bool
}

func Some[T any](v T) Optional[T] { return Optional[T]{&v, true} }
func None[T any]() Optional[T]    { return Optional[T]{} }
func (o Optional[T]) OrElse(d T) T {
	if o.ok {
		return *o.v
	}
	return d
}

type Set[T comparable] map[T]struct{}

func (s Set[T]) Add(v T)      { s[v] = struct{}{} }
func (s Set[T]) Has(v T) bool { _, ok := s[v]; return ok }
func (s Set[T]) Len() int     { return len(s) }
func MaxOf[T cmp.Ordered](a, b T) T {
	if a > b {
		return a
	}
	return b
}
func Keys[M ~map[K]V, K comparable, V any](m M) []K {
	r := make([]K, 0, len(m))
	for k := range m {
		r = append(r, k)
	}
	return r
}

type Num interface{ ~int | ~float64 }

func Avg[T Num](xs []T) float64 {
	var s T
	for _, x := range xs {
		s += x
	}
	return float64(s) / float64(len(xs))
}

type Pair[A, B any] struct {
	First  A
	Second B
}

func Zip[A, B any](a []A, b []B) []Pair[A, B] {
	n := min(len(a), len(b))
	r := make([]Pair[A, B], n)
	for i := range n {
		r[i] = Pair[A, B]{a[i], b[i]}
	}
	return r
}

type Tree[T cmp.Ordered] struct {
	l, r *Tree[T]
	v    T
}

func (t *Tree[T]) Insert(v T) *Tree[T] {
	if t == nil {
		return &Tree[T]{v: v}
	}
	switch {
	case v < t.v:
		t.l = t.l.Insert(v)
	case v > t.v:
		t.r = t.r.Insert(v)
	}
	return t
}
func (t *Tree[T]) Walk(yield func(T) bool) bool {
	return t == nil || t.l.Walk(yield) && yield(t.v) && t.r.Walk(yield)
}

type Event[T any] struct{ handlers []func(T) }

func (e *Event[T]) On(h func(T)) { e.handlers = append(e.handlers, h) }
func (e *Event[T]) Fire(v T) {
	for _, h := range e.handlers {
		h(v)
	}
}

type Result[T any] struct {
	Val T
	Err error
}

func main() {
	var s Stack[int]
	v, err := s.Pop()
	fmt.Println(v, err)
	s.Push(1)
	s.Push(2)
	v, err = s.Pop()
	fmt.Println(v, err, s)
	var ss Stack[string]
	sv, _ := ss.Pop()
	fmt.Printf("%q %T\n", sv, ss)
	l := &LinkedList[string]{}
	for _, w := range strings.Fields("a b c") {
		l.Add(w)
	}
	fmt.Println(l.Find("c"))
	fmt.Println(l.Find("z"))
	for i, v := range l.All() {
		if i == 2 {
			break
		}
		fmt.Print(i, v, " ")
	}
	fmt.Println(l.size)
	m := NewMap[string, int]()
	m.Set("z", 1)
	m.Set("a", 2)
	m.Each(func(k string, v int) { fmt.Print(k, "=", v, " ") })
	fmt.Println(m.Get("nope"), m.keys)
	m2 := NewMap[int, []string]()
	fmt.Println(m2.Get(3) == nil, len(m2.Get(3)))
	fmt.Println(Some(5).OrElse(1), None[int]().OrElse(7), None[string]().OrElse("d"))
	set := Set[string]{}
	set.Add("x")
	fmt.Println(set.Has("x"), set.Has("y"), set.Len(), set)
	fmt.Println(MaxOf(3, 4), MaxOf("a", "b"), MaxOf(2.5, 1))
	ks := Keys(map[string]int{"b": 1, "a": 2})
	slices.Sort(ks)
	fmt.Println(ks, Avg([]int{1, 2, 4}), Avg([]float64{1, 2}))
	fmt.Printf("%v %+v\n", Zip([]int{1, 2}, []string{"a", "b"}), Zip([]int{1, 2}, []string{"a", "b"}))
	var t *Tree[int]
	for _, v := range []int{5, 3, 8, 1, 5} {
		t = t.Insert(v)
	}
	t.Walk(func(v int) bool { fmt.Print(v, " "); return v < 5 })
	fmt.Println()
	var ev Event[string]
	ev.On(func(s string) { fmt.Println("got", s) })
	ev.Fire("hi")
	rs := []Result[int]{{Val: 1}, {Err: errors.New("bad")}}
	fmt.Println(rs)
	fmt.Printf("%+v %T %T\n", rs, rs[0], rs)
	var r Result[string]
	fmt.Printf("%+v %#v\n", r, Pair[string, int]{"a", 1})
	p := Pair[string, Pair[int, bool]]{"x", Pair[int, bool]{1, true}}
	fmt.Printf("%v %T\n", p, p)
	mm := map[string]Pair[int, int]{"k": {1, 2}}
	fmt.Println(mm["k"].First, mm["none"])
	arr := [2]Stack[int]{}
	arr[0].Push(4)
	fmt.Println(arr)
	x, err := arr[1].Pop()
	fmt.Println(x, err)
	ch := make(chan Result[float64], 1)
	ch <- Result[float64]{Val: 1.5}
	fmt.Println(<-ch)
	type loc[T any] struct{ x T }
	fmt.Println(loc[int]{3})
}
