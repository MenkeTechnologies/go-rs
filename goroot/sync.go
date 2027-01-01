// Copyright 2009 The Go Authors. All rights reserved.
// Use of this source code is governed by a BSD-style
// license that can be found in the LICENSE file.

// Package sync provides basic synchronization primitives such as mutual
// exclusion locks.
//
// This is not a port of the standard library's implementation. Go's `sync` is
// built on `sync/atomic`, `unsafe`, and the runtime's `semacquire` — none of
// which exist here. fusevm's goroutines are cooperative green threads on one OS
// thread that yield only at channel operations, so no two goroutines execute at
// the same time and a section without a channel operation is never preempted.
// What is left is parking: a goroutine that has to wait joins the primitive's
// queue and sleeps on a channel of its own ([waiters]), and whoever lets it go
// takes it off the queue and hands it what it waited for. The next goroutine
// woken is the one that waited longest, as in the runtime's semaphores.
//
// The types keep the standard contract: the zero value is ready to use, and
// none may be copied after first use.
package sync

// waiters is a queue of sleeping goroutines. Making a channel yields, so each
// primitive makes the sleeper's before the last check of its own state and
// queues it with [waiters.sleep], which does not yield in between.
type waiters struct {
	queue []chan int
}

func (w *waiters) sleep(c chan int) {
	w.queue = append(w.queue, c)
	<-c
}

// wake lets the longest sleeper go and reports whether there was one.
func (w *waiters) wake() bool {
	if len(w.queue) == 0 {
		return false
	}
	c := w.queue[0]
	w.queue = w.queue[1:]
	c <- 1
	return true
}

// wakeAll lets every goroutine asleep now go.
func (w *waiters) wakeAll() {
	queue := w.queue
	w.queue = nil
	for _, c := range queue {
		c <- 1
	}
}

// fatal ends the program with msg; no deferred call runs and no recover stops
// it. It is a host intrinsic, not declared here.

// A Locker represents an object that can be locked and unlocked.
type Locker interface {
	Lock()
	Unlock()
}

// A Mutex is a mutual exclusion lock.
// The zero value for a Mutex is an unlocked mutex.
type Mutex struct {
	locked  bool
	waiting waiters
}

// Lock locks m. If the lock is already in use, the calling goroutine blocks
// until the mutex is available.
func (m *Mutex) Lock() {
	if m.locked {
		c := make(chan int, 1)
		if m.locked {
			// Unlock hands the lock over still locked.
			m.waiting.sleep(c)
			return
		}
	}
	m.locked = true
}

// TryLock tries to lock m and reports whether it succeeded.
func (m *Mutex) TryLock() bool {
	if m.locked {
		return false
	}
	m.locked = true
	return true
}

// Unlock unlocks m. It is a run-time error if m is not locked on entry to
// Unlock.
func (m *Mutex) Unlock() {
	if !m.locked {
		fatal("sync: unlock of unlocked mutex")
	}
	if len(m.waiting.queue) == 0 {
		m.locked = false
		return
	}
	m.waiting.wake()
}

// An RWMutex is a reader/writer mutual exclusion lock. The lock can be held by
// an arbitrary number of readers or a single writer. The zero value for an
// RWMutex is an unlocked mutex.
//
// If any goroutine calls Lock while the lock is already held by one or more
// readers, concurrent calls to RLock will block until the writer has acquired
// (and released) the lock, to ensure that the lock eventually becomes available
// to the writer.
type RWMutex struct {
	readers        int
	writing        bool
	waitingReaders waiters
	waitingWriters waiters
}

func (rw *RWMutex) closedToReaders() bool {
	return rw.writing || len(rw.waitingWriters.queue) > 0
}

// RLock locks rw for reading.
func (rw *RWMutex) RLock() {
	if rw.closedToReaders() {
		c := make(chan int, 1)
		if rw.closedToReaders() {
			// The writer's Unlock counts the readers it lets in.
			rw.waitingReaders.sleep(c)
			return
		}
	}
	rw.readers++
}

// TryRLock tries to lock rw for reading and reports whether it succeeded.
func (rw *RWMutex) TryRLock() bool {
	if rw.closedToReaders() {
		return false
	}
	rw.readers++
	return true
}

// RUnlock undoes a single RLock call; it does not affect other simultaneous
// readers. It is a run-time error if rw is not locked for reading on entry to
// RUnlock.
func (rw *RWMutex) RUnlock() {
	if rw.readers == 0 {
		fatal("sync: RUnlock of unlocked RWMutex")
	}
	rw.readers--
	if rw.readers == 0 && len(rw.waitingWriters.queue) > 0 {
		rw.writing = true
		rw.waitingWriters.wake()
	}
}

// Lock locks rw for writing.
func (rw *RWMutex) Lock() {
	if rw.writing || rw.readers > 0 {
		c := make(chan int, 1)
		if rw.writing || rw.readers > 0 {
			rw.waitingWriters.sleep(c)
			return
		}
	}
	rw.writing = true
}

