# Known parity gaps

Behavioural differences between go-rs and the reference `go` toolchain that are
known and not yet closed. Each entry is a reproducer, what Go prints, what go-rs
prints, and what it would take to close.

Found by the differential harnesses:

- `bash parity-scripts/run.sh` — byte-diffs every `parity-scripts/**/*.go`
  against `go run`, and prints the rate. It is a green gate: every file matches.
- `cargo build --bin parity-fuzz && ./target/debug/parity-fuzz --count 20000`
  — generated deterministic-output programs, byte-diffed the same way. A case
  counts only when the reference itself ran (exit 0, non-empty stdout); the
  rest are reported as `skipped`, so a generator slip that makes `go` reject
  the program cannot read as agreement. `--only N` pins the generated shape and
  `--ours PATH` runs a binary from another commit, which is how a new shape is
  shown to fail against the code from *before* the fix it claims to cover.
- `cargo test` — for the cases neither of the above can reach from a `.go` file.
  A rule's decision function is called directly there, which is the only way to
  cover an input the compiler rejects or one the pinned fusevm answers natively
  before the frontend is asked.

A gap listed here is deliberately **not** represented by a corpus file, because
the corpus is a green byte-parity gate. Close the gap and add the corpus file in
the same change.

## A defined type inside a nested map prints bare

```go
type Weekday int
func (d Weekday) String() string { return "Wed" }
type S struct{ M map[string]Weekday }
fmt.Println(S{map[string]Weekday{"a": 1}})   // go: {map[a:Wed]}  go-rs: {map[a:1]}
```

`fmt` renders through `String()` / `Error()` by a synthesized `$stringify`,
which covers a top-level operand, a slice, array or map operand of such a type,
a slice of one held in an interface, and an exported struct field
(`$withFields`). A map nested inside a struct field or a slice element is
formatted by the host, which cannot call a method.

## A nil pointer in an interface compares equal to nil

```go
type E struct{}
func (e *E) Error() string { return "boom" }
var p *E = nil
var i error = p
fmt.Println(i == nil)   // go: false   go-rs: true
fmt.Printf("%T\n", i)   // go: *main.E go-rs: <nil>
_, ok := i.(*E)         // go: true    go-rs: false
```

An interface value in Go is a (type, value) pair, and it is nil only when both
halves are. A nil `*E` stored in an `error` therefore carries a type and is not
nil — the classic "returned a nil pointer, the caller's `err != nil` fired
anyway" trap, and the one case where getting this wrong changes control flow
rather than output. go-rs represents a nil pointer as `Value::Undef`, which
`go_type_name` maps to `<nil>`, so the pointee type is gone by the time the
comparison, the assertion, or `%T` asks for it.

A nil slice keeps its type because it is a `HostObj::Slice`, while
a nil pointer keeps none because it is the same `Undef` every other nil is.
Giving nil pointers a typed representation closes this.
## A call passes at most 255 arguments

```go
fmt.Println(0, 1, 2, /* … 256 arguments in total … */)
// go:    prints them all
// go-rs: compile error — `fmt.Println` takes at most 255 arguments here
```

fusevm 0.26.7's `Op::CallBuiltin` carries its argument count in a `u8`
(`CallBuiltin(u16, u8)`, and `BuiltinHandler = fn(&mut VM, u8)`), so one call
can take at most 255 stack values. A *composite literal* is not bounded by this
— it is built in chunks, the first through its literal builtin and each later
one through `GLIT_EXTEND`, so `[]int{…}` and `map[K]V{…}` and a struct literal
work at any size. A call site has no container to build up, so the count cannot
be chunked away and go-rs refuses to build instead.

This was a silent truncation until the count was checked: the byte wrapped, and
`fmt.Println` with 256 arguments printed a blank line. Raising the bound needs a
fusevm release with a wider arity encoding; the published pin is the contract.

Array and struct **value** semantics are implemented at every copy site —
assignment, argument bind, return, container store, container read, `range`
(over the array and for the element binding), channel send, `append` including
a spread, and the zero value — recursing elementwise through nested arrays and
struct elements while leaving slice, map and pointer elements shared. The gates
are `parity-scripts/array_value_semantics.go` and
`parity-scripts/struct_value_semantics.go`. A `[N]T`'s written type is carried
on the object, so `%T` and `%#v` name the array at every depth
(`parity-scripts/array_type_name.go`).

## Spawning a goroutine copies the whole program — waiting on a fusevm release

```go
for i := 0; i < n; i++ { wg.Add(1); go func() { defer wg.Done(); … }() }
```

