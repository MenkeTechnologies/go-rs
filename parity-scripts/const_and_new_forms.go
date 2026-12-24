package main

import "fmt"

const a, b = 1, "two"

const lo, hi int64 = -5, 1 << 40

type opts struct {
	Limit *int
	Name  *string
}

type point struct{ X, Y int }

func double(n int) int { return n * 2 }

func main() {
	const x, y = 2.5, 'c'
	fmt.Println(a, b, lo, hi, x, y)
	o := opts{Limit: new(double(21)), Name: new("gopher")}
	fmt.Println(*o.Limit, *o.Name)
	*o.Limit += 1
	fmt.Println(*o.Limit)
	p := new(point{1, 2})
	q := p
	q.X = 9
	fmt.Println(*p, p.X, p == q)
	z := new(int)
	*z++
	fmt.Println(*z)
	switch n := *z; {
	case
		n > 5:
		fmt.Println("big")
	case
		n == 1,
		n == 2:
		fmt.Println("small")
	}
}
