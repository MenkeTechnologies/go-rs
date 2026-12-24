// `new(T)` of slices, maps, arrays, pointers, functions, channels, interfaces.
package main

import "fmt"

type S []int
type M map[string]int
type A [2]int

func (a *A) set(i int) { a[i] = 7 }

func main() {
	p := new(int)
	*p = 4
	fmt.Println(*p)
	q := new([]int)
	*q = append(*q, 1)
	fmt.Println(*q)
	s := new(S)
	*s = append(*s, 2)
	fmt.Printf("%T %v\n", s, *s)
	m := new(M)
	fmt.Println(*m == nil)
	*m = M{"a": 1}
	fmt.Printf("%T %v\n", m, *m)
	a := new(A)
	a.set(1)
	fmt.Printf("%T %v\n", a, *a)
	pp := new(*int)
	*pp = p
	**pp = 9
	fmt.Println(*p)
	e := new(error)
	fmt.Println(*e == nil)
	f := new(func() int)
	*f = func() int { return 3 }
	fmt.Println((*f)())
	c := new(chan int)
	*c = make(chan int, 1)
	*c <- 5
	fmt.Println(<-*c)
	i := new(any)
	*i = "x"
	fmt.Println(*i)
}
