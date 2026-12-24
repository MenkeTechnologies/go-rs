// A type parameter shadows a function of the same name.
package main

import "fmt"

type Num interface{ ~int | ~int32 }

type R struct{ k uint64 }

func Int() int { return 3 }

func (r *R) next(n uint64) uint64 { r.k = r.k*7 + 1; return r.k % n }

func N[Int Num](r *R, n Int) Int { return Int(r.next(uint64(n))) }

func main() {
	r := &R{5}
	fmt.Println(N(r, 10), N(r, int32(9)), Int())
}
