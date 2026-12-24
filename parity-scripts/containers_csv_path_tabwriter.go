// `container/heap`, `list`, `ring`, `encoding/csv`, `path`, `text/tabwriter`.
package main

import (
	"container/heap"
	"container/list"
	"container/ring"
	"encoding/csv"
	"fmt"
	"os"
	"path"
	"strings"
	"text/tabwriter"
)

type PQ []int

func (p PQ) Len() int           { return len(p) }
func (p PQ) Less(i, j int) bool { return p[i] < p[j] }
func (p PQ) Swap(i, j int)      { p[i], p[j] = p[j], p[i] }
func (p *PQ) Push(x any)        { *p = append(*p, x.(int)) }
func (p *PQ) Pop() any {
	o := *p
	x := o[len(o)-1]
	*p = o[:len(o)-1]
	return x
}

func main() {
	h := &PQ{5, 2, 8}
	heap.Init(h)
	heap.Push(h, 1)
	for h.Len() > 0 {
		fmt.Print(heap.Pop(h), " ")
	}
	fmt.Println()
	l := list.New()
	e4 := l.PushBack(4)
	e1 := l.PushFront(1)
	l.InsertBefore(3, e4)
	l.InsertAfter(2, e1)
	l.MoveToFront(e4)
	for e := l.Front(); e != nil; e = e.Next() {
		fmt.Print(e.Value, " ")
	}
	fmt.Println(l.Len())
	r := ring.New(3)
	for i := 0; i < 3; i++ {
		r.Value = i
		r = r.Next()
	}
	r.Do(func(v any) { fmt.Print(v, " ") })
	fmt.Println()
	cr := csv.NewReader(strings.NewReader("a,b\n\"x,1\",\"q\"\"z\"\n"))
	recs, err := cr.ReadAll()
	fmt.Printf("%q %v\n", recs, err)
	w := csv.NewWriter(os.Stdout)
	w.Write([]string{"a b", "c,d", `e"f`})
	w.Flush()
	_, err = csv.NewReader(strings.NewReader("a,b\nc\n")).ReadAll()
	fmt.Println(err)
	fmt.Println(path.Join("a", "../b", "/c"), path.Base("/x/y.go"), path.Ext("y.tar.gz"), path.Dir("/a/b"), path.Clean("a//b/./c/.."))
	ok, err := path.Match("*.go", "main.go")
	fmt.Println(ok, err, path.IsAbs("/x"))
	tw := tabwriter.NewWriter(os.Stdout, 0, 8, 2, ' ', tabwriter.AlignRight|tabwriter.Debug)
	fmt.Fprintln(tw, "name\tqty\tprice")
	fmt.Fprintln(tw, "apple\t3\t1.25")
	tw.Flush()
	tw = tabwriter.NewWriter(os.Stdout, 5, 0, 1, '.', 0)
	fmt.Fprintf(tw, "a\tb\tc\naaaa\tbbbbbb\tc\n")
	tw.Flush()
}