| goroutines | program (lines) | go-rs  |
|------------|-----------------|--------|
| 500        | 19              | 0.03s  |
| 500        | 419             | 0.11s  |
| 500        | 1,619           | 0.58s  |
| 1,000      | 19              | 0.06s  |
| 1,000      | 1,619           | 1.18s  |

Spawn cost is linear in *program size*, so a big program's goroutines are
expensive for no reason of their own. Every value is correct — this is a cost,
not a divergence.

`sample` on 12,000 goroutines in the 1,619-line program says where it goes:

```
  1404  alloc::slice::…to_vec_in::<fusevm::op::Op>
   919  core::slice::iter::Iter<fusevm::op::Op>::…
   704  <fusevm::op::Op as core::clone::Clone>::clone
   630  core::iter::adapters::Enumerate<slice::Iter<…>>::…
   585  _platform_memmove
   222  core::slice::iter::Iter<(u16, usize)>::find
   210  fusevm::chunk::Chunk::find_sub::{closure}
```

That is a deep copy of `Chunk` per goroutine — `ops`, `lines`, `names` and the
constant pool — and it is about three quarters of the run. (Registering the
builtins per goroutine does *not* show up; the copy is the whole story.)

It cannot be closed from the frontend. `fusevm::Scheduler::new` takes an
`FnMut() -> VM` factory and keeps every goroutine's `VM` in `vms: Vec<VM>`
across suspension, while `VM::new` and `VM::reset` both take `Chunk` **by
value** — so there is no way to hand the scheduler a VM that shares the program
rather than owning a copy of it, and no way to pool and reset one either (a
suspended goroutine still holds its VM). Closing it needs a fusevm release
where the VM borrows or `Arc`-shares its chunk; the published pin is the
contract.

## A comment mentioning a `rust {` block beside a non-ASCII block comment crashes — waiting on a fusevm release

```go
// see the rust { } section below
/* café */
func main() { fmt.Println("ok") }
// go: ok    go-rs: panic in fusevm::rust_sugar (byte index is not a char boundary)
```

Inline Rust blocks are found by `fusevm::RustSugar::desugar`, which steps
through a `/* … */` comment one byte at a time and slices the source at each
step, so a multi-byte character inside a block comment panics. go-rs only
hands it source that has the word `rust` followed by `{` (`rust_ffi::desugar`),
which keeps every ordinary program — a comment saying "trust", Go's own `time`
sources — away from it; a program that does write `rust {`, even inside a
comment, and also has a non-ASCII block comment still reaches the panic.
Closing it needs the scanner to advance by character.

## Range-over-func: a labeled jump out of the body is rejected, and `defer` runs early

```go
outer:
for _, s := range xs {
	for v := range seq {
		if v > 3 { continue outer }   // go-rs: compile error
		defer cleanup()               // go-rs: runs when this yield call returns
	}
}
```

`for … range f` over an iterator function runs the body as `f`'s `yield`
closure (`Compiler::compile_for_range_func`): the loop's own `break` and
`continue` become `return false` / `return true` and a `return` from the
enclosing function is recorded and performed once `f` returns. A `break L` /
`continue L` naming a loop *outside* the range-over-func loop, and a `goto`
out of it, are not carried across the closure boundary; the labeled forms are
refused rather than run wrong. A `defer` in the body belongs to the closure, so
it runs when that iteration's `yield` returns instead of when the enclosing
function does.

## One slice in a frame keeps every loop in that function interpreted — waiting on a fusevm release

```go
func f(s []int, n int) int {
	t := 0
	for i := range n { t = (t + i) % 1000003 }   // never traced
	return t
}
```

Every Go loop form go-rs emits is now shaped for fusevm's tracing JIT — the
three-clause `for`, the condition-only `for`, `for {}` and `range` over an
integer all report `traced=true` under `go --tiers`, and `src/tiers.rs` asserts
each of them. The loop above is *identical* to the one asserted there, and
reports `trace-eligible=true traced=false`, because the enclosing function also
has a slice parameter.

`VM::refresh_slot_buffers` classifies a frame's slots and sets one
`slots_all_numeric` flag for the **whole frame**;
`lookup_trace_for_backward` returns the anchor unentered whenever that flag is
false and a numeric hook is installed — which go-rs always installs, because
Go's fixed-width overflow is what it decides. A slice, map, string or struct is
a `Value::Obj`, so one of them anywhere in the frame keeps every loop in that
function in the interpreter however numeric the loop itself is.

It cannot be closed from the frontend: a Go program cannot keep its composite
values out of its frames. fusevm already does the finer thing for globals
(flagged per index, with the trace's entry guard refusing only on the indices it
reads) and already knows which slots a trace touches
(`jit::collect_trace_slots`), so the per-slot version is a change in the same
file — but the published pin is the contract. Every value is correct either way;
this is a cost, not a divergence.

