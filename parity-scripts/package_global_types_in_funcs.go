// A package-level variable keeps its declared type inside every function, not
// only in `main`: a missing map key yields the value type's zero, a sized
// integer wraps, a struct or array copies, a float32 rounds, `%T` names the
// declared type, and a closed channel receives its element's zero.
package main

import "fmt"

type P struct{ X int }

func (p P) Show() string { return fmt.Sprint("P", p.X) }

type group struct {
	sign  int
	class []rune
}

var (
	words  = map[string]string{}
	groups = map[string]group{`\d`: {1, []rune{'0', '9'}}}
	ratios = map[string]float64{}
	seen   = map[int]bool{}
)

var u uint8 = 250
var s = "héllo"
var pts = []P{{1}, {2}}
var arr [3]int
var gp = P{5}
var fl float32 = 0.1
var ch = make(chan string, 1)

func lookups() {
	fmt.Printf("%q %v %v %v\n", words["x"], groups["x"].sign, ratios["x"], seen[1])
	g := groups[`\.`]
	fmt.Println(g.sign, g.class == nil, groups[`\d`], ratios["z"]/2)
}

func values() {
	u += 10
	fmt.Println(u, s[1], pts[0].Show(), gp.Show())
	q := gp
	q.X = 9
	fmt.Println(gp.X, q.X)
	b := arr
	b[0] = 1
	fmt.Println(arr, b)
	fmt.Println(fl*3, fmt.Sprintf("%T %T", fl, u))
	close(ch)
	v, ok := <-ch
	fmt.Printf("%q %v\n", v, ok)
}

func main() {
	lookups()
	values()
	func() { fmt.Println(words["y"] == "", u) }()
}