// TryLock tries to lock rw for writing and reports whether it succeeded.
func (rw *RWMutex) TryLock() bool {
	if rw.writing || rw.readers > 0 {
		return false
	}
	rw.writing = true
	return true
}

// Unlock unlocks rw for writing. It is a run-time error if rw is not locked for
// writing on entry to Unlock.
func (rw *RWMutex) Unlock() {
	if !rw.writing {
		fatal("sync: Unlock of unlocked RWMutex")
	}
	if n := len(rw.waitingReaders.queue); n > 0 {
		rw.writing = false
		rw.readers = n
		rw.waitingReaders.wakeAll()
		return
	}
	if len(rw.waitingWriters.queue) > 0 {
		rw.waitingWriters.wake()
		return
	}
	rw.writing = false
}

// RLocker returns a [Locker] interface that implements the [Locker.Lock] and
// [Locker.Unlock] methods by calling rw.RLock and rw.RUnlock.
func (rw *RWMutex) RLocker() Locker {
	return &rlocker{rw}
}

type rlocker struct {
	rw *RWMutex
}

func (r *rlocker) Lock()   { r.rw.RLock() }
func (r *rlocker) Unlock() { r.rw.RUnlock() }

// Cond implements a condition variable, a rendezvous point for goroutines
// waiting for or announcing the occurrence of an event.
//
// Each Cond has an associated Locker L (often a [*Mutex] or [*RWMutex]), which
// must be held when changing the condition and when calling the [Cond.Wait]
// method.
type Cond struct {
	// L is held while observing or changing the condition
	L Locker

	waiting waiters
}

// NewCond returns a new Cond with Locker l.
func NewCond(l Locker) *Cond {
	return &Cond{L: l}
}

// Wait atomically unlocks c.L and suspends execution of the calling goroutine.
// After later resuming execution, Wait locks c.L before returning.
func (c *Cond) Wait() {
	woken := make(chan int, 1)
	c.waiting.queue = append(c.waiting.queue, woken)
	c.L.Unlock()
	<-woken
	c.L.Lock()
}

// Signal wakes one goroutine waiting on c, if there is any.
func (c *Cond) Signal() {
	c.waiting.wake()
}

// Broadcast wakes all goroutines waiting on c.
func (c *Cond) Broadcast() {
	c.waiting.wakeAll()
}

// A WaitGroup waits for a collection of goroutines to finish. The main
// goroutine calls Add to set the number of goroutines to wait for. Then each of
// the goroutines runs and calls Done when finished. At the same time, Wait can
// be used to block until all goroutines have finished.
//
// A WaitGroup must not be copied after first use.
type WaitGroup struct {
	n       int
	waiting waiters
}

// Add adds delta, which may be negative, to the WaitGroup counter.
func (wg *WaitGroup) Add(delta int) {
	wg.n += delta
	if wg.n < 0 {
		panic("sync: negative WaitGroup counter")
	}
	if wg.n == 0 {
		wg.waiting.wakeAll()
	}
}

// Done decrements the WaitGroup counter by one.
func (wg *WaitGroup) Done() {
	wg.Add(-1)
}

// Wait blocks until the WaitGroup counter is zero.
func (wg *WaitGroup) Wait() {
	if wg.n > 0 {
		c := make(chan int, 1)
		if wg.n > 0 {
			wg.waiting.sleep(c)
		}
	}
}

// Go calls f in a new goroutine and adds that task to the WaitGroup.
// When f returns, the task is removed from the WaitGroup.
//
// (Go's own body.) If f panics, Done is not called: the panic is fatal in the
// new goroutine, and Wait must not race it to a clean exit.
func (wg *WaitGroup) Go(f func()) {
	wg.Add(1)
	go func() {
		defer func() {
			if x := recover(); x != nil {
				panic(x)
			}
			wg.Done()
		}()
		f()
	}()
}

// Once is an object that will perform exactly one action.
//
// A Once must not be copied after first use.
type Once struct {
	done bool
	m    Mutex
}

// Do calls the function f if and only if Do is being called for the first time
// for this instance of Once.
func (o *Once) Do(f func()) {
	if o.done {
		return
	}
	// A call while the first is running waits for it to finish.
	o.m.Lock()
	defer o.m.Unlock()
	if !o.done {
		defer func() { o.done = true }()
		f()
	}
}

// OnceFunc returns a function that invokes f only once. The returned function
// may be called concurrently.
//
// If f panics, the returned function will panic with the same value on every call.
//
// (Go's own body, `sync/oncefunc.go`.)
func OnceFunc(f func()) func() {
	d := struct {
		f     func()
		once  Once
		valid bool
		p     any
	}{
		f: f,
	}
	return func() {
		d.once.Do(func() {
			defer func() {
				d.f = nil
				d.p = recover()
				if !d.valid {
					panic(d.p)
				}
			}()
			d.f()
			d.valid = true
		})
		if !d.valid {
			panic(d.p)
		}
	}
}

