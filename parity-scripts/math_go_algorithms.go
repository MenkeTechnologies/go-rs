package main

import (
	"fmt"
	"math"
)

type fn struct {
	name string
	f    func(float64) float64
}

var seed uint64 = 12345

func next() uint64 {
	seed ^= seed << 13
	seed ^= seed >> 7
	seed ^= seed << 17
	return seed
}

// Results to the last bit over special values and a pseudorandom sample, the
// sample as a hash. The output differs between amd64 and arm64: Go fuses x*y+z
// on arm64 alone and has assembly of its own on each.
func main() {
	fns := []fn{{"Sin", math.Sin}, {"Cos", math.Cos}, {"Tan", math.Tan}, {"Asin", math.Asin}, {"Acos", math.Acos}, {"Atan", math.Atan},
		{"Sinh", math.Sinh}, {"Cosh", math.Cosh}, {"Tanh", math.Tanh}, {"Asinh", math.Asinh}, {"Acosh", math.Acosh}, {"Atanh", math.Atanh},
		{"Exp", math.Exp}, {"Exp2", math.Exp2}, {"Expm1", math.Expm1}, {"Log", math.Log}, {"Log2", math.Log2}, {"Log10", math.Log10}, {"Log1p", math.Log1p},
		{"Cbrt", math.Cbrt}, {"Erf", math.Erf}, {"Erfc", math.Erfc}, {"Gamma", math.Gamma}}
	xs := []float64{0, math.Copysign(0, -1), 1, -1, 0.5, -0.5, 2, 3, 10, 100, 1e-320, -1e-320, 5e-324, 2.2250738585072014e-308, 1e-9, 1e-17, 1e300, -1e300, 709.7, 709.8, -745, -746, -708.5, -720.25, math.Inf(1), math.Inf(-1), math.NaN(), 536870912, 1e15, 33, 34.5, -34.5, 171.5, 172, 200.5, -170.5, 0.7071067811865476, 0.7071067811865475, 1.4142135623730951, 1024, 1023.5, -1074, 6, 28, -7}
	for i := 0; i < 1200; i++ {
		u := next()
		m := float64(u>>12) / float64(1<<52)
		var x float64
		switch i % 6 {
		case 0:
			x = float64(m*2) - 1
		case 1:
			x = float64(m*20) - 10
		case 2:
			x = float64(m*1400) - 700
		case 3:
			x = m * 1e12
		case 4:
			x = math.Float64frombits(u)
		case 5:
			x = 1 + m
		}
		xs = append(xs, x)
	}
	hist := func(name string, rs []float64) {
		var h uint64 = 14695981039346656037
		for _, r := range rs {
			b := math.Float64bits(r)
			if r != r {
				b = 1
			}
			h = (h ^ b) * 1099511628211
		}
		fmt.Println(name, h)
	}
	for _, f := range fns {
		rs := []float64{}
		for i, x := range xs {
			r := f.f(x)
			rs = append(rs, r)
			if i < 45 {
				fmt.Println(f.name, x, r)
			}
			if i%200 == 199 {
				hist(f.name, rs)
				rs = nil
			}
		}
	}
	for _, g := range []struct {
		n string
		f func(x, y float64) float64
	}{{"Pow", math.Pow}, {"Atan2", math.Atan2}, {"Hypot", math.Hypot}} {
		rs := []float64{}
		for i, x := range xs {
			y := xs[(i*7+3)%len(xs)]
			if i%3 == 0 {
				x = math.Abs(x)
				y = float64(i%40) * 0.25
			}
			r := g.f(x, y)
			rs = append(rs, r)
			if i < 45 {
				fmt.Println(g.n, x, y, r)
			}
			if i%200 == 199 {
				hist(g.n, rs)
				rs = nil
			}
		}
		for i := 0; i < 45; i++ {
			for j := 0; j < 45; j++ {
				rs = append(rs, g.f(xs[i], xs[j]))
			}
			hist(g.n, rs)
		}
	}
	fmt.Println(math.Sincos(0.3))
	fmt.Println(math.FMA(0.1, 10, -1))
}
