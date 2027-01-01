package main

import "fmt"

type Shape interface{ Area() float64 }
type Sq struct{}

func (Sq) Area() float64 { return 1 }

type Ci struct{}

func (*Ci) Area() float64 { return 1 }

type In int

func try(f func()) {
	defer func() { fmt.Println(recover()) }()
	f()
}
func main() {
	var a any = "s"
	var s Shape = Sq{}
	var n any
	var ns Shape
	try(func() { _ = a.(int) })
	try(func() { _ = a.(In) })
	try(func() { _ = a.([]int) })
	try(func() { _ = a.(map[string]Sq) })
	try(func() { _ = s.(*Ci) })
	try(func() { _ = n.(int) })
	try(func() { _ = ns.(Sq) })
	try(func() { _ = a.(Shape) })
	try(func() { _ = n.(Shape) })
	try(func() { a = []string{"x"}; _ = a.([]int) })
	try(func() { a = In(3); _ = a.(int) })
	try(func() { a = &Sq{}; _ = a.(Sq) })
	try(func() { a = errX{}; _ = a.(Sq) })
	var e error = errX{}
	try(func() { _ = e.(*errX) })
	try(func() { _ = e.(fmt.Stringer) })
	try(func() { _ = a.(func(int) string) })
	try(func() { _ = a.(byte) })
	try(func() { _ = a.(any).(chan int) })
}

type errX struct{}

func (errX) Error() string { return "x" }
