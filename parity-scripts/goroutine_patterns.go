package main

import (
	"fmt"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

type Job struct {
	ID   int
	Data string
}
type Res struct {
	Job Job
	Out string
	Err error
}

func worker(id int, jobs <-chan Job, out chan<- Res, wg *sync.WaitGroup) {
	defer wg.Done()
	for j := range jobs {
		r := Res{Job: j, Out: strings.ToUpper(j.Data)}
		if j.ID%3 == 0 {
			r.Err = fmt.Errorf("job %d failed", j.ID)
		}
		out <- r
	}
}

type Sem chan struct{}

func (s Sem) Acquire() { s <- struct{}{} }
func (s Sem) Release() { <-s }

type Queue struct {
	mu    sync.Mutex
	cond  *sync.Cond
	items []int
	done  bool
}

func NewQueue() *Queue { q := &Queue{}; q.cond = sync.NewCond(&q.mu); return q }
func (q *Queue) Put(i int) {
	q.mu.Lock()
	q.items = append(q.items, i)
	q.mu.Unlock()
	q.cond.Signal()
}
func (q *Queue) Close() { q.mu.Lock(); q.done = true; q.mu.Unlock(); q.cond.Broadcast() }
func (q *Queue) Get() (int, bool) {
	q.mu.Lock()
	defer q.mu.Unlock()
	for len(q.items) == 0 && !q.done {
		q.cond.Wait()
	}
	if len(q.items) == 0 {
		return 0, false
	}
	v := q.items[0]
	q.items = q.items[1:]
	return v, true
}

func main() {
	jobs := make(chan Job, 10)
	out := make(chan Res, 10)
	var wg sync.WaitGroup
	for w := 1; w <= 3; w++ {
		wg.Add(1)
		go worker(w, jobs, out, &wg)
	}
	for i := 1; i <= 6; i++ {
		jobs <- Job{i, fmt.Sprintf("d%d", i)}
	}
	close(jobs)
	go func() { wg.Wait(); close(out) }()
	got := map[int]Res{}
	for r := range out {
		got[r.Job.ID] = r
	}
	for i := 1; i <= 6; i++ {
		fmt.Println(i, got[i].Out, got[i].Err)
	}
	var n atomic.Int64
	var m int32
	sem := make(Sem, 2)
	var wg2 sync.WaitGroup
	for i := 0; i < 20; i++ {
		wg2.Add(1)
		go func(d int) {
			defer wg2.Done()
			sem.Acquire()
			defer sem.Release()
			n.Add(int64(d))
			atomic.AddInt32(&m, 1)
		}(i)
	}
	wg2.Wait()
	fmt.Println(n.Load(), atomic.LoadInt32(&m))
	q := NewQueue()
	sum := make(chan int)
	for i := 0; i < 2; i++ {
		go func() {
			t := 0
			for {
				v, ok := q.Get()
				if !ok {
					sum <- t
					return
				}
				t += v
			}
		}()
	}
	for i := 1; i <= 10; i++ {
		q.Put(i)
	}
	q.Close()
	fmt.Println(<-sum + <-sum)
	var once sync.Once
	for i := 0; i < 3; i++ {
		once.Do(func() { fmt.Println("once", i) })
	}
	tk := time.NewTicker(2 * time.Millisecond)
	c := 0
	for range tk.C {
		c++
		if c == 3 {
			tk.Stop()
			break
		}
	}
	fmt.Println("ticks", c)
	quit := make(chan bool)
	data := make(chan int)
	go func() {
		for i := 0; ; i++ {
			select {
			case data <- i:
			case <-quit:
				close(data)
				return
			}
		}
	}()
	for i := 0; i < 3; i++ {
		fmt.Print(<-data, " ")
	}
	quit <- true
	fmt.Println()
	timeout := time.After(10 * time.Millisecond)
	never := make(chan int)
	select {
	case <-never:
	case <-timeout:
		fmt.Println("timed out")
	}
	var rw sync.RWMutex
	rw.RLock()
	rw.RLock()
	rw.RUnlock()
	rw.RUnlock()
	fmt.Println(rw.TryLock(), rw.TryRLock())
	var mp sync.Map
	mp.Store("a", 1)
	v, ok := mp.LoadOrStore("a", 2)
	fmt.Println(v, ok)
	errc := make(chan error, 1)
	go func() {
		defer func() {
			if r := recover(); r != nil {
				errc <- fmt.Errorf("panicked: %v", r)
			}
		}()
		var p *Job
		p.ID = 1
	}()
	fmt.Println(<-errc)
}