The other loop form that stays interpreted is `range` over a **slice, map or
string with a value variable**: the body has to call `GRANGE_VAL` to fetch the
element, and `jit::is_trace_op_allowed_at` refuses any `Op::CallBuiltin`
outright. That one is representational — a Go slice is a handle into go-rs's own
heap, not a `fusevm::Value::Array`, so there is no native op that can read an
element.

## A `select` whose send case must block deadlocks — waiting on a fusevm release

```go
out := make(chan int)
go func() {
    for i := 0; i < 3; i++ {
        select {
        case out <- i:          // parks, and is never revisited
        }
    }
}()
for i := 0; i < 3; i++ { <-out }   // go: 3   go-rs: deadlock
```

The order is what decides it. A `select` that runs *after* a peer parked works —
`try_select` reads live channel state and finds the parked sender — which is why
a receive case fed by a blocked sender is fine, and why the corpus file covers
that shape. It is a `select` that parks *first* that is lost.

Two things in `fusevm-0.26.7/src/sched.rs` combine:

- A select's send case does not register in the channel's `send_q`
  (`SchedReq::Select` pushes the goroutine onto `select_waiters` instead,
  `:280`), so a later receiver looking for a partner cannot see it.
- The parking paths do not re-check waiting selects. `SchedReq::Recv`,
  `RecvOk` and `Send` each call `recheck_selects()` only on the branch where
  they *succeeded* (`:245`, `:255`, `:266`); the `else` branch that parks the
  goroutine does not (`:248`, `:258`, `:269`).

So the receiver parks without waking the select, and the select waits for a
receiver it was never told about. Closing it upstream is either half: register
select cases in the channel queues, or re-check waiters when a goroutine parks.
The frontend cannot reach it — `Op::Select` is the only primitive that can wait
on several channels at once, and a two-case cancellation `select` is exactly
what it exists for.

## A nil channel in a `select` aliases the first channel made — waiting on a fusevm release

```go
real0 := make(chan int, 1)
real0 <- 111
var nilch chan int
select {
case v := <-nilch:  fmt.Println("nil-fired", v)   // go-rs takes this case
default:            fmt.Println("default")        // go takes this one
}
```

Go blocks forever on a nil channel, so a `select` over one takes its `default`.
go-rs evaluates the nil to `Value::Undef`, `SchedReq::Select` reads the case's
channel with `to_int()`, and the result is `0` — the id of the *first* channel
the program made. The case is therefore ready whenever that unrelated channel
is, and takes its value: above, `real0` loses the `111` it was holding and the
program then deadlocks waiting for it.

This is the worse of the two, because it is a silent wrong answer rather than a
hang. It needs an id that cannot collide with a real channel — the ids are
indices into the scheduler's `chans` vector, so `0` is a valid one and the
frontend has no sentinel it can emit instead: `try_recv` on an out-of-range id
raises a panic rather than blocking, which is not what a nil channel does.

## A package variable whose initializer does not show its type has no address

```go
type W struct{ v int }
var w = W{3}
var g = w.v             \/\/ a field read: the declaration does not name the type
func bump() { p := &g; *p++ }   \/\/ go-rs: cannot assign through a pointer to a non-composite value
```

`&x` on a scalar, pointer, interface, func or channel variable is the
variable's own cell. A local whose address is taken always gets one. A package
variable is put in a cell only when its declaration shows its type: a written
type, or an initializer that is a literal, a conversion, `len` \/ `cap`, another
such variable, or a call whose declared results are scalar.

`&xs[i]` and `&s.f` are references to the element or field and need the
container's static type to be known.

## A pointer nested inside a printed value prints as the value

```go
p := point{1, "a"}
fmt.Println(outer{p: &p})   // go: {0xc000010030}  go-rs: {{1 a}}
```

A pointer *operand* is right: `&T{…}` / `new(T)` (a `by_ref` handle) and `&x`
(a `HostObj::Ptr`) print as `&{1 a}` / `&[1 2]` / `&map[k:1]` under every verb,
and `%T` names them `*main.T` (`parity-scripts/pointer_operand_printing.go`).
One level down Go prints the pointer's hex address instead, which no two runs
reproduce, so go-rs keeps printing the value there rather than inventing an
address.

## `append` capacity follows an approximation of Go's escape analysis

```go
func build() []int { var r []int; r = append(r, 1); return r }
q := build()
fmt.Println(cap(q))   // go: 4 (build is inlined; r stays in main's frame)   go-rs: 1
```

