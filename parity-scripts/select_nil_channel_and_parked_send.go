package main

import "fmt"

func main() {
	var nilch chan int
	c := make(chan int, 1)
	c <- 5
	select {
	case v := <-nilch:
		fmt.Println("bad", v)
	default:
		fmt.Println("default")
	}
	fmt.Println(<-c)
	out := make(chan int)
	go func() {
		for i := 0; i < 3; i++ {
			select {
			case out <- i:
			}
		}
		close(out)
	}()
	for v := range out {
		fmt.Println(v)
	}
}
