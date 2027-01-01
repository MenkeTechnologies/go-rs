package main

import (
	"errors"
	"fmt"
	"sort"
	"strings"
	"sync"
)

type Event struct {
	Name string
	At   int
}

type Repo[ID comparable, E any] interface {
	Get(ID) (E, error)
	Put(ID, E)
}
type memRepo[ID comparable, E any] struct {
	mu sync.Mutex
	m  map[ID]E
}

func NewRepo[ID comparable, E any]() Repo[ID, E] {
	return &memRepo[ID, E]{m: map[ID]E{}}
}

var ErrNF = errors.New("not found")

func (r *memRepo[ID, E]) Get(id ID) (E, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	e, ok := r.m[id]
	if !ok {
		var z E
		return z, fmt.Errorf("id %v: %w", id, ErrNF)
	}
	return e, nil
}
func (r *memRepo[ID, E]) Put(id ID, e E) { r.mu.Lock(); r.m[id] = e; r.mu.Unlock() }

type Heap[T any] struct {
	data []T
	less func(a, b T) bool
}

func (h *Heap[T]) Push(v T) {
	h.data = append(h.data, v)
	i := len(h.data) - 1
	for i > 0 {
		p := (i - 1) / 2
		if !h.less(h.data[i], h.data[p]) {
			break
		}
		h.data[i], h.data[p] = h.data[p], h.data[i]
		i = p
	}
}
func (h *Heap[T]) Pop() (T, bool) {
	var zero T
	if len(h.data) == 0 {
		return zero, false
	}
	top := h.data[0]
	n := len(h.data) - 1
	h.data[0] = h.data[n]
	h.data = h.data[:n]
	i := 0
	for {
		l, r, m := 2*i+1, 2*i+2, i
		if l < n && h.less(h.data[l], h.data[m]) {
			m = l
		}
		if r < n && h.less(h.data[r], h.data[m]) {
			m = r
		}
		if m == i {
			break
		}
		h.data[i], h.data[m] = h.data[m], h.data[i]
		i = m
	}
	return top, true
}

func GroupBy[T any, K comparable](xs []T, key func(T) K) map[K][]T {
	out := make(map[K][]T)
	for _, x := range xs {
		out[key(x)] = append(out[key(x)], x)
	}
	return out
}

type Either[L, R any] struct {
	left  *L
	right *R
}

func Left[L, R any](l L) Either[L, R]  { return Either[L, R]{left: &l} }
func Right[L, R any](r R) Either[L, R] { return Either[L, R]{right: &r} }
func (e Either[L, R]) Fold(f func(L) string, g func(R) string) string {
	if e.left != nil {
		return f(*e.left)
	}
	return g(*e.right)
}

type Vec[T ~int | ~float64] []T

func (v Vec[T]) Dot(o Vec[T]) (s T) {
	for i := range v {
		s += v[i] * o[i]
	}
	return
}
func (v Vec[T]) String() string {
	parts := make([]string, len(v))
	for i, x := range v {
		parts[i] = fmt.Sprint(x)
	}
	return "<" + strings.Join(parts, " ") + ">"
}

type Observer[T any] func(T)
type Subject[T any] struct{ obs []Observer[T] }

func (s *Subject[T]) Attach(o Observer[T]) { s.obs = append(s.obs, o) }
func (s *Subject[T]) Notify(v T) {
	for _, o := range s.obs {
		o(v)
	}
}

type Graph[K comparable] struct{ adj map[K][]K }

func (g *Graph[K]) Edge(a, b K) {
	if g.adj == nil {
		g.adj = make(map[K][]K)
	}
	g.adj[a] = append(g.adj[a], b)
	g.adj[b] = append(g.adj[b], a)
}
func (g *Graph[K]) BFS(s K, visit func(K)) {
	seen := map[K]bool{s: true}
	q := []K{s}
	for len(q) > 0 {
		n := q[0]
		q = q[1:]
		visit(n)
		for _, m := range g.adj[n] {
			if !seen[m] {
				seen[m] = true
				q = append(q, m)
			}
		}
	}
}

func main() {
	r := NewRepo[int, Event]()
	r.Put(1, Event{"a", 2})
	e, err := r.Get(1)
	fmt.Println(e, err)
	e, err = r.Get(2)
	fmt.Println(e, err, errors.Is(err, ErrNF))
	fmt.Printf("%T\n", r)
	h := &Heap[Event]{less: func(a, b Event) bool { return a.At < b.At }}
	for i, n := range []string{"x", "y", "z"} {
		h.Push(Event{n, (i * 7) % 3})
	}
	for {
		v, ok := h.Pop()
		if !ok {
			fmt.Println(v, ok)
			break
		}
		fmt.Print(v, " ")
	}
	g := GroupBy([]string{"aa", "b", "cc"}, func(s string) int { return len(s) })
	fmt.Println(g)
	l := Left[int, string](4)
	rr := Right[int, string]("no")
	f := func(i int) string { return fmt.Sprint("L", i) }
	gg := func(s string) string { return "R" + s }
	fmt.Println(l.Fold(f, gg), rr.Fold(f, gg))
	v := Vec[float64]{1, 2}
	fmt.Println(v, v.Dot(Vec[float64]{3, 4}), Vec[int]{1}.Dot(Vec[int]{5}))
	fmt.Printf("%v %T %d\n", v, v, Vec[int]{7})
	var s Subject[int]
	sum := 0
	s.Attach(func(i int) { sum += i })
	s.Attach(func(i int) { sum += i * 10 })
	s.Notify(3)
	fmt.Println(sum)
	var gr Graph[string]
	gr.Edge("a", "b")
	gr.Edge("a", "c")
	gr.Edge("c", "d")
	gr.BFS("a", func(k string) { fmt.Print(k, " ") })
	fmt.Println()
	ks := []string{}
	for k := range gr.adj {
		ks = append(ks, k)
	}
	sort.Strings(ks)
	fmt.Println(ks)
	var any1 any = Vec[int]{1, 2}
	switch x := any1.(type) {
	case Vec[float64]:
		fmt.Println("f", x)
	case Vec[int]:
		fmt.Println("i", x, len(x))
	}
	_, isStr := any1.(fmt.Stringer)
	fmt.Println(isStr)
	defer func() { fmt.Println(recover()) }()
	_ = any1.(Vec[float64])
}