The growth rule is Go's: `runtime.nextslicecap`, then the byte size rounded up
to the allocator's size class (a block of pointers over 512 bytes loses 8 bytes
to the malloc header), with the element size taken from the slice's static type
(`host::GAPPEND_SIZE`). On top of it, an `append` to an empty slice whose
backing array stays in the frame lands in a 32-byte stack buffer when the
elements fit (`cap == 4` after one `append` to a `[]int`, not `1`), and that
verdict is an escape analysis (`src/escape.rs`): a flow graph over locals with
sinks for stores to globals, maps, channels and goroutines, `fmt` operands,
`&x`, and returns, plus per-function summaries of what each parameter does.

It is an approximation, deliberately biased to "escapes" (the heap capacities
are what go-rs produced before it existed). What it does not model:

- **Inlining.** Go decides after inlining, so a small function returning a
  slice it built lets the caller's use decide; here a returned slice always
  escapes. The same applies to a closure called in place.
- **Element flow through containers it cannot type.** A `[]T` read through an
  index or `range` carries the container's flows unless the container's written
  type shows scalar elements, so a slice of slices or pointers is treated as
  aliasing its contents.
- **Slices held in a struct field or a map value.** An `append` whose base is
  not a plain local variable gets the heap rule.
- **The standard library is a table**: packages whose functions do not keep a
  slice argument (`strings`, `bytes`, `slices`, `maps`, `strconv`, `sort` except
  the `Interface` and `Slice` entry points, `errors.Join`) and the rest, which
  do. A new package falls on the "keeps" side.

## `%T` in a computed format string names the rendered type

```go
var v any = myErr{"e"}       // myErr has an Error() string method
f := "%T\n"
fmt.Printf(f, v)             // go: main.myErr    go-rs: string
```

`fmt` reaches `Error()`/`String()` through the linker-synthesized `$stringify`,
which the compiler wraps around an operand only when its verb prints text. For
a literal format the compiler reads each operand's verb, so `%T`, `%d` and
`%#v` see the operand itself. A format held in a variable is only known at run
time, and every operand is then wrapped as `%v` would need — so `%T` sees the
`string` the method returned.

## A failed anonymous-interface assertion names its method set, not its signature

```go
var err error = errors.New("x")
_ = err.(interface{ Unwrap() error })
// go:    panic: interface conversion: *errors.errorString is not
//        interface { Unwrap() error }: missing method Unwrap
// go-rs: panic: interface conversion: *errors.errorString is not
//        interface{Unwrap/0:error}: missing method Unwrap
```

Whether the assertion succeeds is right — that is method-set containment on
signatures, and it is what `errors.Is`/`As` rely on. Only the panic *text*
differs, because the parser canonicalizes an inline interface to
[`method_sig`]-encoded names (`src/ast.rs`) rather than keeping the written
source, which it cannot recover: tokens carry a line but no byte offset.

A *named* interface is not affected — `x.(Stringer)` panics with Go's exact
`interface conversion: int is not main.Stringer: missing method String`, and so
does `x.(error)`. The dynamic-type half of the message is Go's too: the
synthesized `errors` type is named `*errors.errorString` (re-measured at go-rs
0.1.14 against go1.27.2), so only the interface's spelling differs.

## `fmt.Errorf` used as a value panics

```go
ef := fmt.Errorf            // go: an error-building func   go-rs: panic: nil pointer dereference
```

Every other natively implemented stdlib function is a value: `pkg::stdlib_func_value`
writes a literal of its signature that forwards to the call
(`func(a ...any) (int, error) { return fmt.Println(a...) }`), and the selector
lowers to it (`parity-scripts/stdlib_func_value.go`). `fmt.Errorf` is left out
because the forward would be wrong rather than missing: `Errorf` picks its
result type (plain, `*wrapError`, `*wrapErrors`) by counting the `%w` verbs in
its format at compile time, and inside the forwarder the format is a parameter,
so `%w` would wrap nothing. Closing it needs `Errorf`'s wrap decision moved to
run time.

`%T` of any function value — a literal, a declared function or one of these —
prints `func()`, not its signature.

## The heap is never collected, so a print in a loop retains its result

`heap_alloc` only pushes; nothing frees, and `heap_reset` runs once per program.
Every heap value a program builds is retained for the run, so a loop that builds
one per iteration grows without bound. 200k iterations of `fmt.Fprintln(os.Stdout,
"x")` — which returns `(n, err)` through the writer's `Write` — peak at 99 MB
against 11.5 MB for the same loop as `fmt.Println("x")`, about 440 bytes an
iteration.

