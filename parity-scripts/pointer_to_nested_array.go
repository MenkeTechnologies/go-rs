// A pointer to an element of an array of arrays, and `new` of one.
package main

import "fmt"

type Table [4]uint32
type S8 [2]Table

func pop(t *Table) { t[1] = 5 }

func main() {
	var u S8
	pop(&u[1])
	fmt.Println(u)
	t := new(S8)
	fmt.Println(*t)
	pop(&t[0])
	fmt.Println(*t)
	t[1][2] = 9
	fmt.Println(t[1], t[0][1])
	w := new([2][3]int)
	w[1][1] = 4
	fmt.Println(*w)
}
