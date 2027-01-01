package main

import "fmt"

type Shape interface{ Area() float64 }
type Sq struct{ s float64 }

func (q Sq) Area() float64 { return q.s * q.s }

type Number interface {
	~int | ~int8 | ~int16 | ~int32 | ~int64 | ~float32 | ~float64
}

func SumMap[K comparable, V Number](m map[K]V) V {
	var s V
	for _, v := range m {
		s += v
	}
	return s
}
func Ptr[T any](v T) *T { return &v }
func Zero[T any]() T {
	var z T
	return z
}
func Describe[T any](v T) string {
	switch x := any(v).(type) {
	case int:
		return fmt.Sprint("int ", x)
	case string:
		return "string " + x
	case []int:
		return fmt.Sprint("slice ", len(x))
	case fmt.Stringer:
		return "stringer " + x.String()
	}
	return fmt.Sprintf("other %T", v)
}
func Apply[T any, R any](v T, fs ...func(T) R) []R {
	var out []R
	for _, f := range fs {
		out = append(out, f(v))
	}
	return out
}

type Int8 int8
type Celsius float64

func (c Celsius) String() string { return fmt.Sprintf("%.1fC", float64(c)) }

func TotalArea[S Shape](xs []S) (t float64) {
	for _, x := range xs {
		t += x.Area()
	}
	return t
}

type Queue[T any] struct {
	ch chan T
}

func NewQueue[T any](n int) *Queue[T] { return &Queue[T]{make(chan T, n)} }
func (q *Queue[T]) Put(v T)           { q.ch <- v }
func (q *Queue[T]) Get() (v T, ok bool) {
	select {
	case v = <-q.ch:
		return v, true
	default:
		return v, false
	}
}

type Matrix[T Number] [][]T

func (m Matrix[T]) Mul(o Matrix[T]) Matrix[T] {
	r := make(Matrix[T], len(m))
	for i := range m {
		r[i] = make([]T, len(o[0]))
		for j := range o[0] {
			for k := range o {
				r[i][j] += m[i][k] * o[k][j]
			}
		}
	}
	return r
}

type Cache[K comparable, V any] struct {
	data  map[K]V
	order []K
	cap   int
	onEv  func(K, V)
}

func NewCache[K comparable, V any](cap int, f func(K, V)) *Cache[K, V] {
	return &Cache[K, V]{data: map[K]V{}, cap: cap, onEv: f}
}
func (c *Cache[K, V]) Put(k K, v V) {
	if len(c.order) == c.cap {
		old := c.order[0]
		c.order = c.order[1:]
		if c.onEv != nil {
			c.onEv(old, c.data[old])
		}
		delete(c.data, old)
	}
	c.data[k] = v
	c.order = append(c.order, k)
}

func main() {
	fmt.Println(SumMap(map[string]int{"a": 1, "b": 2}), SumMap(map[int]float64{1: 1.5}))
	p := Ptr(3)
	*p++
	fmt.Println(*p, *Ptr("s"))
	fmt.Println(Zero[int](), Zero[string]() == "", Zero[*int]() == nil, Zero[[]int]() == nil, Zero[Sq]())
	fmt.Println(Describe(1), Describe("a"), Describe([]int{1}), Describe(Celsius(3)), Describe(2.5), Describe(Int8(3)))
	fmt.Println(Apply(3, func(i int) string { return fmt.Sprint(i) }, func(i int) string { return fmt.Sprint(i * 2) }))
	fmt.Println(TotalArea([]Sq{{1}, {2}}), TotalArea([]Shape{Sq{3}}))
	q := NewQueue[int](2)
	q.Put(4)
	fmt.Println(q.Get())
	fmt.Println(q.Get())
	a := Matrix[int]{{1, 2}, {3, 4}}
	fmt.Println(a.Mul(a))
	var x int8 = 100
	fmt.Println(SumMap(map[int]int8{1: x, 2: x}), SumMap(map[int]Int8{1: 100, 2: 100}))
	fmt.Println(SumMap(map[int]float32{1: 0.1, 2: 0.2}))
	c := NewCache(1, func(k string, v int) { fmt.Println("evict", k, v) })
	c.Put("a", 1)
	c.Put("b", 2)
	fmt.Println(c.data)
	f := Zero[int]
	fmt.Println(f())
	g := Describe[string]
	fmt.Println(g("q"))
	fmt.Printf("%T %T %T\n", q, a, c)
	var z Cache[string, int]
	fmt.Println(z.data["a"], z.cap, z.onEv == nil)
}
