package main

import (
	"errors"
	"fmt"
)

type Num int

func (n Num) String() string { return "num" }

type MyErr struct{ s string }

func (e *MyErr) Error() string { return e.s }

type Code int

func (c Code) Error() string { return fmt.Sprint("code ", int(c)) }

func two() (Num, Code)          { return 3, 4 }
func bytes2() ([]byte, *MyErr)  { return []byte("hi"), &MyErr{"m"} }
func w() (any, error)           { return two() }
func x() (v any, err error)     { return two() }
func y() (any, error)           { return bytes2() }
func z() (int64, error)         { return 7, nil }
func zz() (any, any)            { return z() }

func main() {
	a, e := w()
	_, ok := a.(Num)
	var c Code
	fmt.Println(a, e, ok, errors.As(e, &c), c)
	a, e = x()
	fmt.Printf("%T %T\n", a, e)
	a, e = y()
	fmt.Printf("%T %T %s\n", a, e, a)
	q, r := zz()
	fmt.Printf("%T %v\n", q, r)
	var i, j any = z()
	fmt.Printf("%T %v\n", i, j)
	i, j = two()
	fmt.Printf("%T %T\n", i, j)
	show(two())
}
func show(a, b any) { fmt.Printf("%T %T\n", a, b) }
