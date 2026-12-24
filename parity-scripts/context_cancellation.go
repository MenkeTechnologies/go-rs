// `context`: cancellation, deadlines, causes and values across goroutines.
package main

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"time"
)

type key string

func worker(ctx context.Context, id int, out chan<- string, wg *sync.WaitGroup) {
	defer wg.Done()
	select {
	case <-ctx.Done():
		out <- fmt.Sprintf("%d: %v", id, ctx.Err())
	case <-time.After(5 * time.Second):
		out <- "late"
	}
}

func main() {
	ctx, cancel := context.WithCancel(context.Background())
	out := make(chan string, 3)
	var wg sync.WaitGroup
	for i := 0; i < 3; i++ {
		wg.Add(1)
		go worker(ctx, i, out, &wg)
	}
	cancel()
	wg.Wait()
	close(out)
	n := 0
	for s := range out {
		n += len(s)
	}
	fmt.Println(n, ctx.Err())

	tctx, stop := context.WithTimeout(context.Background(), 10*time.Millisecond)
	defer stop()
	<-tctx.Done()
	fmt.Println(tctx.Err(), errors.Is(tctx.Err(), context.DeadlineExceeded))
	_, has := tctx.Deadline()
	fmt.Println(has)

	v := context.WithValue(ctx, key("user"), "bob")
	child, c2 := context.WithCancel(v)
	fmt.Println(v.Value(key("user")), child.Value(key("user")), v.Value(key("x")), child.Err())
	c2()
	cc, cause := context.WithCancelCause(context.Background())
	cause(errors.New("why"))
	fmt.Println(cc.Err(), context.Cause(cc))
	fmt.Println(context.Background(), context.TODO(), v)
	s := context.AfterFunc(context.Background(), func() {})
	fmt.Println(s())
}