This is why `fmt.Print`/`Printf`/`Println` have two builtin ids each: the
statement form answers `Undef` and allocates nothing, and only a print whose
result is read builds the pair (`Compiler::discard_print`). That keeps the
common case free but does not address the general problem — any loop over
`strconv.Atoi`, `append`, or a struct literal has the same shape.

## A sender blocked on a channel that is then closed does not panic

```go
ch := make(chan int)
go func() { defer func() { fmt.Println(recover()) }(); ch <- 1 }()
close(ch)   // go: the sender panics "send on closed channel"
            // go-rs: the sender stays parked; if nothing else runs, a deadlock report
```

`close` of a closed or nil channel, a send on a channel that is already closed
(a plain send or a `select` send case) and the zero value a receive yields are
all as Go's: the frontend keeps the set of closed channels
(`host::GCHAN_CLOSE_CHECK` / `GCHAN_SEND_CHECK`) because the scheduler marks a
channel closed without checking it. What it cannot see is a goroutine already
*blocked* in a send when the channel is closed: the scheduler wakes blocked
receivers on a close and leaves blocked senders parked. Waking them with a
recoverable panic needs the scheduler to do it.

## `time` is the deterministic subset only

`time` is vendored (`goroot/time.go`): `Duration` arithmetic, `String()`,
`ParseDuration`, UTC and fixed-zone `Time` values (`Date`, `Unix*`, `Add`, `Sub`,
`AddDate`, `Truncate`, `Round`, the calendar accessors, `Format`, `Parse`),
`Now` / `Since` / `Until` over a monotonic clock, and `Sleep`, `After`, `Tick`,
`Timer`, `Ticker`, `AfterFunc`. What is not there: named zones
(`LoadLocation`; `Local` is UTC), the encoding methods (`MarshalJSON`,
`MarshalText`), `ISOWeek`, and `Parse` of a zone abbreviation other than `UTC`
(it becomes a zero-offset fixed zone carrying that name).

The scheduler has no timer queue, so a sleeper waits by re-reading the clock and
yielding (a `len` on a nil channel, which requeues the goroutine) with a bounded
real sleep between reads, and wakes in deadline order among sleepers. A sleeping
goroutine therefore always counts as runnable: a program whose only other
goroutines are blocked forever waits out its sleepers rather than reporting a
deadlock, as Go does, but it burns a wakeup per millisecond while it does.

## A generic function reached as a value is not told its type arguments

```go
func zero[T any]() T { var z T; return z }
f := zero[int]
fmt.Println(f())                     // go: 0        go-rs: <nil>
next, stop := iter.Pull(seq)         // after the sequence ends:
v, ok := next()                      // go: 0 false  go-rs: <nil> false
```

A generic function called by name receives its type arguments at the call, and
a method of a generic type reads them off its receiver, where the literal that
built the value recorded them (`host::STRUCT_TARGS`). A generic function called
through a function value or by a `go` / `defer` statement, and `iter.Pull`'s
vendored body, have neither source: `T(x)` is the identity there and `var z T`
is the nil that arithmetic and concatenation treat as the identity.

## `%#v` of a nil pointer reached through an untyped value

A nil pointer, func or channel is named by its static type as an operand and as
a struct field or slice element (`parity-scripts/sharp_v_typed_nil_fields.go`),
and a nil interface field is written `T(nil)`. What stays untyped is a nil
pointer reached only through a *value* whose static type go-rs does not carry:
a result of a call through a function value, or an `any` holding one.

## A conversion between pointers to two struct types keeps the operand's type

```go
type U struct{ A int }
type V U
u := U{1}
fmt.Printf("%T\n", (*V)(&u))   // go: *main.V   go-rs: *main.U
```

`(*T)(p)` is kept in the AST as a call of `*T`, and a pointer to a defined
scalar takes `*T` as its static type and interface tag
(`parity-scripts/pointer_type_conversion.go`). A struct pointer is the
struct's own handle, which carries its type name and is shared with `u`, so
re-tagging it as `V` would change what `u` reports too. It keeps `*U`; field
access and writes through it are unaffected.

## Unsupported stdlib calls

Writer-directed output is implemented. `fmt.Fprint` / `Fprintf` / `Fprintln`
rewrite to `w.Write([]byte(fmt.Sprint*(…)))`; `io` and `bytes` are vendored
(`goroot/io.go`, `goroot/bytes.go`); and `strings.Builder` and `os.Stdout` /
`os.Stderr` are synthesized and qualified under their native packages
(`goroot/strings_builder.go`, `goroot/os_file.go`).

What is still missing from that corner:

- **`Cap` / `Grow`** on `strings.Builder` and `bytes.Buffer` are deliberately
  absent: go-rs cannot reserve capacity, so answering would mean answering
  wrongly. (`Builder.Grow` is a no-op, which nothing can observe once `Cap` is
  gone.) A program calling `Cap` gets a compile error.
