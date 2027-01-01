package main

import (
	"fmt"
	"sync"
	"time"
)

func main() {
	var wg1, wg2 sync.WaitGroup
	var mu sync.Mutex
	wg1.Add(1)
	wg2.Add(1)
	done := make(chan string, 3)
	go func() { wg1.Wait(); done <- "wg1" }()
	mu.Lock()
	go func() { mu.Lock(); done <- "mu"; mu.Unlock() }()
	go func() { wg2.Wait(); done <- "wg2" }()
	time.Sleep(time.Millisecond)
	mu.Unlock()
	fmt.Println(<-done)
	wg2.Done()
	fmt.Println(<-done)
	wg1.Done()
	fmt.Println(<-done)
	c := sync.Cond{L: &mu}
	n := 0
	for i := 0; i < 3; i++ {
		go func() {
			c.L.Lock()
			for n == 0 {
				c.Wait()
			}
			n++
			c.L.Unlock()
			done <- "c"
		}()
	}
	time.Sleep(time.Millisecond)
	mu.Lock()
	n = 1
	mu.Unlock()
	c.Broadcast()
	fmt.Println(<-done, <-done, <-done)
	mu.Lock()
	fmt.Println(n)
	mu.Unlock()
	var rw sync.RWMutex
	l := rw.RLocker()
	l.Lock()
	fmt.Println(rw.TryLock(), rw.TryRLock())
	rw.RUnlock()
	l.Unlock()
	fmt.Println(rw.TryLock())
	var _ sync.Locker = &rw
}
