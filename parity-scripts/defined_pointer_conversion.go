// `(*T)(p).Method()` through a pointer to a defined scalar type.
package main

import (
	"fmt"
	"time"
)

type dv time.Duration

func newDV(val time.Duration, p *time.Duration) *dv {
	*p = val
	return (*dv)(p)
}

func (d *dv) Set(s string) error {
	v, err := time.ParseDuration(s)
	*d = dv(v)
	return err
}

func (d *dv) String() string { return (*time.Duration)(d).String() }

type V interface{ String() string }

func main() {
	p := new(time.Duration)
	d := newDV(time.Second, p)
	fmt.Println(*p, d.String())
	d.Set("3m")
	fmt.Println(*p, d)
	var v V = d
	fmt.Println(v.String())
}
