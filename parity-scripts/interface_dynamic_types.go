// A value keeps its exact type when it enters an interface: sized integers,
// float32, runes, slices, maps, funcs and channels are told apart by %T, type
// switches, assertions and interface equality.
package main

import "fmt"

type Celsius float32

func kind(v any) string {
	switch v := v.(type) {
	case nil:
		return "nil"
	case int, int64:
		return fmt.Sprintf("signed %v", v)
	case uint8:
		return fmt.Sprintf("byte %d", v)
	case int32:
		return fmt.Sprintf("rune %c", v)
	case uint64:
		return fmt.Sprintf("u64 %d", v)
	case float32:
		return fmt.Sprintf("f32 %v", v)
	case []int:
		return fmt.Sprintf("ints %d", len(v))
	case []string:
		return fmt.Sprintf("strings %q", v)
	case []any:
		return fmt.Sprintf("anys %v", v)
	case map[string]int:
		return fmt.Sprintf("map %d", v["a"])
	case func(int) int:
		return fmt.Sprintf("func %d", v(4))
	case chan int:
		return fmt.Sprintf("chan %d", cap(v))
	case Celsius:
		return fmt.Sprintf("celsius %.1f", float32(v))
	default:
		return fmt.Sprintf("other %T", v)
	}
}

func values() (uint8, float32, []int, error) { return 7, 1.5, []int{1}, nil }

func main() {
	for _, v := range []any{
		nil, 1, int64(2), uint8(3), 'x', uint64(1 << 63), float32(0.1),
		[]int{1, 2}, []string{"a"}, []any{1, "b"}, map[string]int{"a": 9},
		func(n int) int { return n * n }, make(chan int, 3), Celsius(36.6),
		int16(4), map[int]string{}, [2]bool{true}, struct{}{}, []float64(nil),
	} {
		fmt.Println(kind(v))
	}

	var a, b any = int32(5), int64(5)
	fmt.Println(a == b, a == any(int32(5)), b == any(int64(5)))
	_, isInt := a.(int)
	n, is32 := a.(int32)
	fmt.Println(isInt, n+1, is32)

	seen := map[any]string{uint8(1): "byte", 1: "int", float32(1): "f32", "1": "str"}
	fmt.Println(seen[1], seen[uint8(1)], seen[float32(1)], seen["1"], len(seen))

	var s any = []int(nil)
	xs, ok := s.([]int)
	fmt.Println(s == nil, xs == nil, ok)

	var w, x, y, z any = values()
	fmt.Printf("%T %T %T %T\n", w, x, y, z)
}

func init() {
	xs, m := []int{1}, map[string]int{"a": 1}
	for _, v := range []any{&xs, &m, xs} {
		switch p := v.(type) {
		case *[]int:
			*p = append(*p, 2)
			fmt.Println("*[]int", len(*p))
		case []int:
			fmt.Println("[]int", p)
		case *map[string]int:
			(*p)["b"] = 2
			fmt.Printf("%T %v\n", p, len(m))
		}
	}
}
