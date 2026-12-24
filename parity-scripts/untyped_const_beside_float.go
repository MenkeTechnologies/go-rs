// An untyped integer constant beside a float is that float, even past int64.
package main

import "fmt"

func main() {
	b := make([]byte, 8)
	copy(b, "a")
	x := uint64(len(b))
	fmt.Println(float64(x)/(1<<63), float64(3)*(1<<3), x<<3)
	f := 2.5
	fmt.Println(f/(1<<63) > 0, f+1<<2)
	var g float32 = 3
	fmt.Println(g / (1 << 24))
	const c = 1 << 63
	fmt.Println(f / c)
	fmt.Println(float64(x<<11>>11) / (1 << 53))
}
