// &x of a variable whose type comes from its initializer: a field, element,
// method result, channel receive, map lookup or range variable.
package main

import "fmt"

type Config struct {
	Retries int
	Name    string
	Next    *Config
	Tags    []string
}

func (c Config) Label() string { return c.Name + "!" }

type Options struct {
	Retries *int
	Name    *string
}

func pointers(c Config) Options {
	r := c.Retries
	n := c.Label()
	return Options{&r, &n}
}

func main() {
	c := Config{Retries: 3, Name: "a", Next: &Config{Name: "b"}, Tags: []string{"x", "y"}}
	o := pointers(c)
	*o.Retries++
	*o.Name += "?"
	fmt.Println(*o.Retries, *o.Name, c.Retries, c.Name)

	next := c.Next
	pp := &next
	*pp = &Config{Name: "z"}
	fmt.Println(next.Name, c.Next.Name)

	tag := c.Tags[1]
	pt := &tag
	*pt = "changed"
	fmt.Println(tag, c.Tags)

	ch := make(chan float64, 1)
	ch <- 2.5
	f := <-ch
	pf := &f
	*pf *= 2
	fmt.Println(f)

	m := map[string]int{"k": 3}
	v, ok := m["k"]
	pv := &v
	*pv = 7
	fmt.Println(v, ok, m)

	var ptrs []*int
	for i, x := range []int{10, 20, 30} {
		p := &x
		*p += i
		ptrs = append(ptrs, p)
	}
	for _, p := range ptrs {
		fmt.Print(*p, " ")
	}
	fmt.Println()

	for _, s := range []Config{c} {
		p := &s
		p.Name = "copy"
		fmt.Println(s.Name, c.Name)
	}
	set := func() { *pt = "closure" }
	set()
	fmt.Println(tag)
}
