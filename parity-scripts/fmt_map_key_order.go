// fmt prints a map in key order: strings bytewise even when they look like
// numbers, numbers by value, structs and arrays field by field.
package main

import (
	"fmt"
	"math"
)

type K struct {
	A int
	B string
}

type ID uint64

func main() {
	fmt.Println(map[string]int{"10": 1, "9": 2, "1e3": 3, "a": 4, "": 5, "Z": 6})
	fmt.Println(map[int]string{10: "x", 9: "y", -3: "z"})
	fmt.Println(map[float64]int{2.5: 1, -1: 2, 10: 3, math.NaN(): 4, math.Inf(-1): 5})
	fmt.Println(map[K]bool{{10, "a"}: true, {9, "z"}: false, {9, "b"}: true})
	fmt.Println(map[[2]int]string{{10, 1}: "x", {2, 3}: "y", {2, 1}: "w"})
	fmt.Println(map[uint64]int{1 << 63: 1, 5: 2}, map[bool]int{true: 1, false: 0})
	fmt.Printf("%#v\n", map[string]bool{"10": true, "9": false})
	fmt.Printf("%d %q\n", map[string]int{"10": 1, "9": 2}, map[ID]string{11: "a", 9: "b"})
	fmt.Printf("%c %q %U\n", uint64(65), ID(66), uint(67))
	fmt.Printf("%5v|%T\n", map[string]int{"10": 1, "9": 2}, map[string][]int{})
}
