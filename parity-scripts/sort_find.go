// `sort.Find`: the smallest index whose comparison is <= 0, and whether it
// compared equal — found, between two entries, before the first and past the
// last, and on an empty range.
package main

import (
	"fmt"
	"sort"
	"strings"
)

func main() {
	xs := []string{"b", "d", "f"}
	for _, target := range []string{"a", "b", "c", "d", "f", "g"} {
		i, found := sort.Find(len(xs), func(i int) int {
			return strings.Compare(target, xs[i])
		})
		fmt.Println(target, i, found)
	}
	i, found := sort.Find(0, func(int) int { return 0 })
	fmt.Println(i, found)

	ns := []int{10, 20, 20, 30}
	calls := 0
	j, ok := sort.Find(len(ns), func(i int) int {
		calls++
		return 20 - ns[i]
	})
	fmt.Println(j, ok, calls)
}
