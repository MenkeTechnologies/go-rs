package main

import "fmt"

type celsius float64
type handler func(int) int
type ints []int

func main() {
	b := []byte{1, 2, 3, 4, 5}
	p := (*[4]byte)(b)
	p[0] = 42
	fmt.Println(b, *p, len(p))
	var temp float64 = 36.6
	c := (celsius)(temp)
	fmt.Printf("%T %v\n", c, c)
	s := ([]byte)("hey")
	fmt.Println(s, (string)(s), ([]rune)("hé"))
	f := (func(int) int)(handler(func(n int) int { return n + 1 }))
	fmt.Println(f(4))
	xs := ([]int)(ints{3, 4})
	fmt.Println(xs, len(xs))
	ch := (chan int)(make(chan int, 1))
	ch <- 5
	fmt.Println(<-ch)
	var np = (*celsius)(nil)
	fmt.Println(np == nil)
}

func init() {
	s := []int{7, 8, 9}
	q := (*[2]int)(s[1:])
	q[1]++
	for i, v := range q {
		fmt.Print(i, "=", v, " ")
	}
	fmt.Println(s, *q)
	defer func() { fmt.Println(recover()) }()
	_ = (*[4]int)(s)
}
