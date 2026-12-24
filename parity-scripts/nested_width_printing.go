// float32 and unsigned 64-bit values print at their own width wherever they
// sit: nested struct fields, elements, map entries and interface values.
package main

import "fmt"

type Ratio float32

type Inner struct {
	F float32
	U uint64
}

type Outer struct {
	In  Inner
	P   *Inner
	Fs  []float32
	M   map[string]uint64
	Arr [2]float32
	R   Ratio
	Any any
}

func show(vs ...any)      { fmt.Println(vs...) }
func id[T any](v T) T     { return v }
func name[T any](v T) any { return fmt.Sprintf("%T=%v", v, v) }

func main() {
	in := Inner{0.1, 1 << 63}
	o := Outer{
		In: in, Fs: []float32{0.1, 2}, M: map[string]uint64{"max": 1<<64 - 1},
		Arr: [2]float32{0.3, 1}, R: 0.7, Any: float32(0.2),
	}
	fmt.Println(o)
	fmt.Printf("%+v\n", o)
	show(o.In, &in, o.Fs, o.M, o.Arr, o.R, o.In.U, in.F)
	fmt.Println(id(in.F), id(in.U), id(o.R))
	fmt.Println(name(in.F), name(in.U), name(o.R), name('a'), name(int8(1)), name([]Ratio{0.1}))
	fmt.Println([]any{in.F, in.U, []float32{0.1}}, any(97) == any(byte(97)), any(uint(1)) == any(uint(1)))
}
