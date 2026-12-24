// `math/rand` and `math/rand/v2`: a seeded generator yields exactly the
// sequence Go yields.
package main

import (
	"fmt"
	"math/rand"
	randv2 "math/rand/v2"
)

func main() {
	r := rand.New(rand.NewSource(42))
	fmt.Println(r.Intn(100), r.Intn(100), r.Int63(), r.Int31n(10), r.Uint32())
	fmt.Println(r.Float64(), r.Float32(), r.NormFloat64(), r.ExpFloat64())
	fmt.Println(r.Perm(8))
	xs := []string{"a", "b", "c", "d", "e"}
	r.Shuffle(len(xs), func(i, j int) { xs[i], xs[j] = xs[j], xs[i] })
	fmt.Println(xs)
	b := make([]byte, 5)
	r.Read(b)
	fmt.Println(b)
	n := rand.Intn(10)
	fmt.Println(n >= 0 && n < 10, rand.Float64() < 1)
	p := randv2.New(randv2.NewPCG(1, 2))
	fmt.Println(p.IntN(100), p.Uint64(), p.Float64(), p.Int32N(50), p.Perm(5), p.NormFloat64())
	k := randv2.N(10)
	fmt.Println(k >= 0 && k < 10, randv2.IntN(5) < 5)
}