- **`bytes.Buffer`'s read half** — `Read`, `ReadString`, `Next`, `UnreadByte`
  and the read offset they share. The write half is what a program reaches for
  when it wants somewhere to write, and is what is vendored.
- **`bytes`'s `*Func` trimmers and the rarer functions** — `TrimFunc`,
  `TrimLeftFunc`, `TrimRightFunc`, `LastIndexFunc`, `FieldsFunc`,
  `LastIndexAny`, `CutLast`, `Title`, `ToValidUTF8`, the `*Special` case
  mappings and the `iter` sequences (`Lines`, `SplitSeq`, …) are not vendored;
  a call is a compile error. The common package functions are
  (`parity-scripts/bytes_package_funcs.go`).
- **`fmt`'s scanners have no complex operands.** `Scan` / `Sscan` / `Fscan`
  and their `ln` / `f` forms are Go's `scan.go` (`goroot/fmt_scan.go`), but
  go-rs has no complex types, so the `*complex64` / `*complex128` cases are
  not there; such an operand fails with `can't scan type: *<nil>` where Go
  stores the value.
- **`os.File` has no metadata or positioning.** `Open` / `Create` /
  `OpenFile` / `ReadFile` / `WriteFile` / `Remove` and `File.Read` / `Write` /
  `WriteString` / `Close` / `Name` / `Fd` are Go's own bodies over `read(2)` /
  `write(2)` intrinsics (`goroot/os_file.go`), but `Stat` / `Lstat` /
  `FileInfo`, `Seek` / `ReadAt` / `WriteAt`, `Mkdir` / `MkdirAll` /
  `RemoveAll` / `Rename`, `ReadDir`, `Getwd` / `Chdir`, `TempDir` /
  `CreateTemp` / `MkdirTemp` and `Chmod` are not there: a call is a compile
  error. `ReadFile` sizes its first buffer with an `fstat(2)` intrinsic in
  place of `f.Stat()`, so `cap` of its result matches Go's.
- **`os.PathError` and `os.FileMode` are resolved by the linker.** Type
  aliases are resolved per file (`parser::resolve_type_aliases`), so the two
  names `os` declares as aliases of the `io/fs` types cannot reach a
  program's file that way; the linker rewrites `os.PathError` /
  `os.FileMode` to `fs.PathError` / `fs.FileMode` wherever a program writes
  them (`pkg::OS_TYPE_ALIASES`). A generic alias (`type A[T any] = []T`, Go
  1.24) is a parse error.
- **`os.O_*` are variables.** Go declares `O_CREATE` and the other flags as
  constants of the platform's `syscall` values; their numbers differ between
  Linux and Darwin, and go-rs reads them from the host at start-up, so a
  constant expression over one (`const f = os.O_CREATE | os.O_TRUNC`) is
  evaluated at run time. The value and its `int` type are Go's.

## Constant-overflow is diagnosed only where the constant's type is certain

```go
var x = 1 << 63   // go: compile error — overflows int    go-rs: -9223372036854775808
```

The checked cases (`tests/eval.rs`
`constant_overflow_and_division_by_zero_are_compile_errors`) are a conversion
`T(c)` of an untyped integer constant to an integer type, a typed `var` /
`const` declaration with such an initializer, `x := c` (which gives `x` type
`int`), and an integer division or remainder by a constant zero. `c` is a
literal-only expression or names package-level untyped constants (or `main`'s
top-level ones), folded exactly in `i128`; a converted constant is emitted as
that exact value, so `int64(big >> 8)` with `const big = 1 << 70` is right
(`parity-scripts/constant_range_boundaries.go`). Three things leave a case
unchecked rather than risk rejecting a valid program:

- `var x = c` lowers to the same statement as `const x = c`, and an untyped
  constant may exceed `int`.
- A literal above `int64` is held as its `uint64` bit pattern, both by the
  lexer (`18446744073709551615`) and by the parser's exact folding (`1<<64 - 1`
  becomes `uint64(-1)`), and the pattern alone does not say whether the value
  was typed — so a constant built from one is not folded.
- A constant declared inside a function other than `main` is a local, and
  locals are not folded.

The same missing knowledge leaves one corner of exact constant arithmetic open:
a shift of a *stdlib* constant above `int64`. A constant the program declares
itself now folds exactly — `const big = 1<<64 - 1; uint64(big >> 4)` prints
`1152921504606846975` in both (re-measured at go-rs 0.1.14 against go1.27.2) —
but `math.MaxUint64` does not:

