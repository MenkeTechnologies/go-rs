package main

import "fmt"

func div(a, b int) (r int, err error) {
	defer func() {
		if e := recover(); e != nil {
			err = fmt.Errorf("caught: %v", e)
			r = -1
		}
	}()
	return a / b, nil
}

type stackErr struct{ msg string }

func (s *stackErr) Error() string { return s.msg }

func nested() {
	defer fmt.Println("nested defer 1")
	defer func() {
		defer func() { fmt.Println("inner rec", recover()) }()
		panic("second")
	}()
	panic(&stackErr{"first"})
}
func loopDefer() {
	for i := 0; i < 3; i++ {
		defer func(n int) { fmt.Print(n, i, " ") }(i * 10)
	}
}
func named() (x int) {
	defer func() { x *= 2 }()
	x = 5
	return x + 1
}
func rethrow() (s string) {
	defer func() {
		r := recover()
		s = fmt.Sprint("outer ", r)
	}()
	func() {
		defer func() {
			if r := recover(); r != nil {
				panic(fmt.Sprint("re-", r))
			}
		}()
		panic("x")
	}()
	return "no"
}

type R struct{ name string }

func (r *R) Close() { fmt.Println("close", r.name) }
func open(n string) *R {
	fmt.Println("open", n)
	return &R{n}
}

func main() {
	fmt.Println(div(6, 3))
	fmt.Println(div(1, 0))
	func() {
		defer func() { fmt.Println("rec:", recover()) }()
		nested()
	}()
	loopDefer()
	fmt.Println()
	fmt.Println(named(), rethrow())
	func() {
		defer open("a").Close()
		defer open("b").Close()
		fmt.Println("body")
	}()
	func() {
		defer func() {
			r := recover()
			e, ok := r.(error)
			fmt.Printf("%v %T %v\n", ok, r, e)
		}()
		a := []int{1}
		i := 5
		_ = a[i]
	}()
	func() {
		defer func() { fmt.Println(recover()) }()
		a := make([]int, 2, 4)
		n := 5
		_ = a[1:n]
	}()
	func() {
		defer func() { fmt.Println(recover()) }()
		var f func()
		f()
	}()
	func() {
		defer func() { fmt.Println(recover()) }()
		n := -1
		_ = make([]int, n)
	}()
	func() {
		defer func() { fmt.Println(recover()) }()
		var c chan int
		close(c)
	}()
	func() {
		defer func() { fmt.Println(recover()) }()
		x := []int{1, 2, 3}
		_ = [4]int(x)
	}()
}
