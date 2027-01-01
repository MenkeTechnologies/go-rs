package main

import "fmt"

type V struct{ v int }

//go:noinline
func (v V) Get() int { return v.v }

type G interface{ Get() int }

func main() {
	var v *V
	func() {
		defer func() { fmt.Println("rec", recover()) }()
		_ = v.Get()
	}()
	func() {
		defer func() { fmt.Println("rec", recover()) }()
		var g G = v
		_ = g.Get()
	}()
	func() {
		defer func() { fmt.Println("rec", recover()) }()
		var g G
		_ = g.Get()
	}()
	func() {
		defer func() { fmt.Println("rec", recover()) }()
		f := v.Get
		_ = f
	}()
	func() {
		defer func() { fmt.Println("rec", recover()) }()
		w := *v
		_ = w
	}()
}