```go
fmt.Println(uint64(math.MaxUint64 >> 1)) // go: 9223372036854775807   go-rs: 18446744073709551615
```

`big` is held as `uint64(-1)` (above), so at run time it is a `uint64` bit
pattern with no static type to make `>>` logical.

## Transcendental `math` functions differ from Go in the last bit

```go
for i := 0; i < 20000; i++ {
	v := -700 + float64(float64(i)*0.0713)
	fmt.Println(math.Pow(1.0001, v), math.Sin(v), math.Atan(v))
}
// go-rs differs from go 1.27.1 (darwin/arm64) in the last printed digit on
// 19894 of the Pow lines, 5452 Sin, 5531 Atan, 7846 Hypot, 5044 Log10, ...
```

`Sin`, `Cos`, `Tan`, `Asin`, `Acos`, `Atan`, `Atan2`, `Sinh`, `Cosh`, `Tanh`,
`Exp`, `Log`, `Log2`, `Log10`, `Pow`, `Cbrt` and `Hypot` are host builtins over
Rust's `f64` methods, which call the platform's libm. Go computes them with its
own algorithms (`math/sin.go`, `pow.go`, …), so the two agree only to within an
ulp or so. `Sqrt`, `Floor`, `Ceil`, `Trunc`, `Abs`, `Mod` and `Copysign` are
exact in both and agree. Closing it means porting Go's algorithms; for byte
parity the port also has to fuse `x*y + z` into one rounding wherever Go's
compiler does, which on arm64 (and not on amd64) is every such expression —
the same reason a user's own `a*b + c` can differ from Go on arm64.

## Constant folding keeps a signed zero

```go
fmt.Println(-float32(0))   // go: 0     go-rs: -0
```

Go's constants are exact rationals with no signed zero, so `-float32(0)` folds
to `0` at compile time. go-rs evaluates the negation at run time on an IEEE
`f64`, which does have `-0`. A *variable* zero is right in both (`z := float32(0);
-z` prints `-0` in each). Closing it needs the same constant-evaluation pass the
overflow diagnosis above wants.

## Rebinding through a pointer to a slice that escapes the function

```go
type W struct{ out *[]int }
var s []int
w := W{&s}
*w.out = append(*w.out, 1)   // go: s == [1]   go-rs: s == []
```

`*p = v` through a pointer to a slice or map retargets the pointer object
(`b_deref_set`) instead of overwriting the slice in place, so a `t := s` taken
earlier keeps its old header as Go's does. The variable `p` addresses is then
reloaded through `p` where the compiler can see which variable that is: after a
call handed `&s` (or `&b.f`, `&xs[i]`) as an argument — the accumulator idiom
`func add(out *[]int, v int) { *out = append(*out, v) }` — and after a `*p = v`,
a call handed `p` or a pointer method called on `p` (`p.Push(v)` for a
`type Stack []int`) when `p := &s` is a local of the same function
(`parity-scripts/pointer_to_slice_rebind.go`). A pointer that leaves those
sight lines — stored in a struct field or a map, captured by a closure, handed
to a `go` / `defer` call — still writes only the pointer, and `s` keeps its old
value. So does a second pointer to the same variable: `p1, p2 := &s, &s` and
`*p1 = …` leaves `*p2` on the old slice. Closing these needs `&s` to address
the variable's storage rather than the slice object — the same change the
package-variable `&x` entry above wants. `container/heap` is not affected: a
`*IntHeap` enters `heap.Interface` as a `*T` box around the pointer itself, so
`Push` / `Pop` retarget the same pointer the program holds
(`parity-scripts/defined_slice_pointer_iface.go`); only a `pq` *variable*
whose `&pq` was boxed reads the old header until a call hands `&pq` again.

## A string cannot hold invalid UTF-8

```go
s := "aé中z"
c := s[1:2] // the first byte of a two-byte code point
fmt.Println(len(c))
fmt.Printf("%q %x %d\n", c, c, c[0])
// go:    1 / "\xc3" c3 195
// go-rs: 3 / "�" efbfbd 239
```

A Go string is an arbitrary byte sequence and a slice expression cuts bytes, so
a cut that lands inside a code point yields a string that is not valid UTF-8.
go-rs holds a string as fusevm's `Value::Str` — a Rust `String`, which is
UTF-8 by construction — so the cut is replaced lossily with U+FFFD, and `len`,
`%q`, `%x` and the byte read all answer about the replacement instead.