// OnceValue returns a function that invokes f only once and returns the value
// returned by f. The returned function may be called concurrently.
//
// If f panics, the returned function will panic with the same value on every call.
func OnceValue[T any](f func() T) func() T {
	d := struct {
		f      func() T
		once   Once
		valid  bool
		p      any
		result T
	}{
		f: f,
	}
	return func() T {
		d.once.Do(func() {
			defer func() {
				d.f = nil
				d.p = recover()
				if !d.valid {
					panic(d.p)
				}
			}()
			d.result = d.f()
			d.valid = true
		})
		if !d.valid {
			panic(d.p)
		}
		return d.result
	}
}

// OnceValues returns a function that invokes f only once and returns the values
// returned by f. The returned function may be called concurrently.
//
// If f panics, the returned function will panic with the same value on every call.
func OnceValues[T1, T2 any](f func() (T1, T2)) func() (T1, T2) {
	d := struct {
		f     func() (T1, T2)
		once  Once
		valid bool
		p     any
		r1    T1
		r2    T2
	}{
		f: f,
	}
	return func() (T1, T2) {
		d.once.Do(func() {
			defer func() {
				d.f = nil
				d.p = recover()
				if !d.valid {
					panic(d.p)
				}
			}()
			d.r1, d.r2 = d.f()
			d.valid = true
		})
		if !d.valid {
			panic(d.p)
		}
		return d.r1, d.r2
	}
}

// Map is like a Go map[any]any but is safe for concurrent use by multiple
// goroutines. The zero Map is empty and ready for use.
//
// Go's is a concurrent hash-trie; with goroutines that never run at the same
// time a plain map is the whole of the contract. Like Go's, Range visits the
// entries in no particular order.
type Map struct {
	m map[any]any
}

// Load returns the value stored in the map for a key, or nil if no value is
// present. The ok result indicates whether value was found in the map.
func (m *Map) Load(key any) (value any, ok bool) {
	value, ok = m.m[key]
	return value, ok
}

// Store sets the value for a key.
func (m *Map) Store(key, value any) {
	if m.m == nil {
		m.m = map[any]any{}
	}
	m.m[key] = value
}

// Clear deletes all the entries, resulting in an empty Map.
func (m *Map) Clear() {
	m.m = nil
}

// LoadOrStore returns the existing value for the key if present. Otherwise, it
// stores and returns the given value. The loaded result is true if the value
// was loaded, false if stored.
func (m *Map) LoadOrStore(key, value any) (actual any, loaded bool) {
	if v, ok := m.m[key]; ok {
		return v, true
	}
	m.Store(key, value)
	return value, false
}

// LoadAndDelete deletes the value for a key, returning the previous value if
// any. The loaded result reports whether the key was present.
func (m *Map) LoadAndDelete(key any) (value any, loaded bool) {
	value, loaded = m.m[key]
	delete(m.m, key)
	return value, loaded
}

// Delete deletes the value for a key.
func (m *Map) Delete(key any) {
	delete(m.m, key)
}

// Swap swaps the value for a key and returns the previous value if any. The
// loaded result reports whether the key was present.
func (m *Map) Swap(key, value any) (previous any, loaded bool) {
	previous, loaded = m.m[key]
	m.Store(key, value)
	return previous, loaded
}

// CompareAndSwap swaps the old and new values for key if the value stored in
// the map is equal to old. The old value must be of a comparable type.
func (m *Map) CompareAndSwap(key, old, new any) (swapped bool) {
	if v, ok := m.m[key]; ok && v == old {
		m.m[key] = new
		return true
	}
	return false
}

// CompareAndDelete deletes the entry for key if its value is equal to old. The
// old value must be of a comparable type.
func (m *Map) CompareAndDelete(key, old any) (deleted bool) {
	if v, ok := m.m[key]; ok && v == old {
		delete(m.m, key)
		return true
	}
	return false
}

// Range calls f sequentially for each key and value present in the map. If f
// returns false, range stops the iteration.
func (m *Map) Range(f func(key, value any) bool) {
	for k, v := range m.m {
		if !f(k, v) {
			break
		}
	}
}

// A Pool is a set of temporary objects that may be individually saved and
// retrieved. New optionally specifies a function to generate a value when Get
// would otherwise return nil.
//
// Go's pool may drop any item at any time; this one keeps every item Put until
// a Get takes it, most recently Put first, which is what Go's per-P private
// slot returns to a single goroutine.
type Pool struct {
	items []any
	New   func() any
}

// Put adds x to the pool.
func (p *Pool) Put(x any) {
	if x == nil {
		return
	}
	p.items = append(p.items, x)
}

// Get selects an arbitrary item from the Pool, removes it from the Pool, and
// returns it to the caller. If Get would otherwise return nil and p.New is
// non-nil, Get returns the result of calling p.New.
func (p *Pool) Get() any {
	if n := len(p.items); n > 0 {
		x := p.items[n-1]
		p.items = p.items[:n-1]
		return x
	}
	if p.New != nil {
		return p.New()
	}
	return nil
}
