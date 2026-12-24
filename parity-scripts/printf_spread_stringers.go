// fmt operands forwarded as args... print through String/Error under the
// verbs that ask for text and as their own value under the others.
package main

import (
	"errors"
	"fmt"
)

type Day int

func (d Day) String() string { return [...]string{"Mon", "Tue"}[d] }

type Point struct{ X, Y int }

func (p Point) String() string { return fmt.Sprintf("<%d,%d>", p.X, p.Y) }

func logf(format string, args ...any) { fmt.Printf("log: "+format+"\n", args...) }
func logln(args ...any)               { fmt.Println(args...) }
func text(args ...any) string         { return fmt.Sprint(args...) }

func main() {
	logf("%v %s %d %T", Day(1), Day(0), Day(1), Day(1))
	logf("%v %+v %#v %T", Point{1, 2}, Point{3, 4}, Point{5, 6}, Point{})
	logf("%v|%5s|%q|%x", errors.New("bad"), Day(1), Day(0), "hi")
	logf("%d %v %s", 3, uint8(4), "s")
	logf("none")
	logln(Day(0), 1, "x", errors.New("e"), nil, Point{7, 8})
	fmt.Println(text(Day(1), Day(0), "a", "b", 1, 2))
	logln([]Day{0, 1}, []Point{{1, 2}}, []error{errors.New("in")})
	var held any = []Day{1}
	fmt.Println(held)
	fmt.Printf("%v %d %T\n", held, held, held)
}