This is a representation gap, not a formatting one: closing it means a byte
string in the shared VM (`Value::Str` is fusevm's, used by every frontend), so
it is not a change go-rs can make alone.

Go's own `math/bits` meets it in `Reverse8` and `Reverse16`, which index a
string constant of bytes (`rev8tab`) — `bits.Reverse8(1)` is `194` (the first
byte of U+0080's encoding) where Go answers `128`.
So do `encoding/hex` and `encoding/base64`, whose decode tables are string
constants of `\xff` bytes (`reverseHexTable`, `decodeMapInitialize`):
`hex.DecodeString` reports `invalid byte` on valid input, and
`base64.NewEncoding` panics `encoding alphabet includes duplicate symbols`.
Their encoding halves do not index such a table and agree with Go.

## A `type` declaration inside a function body is not scoped to its block

```go
func a() { type T struct{ X int } }
func b() { type T struct{ Y string } }   // go: two types   go-rs: one, from `b`
```

A body-local `type` is parsed and hoisted to the program's declarations, which
is where the compiler reads every type from. That is right for everything the
name is observable through — `%T` prints `main.T` whether the declaration was
local or package-level — and wrong only when two blocks declare *different*
types under one name, where the last one parsed wins (`fmt.Printf("%+v", T{1})`
in `a` prints `{Y:1}` at go-rs 0.1.14). A local declaration that
shadows a package-level name has the same collision.

Closing it needs a scope chain in the parser and mangled names in the program,
so that `T` in `a` and `T` in `b` are two entries. The gate for what does work
is `parity-scripts/local_type_decl.go`.

Re-assessed: the `%T` hazard that made this look worse than it is can be
designed out. Mangle only on an actual collision — a local type name declared
once in the whole program, which is every existing program, keeps its name and
its `%T` output untouched, and only the second declaration of a shared name
needs a display name beside its mangled one. What remains is the part that was
always the work: a rename walker over one function body's *type positions*,
where a reference may precede the declaration. It is tractable and it is the
lowest-value item on the list — the collision needs two same-named local types
in one program to be observable at all.

## `%w` outside `fmt.Errorf` renders instead of reporting

```go
fmt.Printf("%w\n", errors.New("gone"))
// go:    %!w(*errors.errorString=&{gone})
// go-rs: gone
```

`%w` is `fmt.Errorf`'s wrap verb; `Printf` rejects it. go-rs lowers `Errorf` to
the same `Sprintf` (reading `%w` off the format separately to pick the wrap
type), so the one format path has to accept `%w` and render it as `%v`. Keeping
`Errorf` correct is worth more than rejecting a verb that is only ever written
inside it. Separating them means giving `Errorf` its own formatter entry point.

## A written generic type is erased to its bare name

```go
type Pair[K comparable, V any] struct{ Key K; Val V }
fmt.Printf("%T\n", []Pair[string, int]{})   // go: []main.Pair[string,int]
                                            // go-rs: []main.Pair
var v any = &Node[float64]{}
_, ok := v.(*Node[int])                     // go: false   go-rs: true
```

A generic *value* carries its type arguments, so `%T` and `%#v` of one name
them. A written type does not: the parser drops the bracketed arguments, so a
slice of an instantiation is named without them, and an assertion or type
switch cannot tell two instantiations of one type apart.

## There is no type checker, so most type and scope errors build

go-rs diagnoses the errors listed in the README (constant range, import not
used, missing return, return-value count, label misuse, and a handful more) and
nothing else of Go's static checking. Each of these is a build error in `go` and
runs in go-rs:

```go
func main() { x := 1; fmt.Println("a") }          // declared and not used: x
func main() { fmt.Println(undefinedName) }         // undefined: undefinedName
func main() { x := 1; x := 2; fmt.Println(x) }     // no new variables on left side of :=
func main() { var s string = 5; fmt.Println(s) }   // cannot use 5 as string
func main() { fmt.Println(1 + "a") }               // mismatched types
func main() { const c = 1; c = 2 }                 // cannot assign to c
func main() { fmt.Println(int(3.5)) }              // constant 3.5 truncated to integer
```

Closing these needs static types for every expression, which the compiler does
not carry (`infer` returns a coarse `NumType`). The two that need only scopes —
unused variables and `:=` without a new variable — are blocked on `func main`
sharing the global scope (`scope.rs`): a package-level `var` and a `main` local
are not told apart once the globals are prepended to `main`'s body.

An unrecovered panic's first stderr line also differs for values `go` prints
specially: `panic(S("x"))` for `type S string` prints `panic: main.S("x")`, and a
struct or slice prints its type and address (`panic: (main.T) 0x…`); go-rs prints
the value as `%v` would. `recover()` of a nil panic and of a slice
conversion failure report `%T` as `runtime.errorString` where Go has
`*runtime.PanicNilError` / `runtime.boundsError`. Exit codes and stdout agree.
