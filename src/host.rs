//! Host builtins and the strict numeric hook for go-rs.
//!
//! fusevm runs the lowered chunk; this module supplies the runtime behavior the
//! bytecode can't express directly: the `fmt` print family (`Println`/`Print`/
//! `Printf`) and the Go builtins `println`/`print`, plus a [`numeric_hook`] that
//! gives `+` its string-concatenation overload and `<`/`==`/… their string
//! ordering, wraps overflowing integer arithmetic, and decides nil and mixed
//! `int`/`float64` identity. Values render with Go's `fmt` `%v` rules
//! ([`go_str`]).

use fusevm::{NumOp, Value, VM};
use std::cell::RefCell;
use std::collections::HashMap;

/// `fmt.Println` — space-separated operands, trailing newline, to stdout.
pub const GPRINTLN: u16 = 800;
/// `fmt.Print` — operands with Go's between-non-strings spacing, to stdout.
pub const GPRINT: u16 = 801;
/// `fmt.Printf` — format string + args, to stdout.
pub const GPRINTF: u16 = 802;
/// `fmt.Println` in a value position — prints, then answers `(n, nil)`.
///
/// Split from [`GPRINTLN`] because the pair is a heap slice and the heap is
/// never collected, so a statement-position print must not build one. The
/// compiler picks between them; see `Compiler::discard_print`.
pub const GPRINTLN_N: u16 = 808;
/// `fmt.Print` in a value position — prints, then answers `(n, nil)`.
pub const GPRINT_N: u16 = 809;
/// `fmt.Printf` in a value position — prints, then answers `(n, nil)`.
pub const GPRINTF_N: u16 = 986;
/// Go builtin `println` — space-separated, trailing newline, to stderr.
pub const GEPRINTLN: u16 = 803;
/// Go builtin `print` — no spacing, to stderr.
pub const GEPRINT: u16 = 804;
/// `__rust_compile("<base64>", line)` — compile an inline `rust {}` block.
pub const GFFI_COMPILE: u16 = 805;
/// FFI dispatch: call an exported inline-Rust symbol by name.
pub const GFFI_CALL: u16 = 806;
/// `--dap` per-statement line marker (only emitted by `compile_debug`).
pub const DBG_LINE: u16 = 807;
/// `make([]T, n)` / `make(map[K]V)` — allocate a zeroed slice or empty map.
pub const GMAKE: u16 = 810;
/// `[]T{...}` slice composite literal.
pub const GSLICE_LIT: u16 = 811;
/// `map[K]V{...}` map composite literal (stack: k0,v0,k1,v1,...).
pub const GMAP_LIT: u16 = 812;
/// `x[i]` read — slice index (bounds-checked) or map lookup.
pub const GINDEX_GET: u16 = 813;
/// `x[i] = v` write — slice index or map insert.
pub const GINDEX_SET: u16 = 814;
/// `len(x)` — slice/map/string length.
pub const GLEN: u16 = 815;
/// `cap(x)` — slice capacity (its length in this model).
pub const GCAP: u16 = 816;
/// `append(s, elems...)` — extend a slice, returning the (same) handle.
pub const GAPPEND: u16 = 817;
/// `delete(m, k)` — remove a map key.
pub const GDELETE: u16 = 818;
/// `T{...}` struct composite literal (stack: typeName, f0name,f0val, ...).
pub const GSTRUCT_NEW: u16 = 820;
/// `s.field` read on a struct.
pub const GFIELD_GET: u16 = 821;
/// `s.field = v` write on a struct.
pub const GFIELD_SET: u16 = 822;
/// Deep-copy a struct value (Go struct value semantics on assign/pass/return).
pub const GSTRUCT_COPY: u16 = 823;

/// Copy a struct value at a *bind* site — an assignment, an argument, a return,
/// a container store, a `range` binding. Unlike [`GSTRUCT_COPY`] it is the
/// identity on a handle marked `by_ref`, which is a Go **pointer**: Go copies a
/// struct value at every one of those sites and copies nothing at all through a
/// pointer, so `q := p` on a `*T` has to share what `p` points at.
pub const GSTRUCT_BIND: u16 = 857;

/// `os.writeFd(fd, p)` — the `write(2)` behind every `*os.File`, which no Go
/// source in `goroot/` can name: the count written, or the negated errno.
pub const GWRITE_FD: u16 = 858;
/// `os.readFd(fd, p)` — the `read(2)` behind every `*os.File`, into `p`: the
/// count read (0 at end of file), or the negated errno.
pub const GREAD_FD: u16 = 1016;
/// `os.openFd(name, flag, perm)` — `open(2)`: the descriptor, or the negated errno.
pub const GOPEN_FD: u16 = 1017;
/// `os.closeFd(fd)` — `close(2)`: 0, or the errno.
pub const GCLOSE_FD: u16 = 1018;
/// `os.fdSize(fd)` — `fstat(2)`'s size, or -1.
pub const GFD_SIZE: u16 = 1019;
/// `os.unlinkPath(name)` — `unlink(2)`: 0, or the errno.
pub const GUNLINK_PATH: u16 = 1020;
/// `os.rmdirPath(name)` — `rmdir(2)`: 0, or the errno.
pub const GRMDIR_PATH: u16 = 1021;
/// `syscall.strerror(n)` — the text Go's `Errno.Error` table holds for `n`.
pub const GSTRERROR: u16 = 1022;
/// `syscall.sysConst(name)` — a platform-dependent errno / `O_*` value.
pub const GSYS_CONST: u16 = 1023;
/// `fmt.ptrElemKind(arg)` — `reflect.ValueOf(arg).Elem().Kind()` for the one
/// pointer the vendored scanner's type switch cannot name: a pointer to a
/// defined scalar (`*Celsius`), answered with its underlying basic type
/// (`float64`). Anything else answers `""`.
pub const GPTR_ELEM_KIND: u16 = 1024;
/// `fmt.setPtrElem(arg, v)` — `reflect.Value.Elem().Set*`: store `v` through
/// such a pointer.
pub const GPTR_ELEM_SET: u16 = 1025;
/// → `Bool`: whether a panic a deferred call superseded (Go's `_panic.link`
/// chain, printed above the fatal one) still waits for `$stringify` to render it.
pub const GPANIC_CHAIN_TODO: u16 = 1026;
/// → the oldest superseded panic value not yet rendered.
pub const GPANIC_CHAIN_NEXT: u16 = 1027;
/// `[rendered]` → record the rendering of [`GPANIC_CHAIN_NEXT`]'s value.
pub const GPANIC_CHAIN_RENDER: u16 = 1028;

/// The host intrinsics the vendored `os`, `syscall` and `fmt` sources call, by
/// their qualified name: each lowers to a [`fusevm::Op::CallBuiltin`] of its
/// arguments, in order.
pub const FILE_INTRINSICS: &[(&str, u16, u8)] = &[
    ("sync.fatal", GFATAL, 1),
    ("os.writeFd", GWRITE_FD, 2),
    ("os.readFd", GREAD_FD, 2),
    ("os.openFd", GOPEN_FD, 3),
    ("os.closeFd", GCLOSE_FD, 1),
    ("os.fdSize", GFD_SIZE, 1),
    ("os.unlinkPath", GUNLINK_PATH, 1),
    ("os.rmdirPath", GRMDIR_PATH, 1),
    ("os.statPath", GSTAT_PATH, 3),
    ("os.statFd", GSTAT_FD, 2),
    ("os.seekFd", GSEEK_FD, 3),
    ("os.dirEntries", GDIR_ENTRIES, 1),
    ("os.mkdirPath", GMKDIR_PATH, 2),
    ("os.renamePath", GRENAME_PATH, 2),
    ("os.symlinkPath", GSYMLINK_PATH, 2),
    ("os.chmodPath", GCHMOD_PATH, 2),
    ("os.chdirPath", GCHDIR_PATH, 1),
    ("os.linkTarget", GLINK_TARGET, 1),
    ("os.workDir", GWORK_DIR, 0),
    ("os.envValue", GENV_VALUE, 1),
    ("os.envSet", GENV_SET, 3),
    ("os.runtimeRand", GRUNTIME_RAND, 0),
    ("math/rand.runtimeRand", GRUNTIME_RAND, 0),
    ("math/rand/v2.runtimeRand", GRUNTIME_RAND, 0),
    ("syscall.strerror", GSTRERROR, 1),
    ("syscall.sysConst", GSYS_CONST, 1),
    ("fmt.ptrElemKind", GPTR_ELEM_KIND, 1),
    ("fmt.setPtrElem", GPTR_ELEM_SET, 2),
];
/// `slices.sliceOverlap(a, b)` — whether two slices share a backing array and
/// their element ranges intersect. The vendored `slices.overlaps` asks this in
/// place of Go's `unsafe` address arithmetic, which go-rs has no model of.
pub const GSLICE_OVERLAP: u16 = 987;
/// The range keys of a value as a slice: `0..len` for a slice/string, the keys
/// for a map. Lets `for … range` iterate slices and maps uniformly.
pub const GRANGE_KEYS: u16 = 824;
/// The runtime type name of a struct value (drives interface method dispatch).
pub const GTYPEOF: u16 = 825;
/// Go 1.21 builtin `min(a, b, …)` — the smallest of the (ordered) arguments.
pub const GMIN: u16 = 826;
/// Go 1.21 builtin `max(a, b, …)` — the largest of the (ordered) arguments.
pub const GMAX: u16 = 827;
/// Build a closure: stack `[cap0, …, capN, lambda_id]`; pushes a closure value.
pub const GCLOSURE_NEW: u16 = 828;
/// Read a closure's captured value by index: stack `[closure, idx]`.
pub const GCLOSURE_GET: u16 = 829;
/// Read a closure's target subroutine name-index (for `Op::CallDynamic`).
pub const GCLOSURE_NAMEIDX: u16 = 819;
/// → `Int` handle of a new (empty) defer frame — one per invocation of a
/// function that has `defer` statements. The function keeps the handle in a
/// local, so each goroutine's frames are its own. (IDs 830–880 belong to the
/// `stdlib` submodule.)
pub const GDEFER_ENTER: u16 = 881;
/// `[closure, frame]` → push a deferred closure onto defer frame `frame`.
pub const GDEFER_PUSH: u16 = 882;
/// `[frame]` → `Int` count of deferred closures in `frame` (drives the drain).
pub const GDEFER_LEN: u16 = 883;
/// `[frame]` → pop and return the most-recently-deferred closure of `frame`.
pub const GDEFER_POP: u16 = 884;
/// `[frame]` → release the (drained) defer frame.
pub const GDEFER_LEAVE: u16 = 885;
/// `[value]` → record a panic; execution unwinds to the current function's
/// defer drain (a deferred `recover()` may cancel it).
pub const GPANIC: u16 = 886;
/// → `Bool` whether a panic is currently propagating (drives unwind checks).
pub const GPANIC_ACTIVE: u16 = 887;
/// → the propagating panic value and clear it (nil if none) — Go's `recover()`.
pub const GRECOVER: u16 = 888;
/// If a panic is still propagating at program end, print it and exit non-zero.
pub const GPANIC_FINISH: u16 = 889;
/// `[in_goroutine]` → `Bool`: whether a panic still live at this return is
/// fatal — any live panic at the end of `main`, or one reaching a goroutine's
/// entry frame. When it is, the value moves to the fatal slot, so the
/// `Error()` / `String()` call that renders it runs with no panic in flight.
pub const GPANIC_FATAL: u16 = 939;
/// → the value [`GPANIC_FATAL`] moved to the fatal slot.
pub const GPANIC_FATAL_VALUE: u16 = 940;
/// Park the in-flight panic for the duration of one deferred call. Emitted by
/// the drain loop immediately before invoking a deferred closure.
///
/// Go runs a deferred function *normally* even while a panic is propagating: it
/// may call other functions, and only a `recover()` the deferred function makes
/// **itself** stops the panic. Leaving the panic flagged would make the unwind
/// check after each of those inner calls throw the deferred function out before
/// it reaches its `recover()`. Parking also records the call depth, which is
/// what makes the "directly" rule enforceable.
pub const GDEFER_PARK: u16 = 961;
/// Restore a parked panic after its deferred call returns, unless that call
/// recovered it (or panicked afresh, which supersedes).
pub const GDEFER_UNPARK: u16 = 962;

/// `[received, zero]` → `zero` when `received` is the drained-closed-channel
/// sentinel, else `received` itself. Every receive goes through this, so the
/// sentinel never escapes into a Go value.
pub const GCHAN_VAL: u16 = 963;
/// `[received]` → `Bool`: the `ok` of `v, ok := <-ch`. False exactly when the
/// receive found the channel closed and drained.
pub const GCHAN_OK: u16 = 964;
/// `[array, elemType]` → a copy of a fixed-size array value (Go array value
/// semantics on assign / pass / return / container read / container store /
/// channel send / `append` / `range`).
///
/// The element type is passed because an array and a slice are the same heap
/// object here, so only the written type says whether an element is itself a
/// value (copy) or a reference (share).
pub const GARRAY_COPY: u16 = 965;
/// `[container, item…]` → the same container with the items appended.
///
/// fusevm's `Op::CallBuiltin` carries its argument count in a `u8`, so one call
/// can take at most 255 stack values. A composite literal is not bounded by
/// that — `[]int{…}` with 256 elements is ordinary Go — so a literal longer
/// than one call can carry is built in chunks: the first chunk goes to
/// [`GSLICE_LIT`] / [`GMAP_LIT`] / [`GSTRUCT_NEW`] and each later chunk to this,
/// which dispatches on what it is handed (slice elements, `k,v` map pairs, or
/// `name,value` struct fields). Before this existed the count wrapped and the
/// literal silently lost every element past the first 255.
pub const GLIT_EXTEND: u16 = 966;
/// `[array, type]` → the same object, tagged as the fixed-size array type it
/// was written as, so `%T` and `%#v` can name it.
///
/// A `[N]T` and a `[]T` are the same `HostObj::Slice`, and the length is not
/// recoverable from the elements (`[3]int` and a 3-element `[]int` hold the
/// same thing), so the *written* type is stamped on the object where an array
/// value is born — a composite literal and a zero value. Every other array is a
/// copy of one of those, and [`GARRAY_COPY`] carries the tag across, so the tag
/// survives assignment, a parameter bind, a return and an `any` box alike.
pub const GARRAY_TAG: u16 = 967;
/// `[value, type]` → the value with every slice inside it stamped with its
/// *written* element type, for a `fmt` argument position only.
///
/// `fmt` reads `[]byte` as text under `%s`, `%q` and `%x` but distributes those
/// verbs over the elements of any other slice — `%q` of a `[]byte("ab")` is
/// `"ab"` and of a `[]int{97, 98}` is `['a' 'b']`. Nothing in the values tells
/// the two apart: both are integer elements. So the written type rides in from
/// the compiler, which walks it alongside the value and tags each slice node
/// (including the ones nested in an array, a slice or a map value). Like the
/// [`GF32_BOX`] / [`GU64_BOX`] width tags, the tagged value is a rebuilt copy
/// used for display only, so the program's own slice is untouched — and an
/// operand whose static type the compiler does not know is left untagged, where
/// the byte-slice guess from the element values stands in.
pub const GELEM_TAG: u16 = 968;
/// `[value, type]` → the value tagged with the defined type it was written as,
/// for a `fmt` argument position only.
///
/// `type Weekday int` declares a type distinct from `int` that is represented
/// exactly like one, so nothing at run time separates a `Weekday` from the `int`
/// holding the same number — but `%T` prints `main.Weekday` and `%#v` writes the
/// name too. The compiler knows the static type at the call site and tags the
/// operand here, the same way the `float32` and `uint64` width tags ride in.
/// Every verb but `%T` and `%#v` sees straight through it to the value.
pub const GNAMED_BOX: u16 = 969;
/// `[a, b, ne]` → Go's `==` (or `!=` when `ne` is 1) on two **interface**
/// operands: equal when the dynamic types match *and* the values do.
///
/// Go decides interface equality by dynamic type before value, so an `int` and a
/// `float64` are never equal however the numbers line up, and neither are two
/// struct types with identical fields. Nothing else in valid Go puts two
/// different types under one operator — arithmetic and ordered comparison on
/// mismatched types are compile errors, and an interface is unordered — so this
/// is the whole of the rule's reach.
///
/// It cannot be left to the native op or to [`numeric_hook`]. fusevm answers an
/// `Int`/`Float` pair natively by promoting the integer, so the pair never
/// reaches the frontend at all; and the pairs that *do* reach the hook land on
/// its rendered-string fallback, where `any(1) == any("1")` compares `"1"` with
/// `"1"` and says yes. So the compiler routes a comparison with an
/// interface-typed operand here instead of emitting `Op::NumEq`/`Op::StrEq`.
///
/// The dynamic type is `go_type_name` — the same function `%T` prints, which
/// already separates a struct type from another with the same fields, and a
/// typed nil (`HostObj::Nil`) from an untyped one. It does **not** separate two
/// integer widths: `int`, `int64` and `uint` are all `Value::Int` and all name
/// `int`, so `any(1) == any(int64(1))` is still wrong (BUGS.md).
pub const GIFACE_EQ: u16 = 970;
/// `[slice]` → the slice marked for expansion into a variadic builtin's operand
/// list, for `fmt.Printf(f, args...)` and its siblings.
///
/// A `fmt` builtin is compiled as `CallBuiltin(id, argc)` with `argc` fixed at
/// the call site, so a spread — whose length is only known at run time — cannot
/// be counted there. The compiler wraps the spread operand in this marker
/// instead and `pop_args` expands it back into the operand list, which is the
/// one place every `fmt` entry point already funnels through. Without it
/// `fmt.Sprintf(f, a...)` formats the *slice* as a single operand, so a wrapper
/// like `func log(f string, a ...any) { fmt.Printf(f, a...) }` silently prints
/// `[1 2]-%!d(MISSING)` where Go prints `1-2`.
pub const GSPREAD: u16 = 971;
/// `[value]` → a heap cell boxing `value`, for a variable captured by reference.
pub const GCELL_NEW: u16 = 890;
/// `[cell]` → read a boxed variable's current value.
pub const GCELL_GET: u16 = 891;
/// `[value, cell]` → store into a boxed variable (shared with its closures).
pub const GCELL_SET: u16 = 892;
/// `fmt.Sprintf(format, …)` — format and return the string (no output).
pub const GSPRINTF: u16 = 893;
/// `fmt.Sprint(…)` — concatenate operands (Go spacing) and return the string.
pub const GSPRINT: u16 = 894;
/// `fmt.Sprintln(…)` — like `Sprint` with spaces + trailing newline.
pub const GSPRINTLN: u16 = 895;
/// `s[low:high]` — a sub-slice/substring: stack `[recv, low, high]`.
pub const GSLICE_SUB: u16 = 896;
/// Enable recoverable runtime faults (emitted at program start when `recover` is
/// used).
pub const GSET_PANIC_MODE: u16 = 897;
/// Integer `a / b` with a divide-by-zero panic: stack `[a, b]`.
pub const GIDIV: u16 = 898;
/// Integer `a % b` with a divide-by-zero panic: stack `[a, b]`.
pub const GIMOD: u16 = 899;
/// A Go type conversion `T(v)`: stack `[value, typeNameConstIdx]` — the compiler
/// pushes the value then a constant naming the target type.
pub const GCONV: u16 = 900;
/// `[value]` → the runtime type name of a value (`int`/`string`/`bool`/`float64`,
/// a struct type name, `[]`/`map`/`func`, or `nil`) for type switches/assertions.
pub const GTYPETAG: u16 = 901;
/// `[value, "tag"]` → a single-result type assertion `x.(T)`: `value` if its type
/// matches, else a recoverable panic (`interface conversion`).
pub const GASSERT: u16 = 902;
/// `[iter, key]` → the loop value for `for key := range iter`. A string decodes
/// the rune (code point) starting at byte offset `key` (Go ranges strings by
/// rune); a slice/map indexes normally.
pub const GRANGE_VAL: u16 = 903;
/// `[dst, src]` → `copy(dst, src)`: copy `min(len(dst), len(src))` elements from
/// `src` (a slice, or a string for `copy([]byte, s)`) into `dst`, returning the
/// count. Writes through `dst`'s backing so a sub-slice destination aliases.
pub const GCOPY: u16 = 904;
/// `[map, key]` → the comma-ok map lookup `v, ok := m[key]` as a 2-element slice
/// `[value, present]`: the value (or zero) and whether the key was present.
pub const GMAP_GET2: u16 = 905;
/// `[base, xs]` → `append(base, xs...)`: a new slice of `base`'s elements
/// followed by every element of the spread slice `xs`.
pub const GAPPEND_SPREAD: u16 = 906;

/// `[a, b]` → `a / b` chosen at run time from the operand representations.
///
/// Go's `/` is integer division when both operands are integers and float
/// division otherwise, and the choice is made statically by the type checker.
/// go-rs's compiler infers a numeric category for most expressions, but some
/// forms (indexing a slice/map, a method result, an `interface{}` value) come
/// back `NumType::Unknown`; emitting the float `Op::Div` for those made
/// `xs[0] / 2` yield `3.5` where Go yields `3`. This builtin resolves the same
/// rule against the actual values, so an untyped-at-compile-time integer pair
/// still truncates toward zero (and panics on a zero divisor) like Go.
///
/// Numbered above the `stdlib`/`math` block (which runs to 921) — 907 collides
/// with `math.Sin`.
pub const GDYNDIV: u16 = 950;

/// `[value]` → the same handle, marked as a Go pointer (`&T{…}` / `new(T)`) so
/// `==` compares it by address rather than field by field.
pub const GPTR_MARK: u16 = 955;

/// `&x` on an existing variable — allocate a `HostObj::Ptr` addressing the
/// value's handle. A value that is not a heap object has no address to take, so
/// it passes through unchanged (see BUGS.md on `&` of a scalar).
pub const GPTR_TO: u16 = 859;

/// `*p = v` — overwrite the struct `p` points at, in place, so every other
/// pointer to it and the variable itself all see the new value.
pub const GDEREF_SET: u16 = 990;

/// `[x, zero, "elemTy"]` → `clear(x)` (Go 1.21): a map loses every entry; a
/// slice keeps its length and has each element set to a fresh copy of `zero`,
/// the element type's zero value (`elemTy` decides whether that copy recurses,
/// as for [`GARRAY_COPY`]). Writes through a sub-slice's shared backing.
pub const GCLEAR: u16 = 991;
/// `[value]` → the value inside an interface box (`HostObj::Named`), or the
/// value itself. Emitted where a value leaves an interface for its concrete
/// type: a successful `x.(T)`, a type-switch case naming one type, and the
/// receiver a dynamically dispatched method is handed.
pub const GUNNAME: u16 = 992;
/// `[p]` → `*p` for a pointer to a non-struct value: the value a
/// `HostObj::Cell` holds, or `p` itself (a struct, slice or map pointer is
/// its pointee's own handle). A pointer-receiver method on a defined
/// non-struct type is handed its receiver in such a cell.
pub const GDEREF: u16 = 993;
/// `[ch]` → the scheduler handle `len(ch)` / `cap(ch)` ask about: the channel
/// itself, or `-1` — a handle the scheduler never issues, so both answer `0` —
/// for a nil channel, whose `Undef` would otherwise read as channel `0`.
pub const GCHAN_HANDLE: u16 = 994;
/// A function's panic epilogue, after its deferred calls ran: if this frame is
/// a goroutine's entry and the panic is still live, it is fatal — print it and
/// exit, as [`GPANIC_FINISH`] does for `main`. Nothing above a goroutine's
/// entry frame can recover it.
pub const GPANIC_GOROUTINE_EXIT: u16 = 999;
/// `[ch]` → `ch`, after Go's `close` checks: a nil channel panics with
/// `close of nil channel`, a channel already closed with `close of closed
/// channel`, and any other is recorded closed. The scheduler marks a channel
/// closed without checking it, so the frontend keeps the closed set itself.
pub const GCHAN_CLOSE_CHECK: u16 = 1000;
/// `[ch]` → `ch`, after the check that sending on a closed channel is a
/// recoverable `send on closed channel` panic rather than a fatal scheduler
/// error.
pub const GCHAN_SEND_CHECK: u16 = 1001;
/// `[struct, "field"]` → `&s.field` for a field of scalar type: a
/// `HostObj::FieldRef` naming the struct that owns the field. One handle per
/// (struct, field), so two `&s.f` compare equal.
pub const GADDR_FIELD: u16 = 1002;
/// `[slice, i]` → `&s[i]` for an element of scalar type: a
/// `HostObj::ElemRef` on the backing array's slot, one handle per slot.
pub const GADDR_ELEM: u16 = 1003;
/// `[recv]` → `undef`, after raising the nil-dereference panic when `recv` is
/// a nil interface: the fall-through of a dynamically dispatched method call.
pub const GNIL_RECV: u16 = 1004;
/// `time.nowNano()` — the wall clock, in Unix nanoseconds.
pub const GTIME_NOW: u16 = 1005;
/// `time.monoNano()` — a monotonic clock, in nanoseconds since the process
/// started.
pub const GTIME_MONO: u16 = 1006;
/// `time.sleepHint(ns)` — block the thread for `ns` nanoseconds: the bounded
/// real sleep a waiting goroutine takes between clock checks.
pub const GTIME_SLEEP: u16 = 1007;
/// `[T0, T1, …]` — record the type arguments of the generic function about to
/// be called, as the type names its call site resolved (`""` when it could not).
/// The callee's prologue reads them with [`GTARG`]. Erased generics have no
/// other way to learn what `T` stands for.
pub const GSET_TARGS: u16 = 1008;
/// `[i]` → type argument `i` of the call being entered (`""` if unknown); a
/// negative `i` clears them, which the prologue does once it has read its own.
pub const GTARG: u16 = 1009;
/// `[typeName]` → the zero value of the named type: `0`, `0.0`, `""`, `false`,
/// a typed nil slice or map, or `undef` when the name says nothing.
pub const GZERO_OF: u16 = 1010;
/// `[slice, n, "elemTy"]` → `[n]T(slice)`: a fresh array of the slice's first
/// `n` elements (each copied as a value of `elemTy`). `[slice, n]` →
/// `(*[n]T)(slice)`: a pointer sharing the slice's backing. A shorter slice
/// panics.
pub const GSLICE_TO_ARRAY: u16 = 1011;
/// `[value, "type"]` → the value, tagged with its static pointer or channel
/// type only when it is nil, so `%#v` and `%T` can name the nil's type. A
/// non-nil value passes through untouched.
pub const GNIL_BOX: u16 = 1012;
/// `[info]` — the element size the next `append` rounds its new capacity by:
/// `size * 4 + stack * 2 + has_pointers`, or `0` when the element type is
/// unknown; `stack` says the slice's escape analysis verdict is "stays in the
/// frame", which gives an append to an empty slice a 32-byte buffer to grow
/// from. Consumed by the append that follows, and emitted after its operands
/// are evaluated.
pub const GAPPEND_SIZE: u16 = 1013;

/// `[count]` → `count`, panicking `negative shift amount` when it is negative.
pub const GSHIFT_COUNT: u16 = 1015;
/// `[tag, "type"]` → whether a value whose runtime tag is `tag` has the written
/// composite type: equal tags, or an unboxed slice, map or func, whose tag is
/// its bare kind.
pub const GTAG_IS: u16 = 1029;
/// `[struct, "T1", …]` → the struct, its generic type's arguments recorded.
pub const GSTRUCT_TARGS: u16 = 1030;
/// `[receiver, i]` → type argument `i` its [`GSTRUCT_TARGS`] recorded, `""` if
/// none was.
pub const GRECV_TARG: u16 = 1031;
/// `[rendered, operand]` → a `fmt` operand that prints `rendered` under the
/// verbs that call `String()` / `Error()` and `operand` under the rest: for an
/// operand whose verb is not known where the call is compiled.
pub const GSHOWN: u16 = 1032;
/// `os.statPath(name, follow, st)` — `stat(2)`, or `lstat(2)` when `follow` is
/// 0, into the six integers of `st`: size, mode, mtime seconds and nanoseconds,
/// device, inode. 0, or the errno.
pub const GSTAT_PATH: u16 = 1033;
/// `os.statFd(fd, st)` — `fstat(2)`, filling `st` as [`GSTAT_PATH`] does.
pub const GSTAT_FD: u16 = 1034;
/// `os.seekFd(fd, offset, whence)` — `lseek(2)`: the offset, or the negated errno.
pub const GSEEK_FD: u16 = 1035;
/// `os.dirEntries(fd)` — every entry of an open directory, `.` and `..` left
/// out, each its `d_type` as the character `'0' + d_type`, its name and a NUL;
/// or `!` and the errno.
pub const GDIR_ENTRIES: u16 = 1036;
/// `os.mkdirPath(name, perm)` — `mkdir(2)`: 0, or the errno.
pub const GMKDIR_PATH: u16 = 1037;
/// `os.renamePath(old, new)` — `rename(2)`: 0, or the errno.
pub const GRENAME_PATH: u16 = 1038;
/// `os.symlinkPath(old, new)` — `symlink(2)`: 0, or the errno.
pub const GSYMLINK_PATH: u16 = 1039;
/// `os.chmodPath(name, mode)` — `chmod(2)`: 0, or the errno.
pub const GCHMOD_PATH: u16 = 1040;
/// `os.chdirPath(name)` — `chdir(2)`: 0, or the errno.
pub const GCHDIR_PATH: u16 = 1041;
/// `os.linkTarget(name)` — `readlink(2)`: `=` and the target, or `!` and the errno.
pub const GLINK_TARGET: u16 = 1042;
/// `os.workDir()` — `getcwd(3)`: `=` and the path, or `!` and the errno.
pub const GWORK_DIR: u16 = 1043;
/// `os.envValue(key)` — `=` and the variable's value, or `""` when it is unset.
pub const GENV_VALUE: u16 = 1044;
/// `os.envSet(key, value, set)` — set the variable, or unset it when `set` is
/// 0: 0, or `EINVAL` for a name no variable can have.
pub const GENV_SET: u16 = 1045;
/// `runtimeRand()` — 64 random bits, Go's `runtime.rand`.
pub const GRUNTIME_RAND: u16 = 1046;

/// `[rendered, operand]` → `rendered`, marked as text of a non-string-kind
/// operand when `operand` is not itself of string kind. `fmt.Print`/`Sprint`
/// put a space between two operands unless one is a string, and an operand
/// printed through `String()` / `Error()` has already become a string by the
/// time the spacing is decided.
pub const GPRINT_TEXT: u16 = 1014;
/// `[s, name0, v0, …]` → a display copy of struct `s` with the named fields
/// replaced — how `$stringify` hands `fmt` a struct whose exported fields print
/// through their `String()` / `Error()`.
pub const GSTRUCT_WITH: u16 = 938;
/// `[m]` → a slice of map `m`'s keys, in its pair order (empty for a nil map).
pub const GMAP_KEYS: u16 = 941;
/// `[m]` → a slice of map `m`'s values, in its pair order.
pub const GMAP_VALS: u16 = 942;
/// `[m, keys, vals]` → the display copy `fmt` prints for a map whose keys or
/// values print through `String()` / `Error()`: `keys` / `vals` are the
/// rendered [`GMAP_KEYS`] / [`GMAP_VALS`] — see `HostObj::MapShown`.
pub const GMAP_SHOWN: u16 = 943;
/// `[typeName, "m1,m2,…"]` — record a concrete type's method set. Emitted once
/// per method-bearing type in the program prologue, and only when the program
/// tests a value against an interface's method set.
pub const GREG_METHODS: u16 = 952;
/// `[name, base, targ…]` → record a [`crate::ast::Instance`]: what Go calls the
/// type the program names `name`.
pub const GREG_INSTANCE: u16 = 1047;
/// `[cell]` → `&x` for a variable `x` of a type parameter's type, which lives in
/// `cell`: the cell, unless it holds a struct, whose pointer is [`GPTR_TO`]'s.
pub const GPTR_TO_VAR: u16 = 1048;
/// `[message]` → end the program with Go's unrecoverable `fatal error: `.
pub const GFATAL: u16 = 1049;
/// `[value, "m1,m2,…"]` → `Bool`: whether the value's dynamic type implements
/// every named method — Go's interface satisfaction, which is what a type
/// assertion or type-switch case against an interface type tests.
pub const GIFACE_OK: u16 = 953;
/// `[value, "m1,m2,…", "<interface display>"]` → the value when its dynamic type
/// implements the method set, else a recoverable `interface conversion` panic
/// naming the first missing method (Go's message).
pub const GASSERT_IFACE: u16 = 954;

/// `[a, b]` → IEEE float `a / b`: `±Inf` for a nonzero numerator over zero and
/// `NaN` for `0.0 / 0.0`, as Go's float division does.
///
/// fusevm's native `Op::Div` yields `Undef` for a zero divisor (it has no
/// float-specific division), so `1.0 / z` printed `<nil>`. The compiler still
/// emits `Op::Div` — which the JIT and AOT keep in registers — whenever the
/// divisor is a provably-nonzero constant, and falls back here otherwise.
pub const GFDIV: u16 = 951;

/// `[value]` → the same number tagged `float32` (`HostObj::F32`) for `fmt`, or
/// a fresh slice of tagged elements when the operand is a `[]float32`. Emitted
/// only at `fmt` argument positions.
pub const GF32_BOX: u16 = 957;

/// `[lhs, rhs, op]` → one arithmetic operation performed at 32-bit width, `op`
/// being an [`f32_op`] code.
///
/// Rounding an `f64` result to `f32` afterwards is a *different* computation:
/// the double rounding can land a ulp away. `float32(16777217) * float32(0.2)`
/// is `3.3554432e+06` rounded once and `3.3554434e+06` rounded twice. So a
/// `float32` operation is done in `f32` throughout, which is why it costs a
/// builtin rather than a native op.
pub const GF32_ARITH: u16 = 958;

/// The [`GF32_ARITH`] operator codes, shared with the compiler.
pub mod f32_op {
    pub const ADD: i64 = 0;
    pub const SUB: i64 = 1;
    pub const MUL: i64 = 2;
    pub const DIV: i64 = 3;
}

/// `[value]` → the same number tagged `uint64` (`HostObj::U64`) for `fmt`, so it
/// renders as an unsigned 64-bit integer. Emitted only at `fmt` argument
/// positions, and — like [`GF32_BOX`] — element-wise through a slice or map.
///
/// `uint64` / `uint` / `uintptr` share `Value::Int`'s 64-bit two's-complement
/// representation, so `+ - * << & | ^ &^` need nothing: the bit pattern is
/// already Go's answer. Only the operations that *read* the sign differ, and
/// display is one of them — `uint64(0) - 1` holds `-1i64` and must print
/// `18446744073709551615`.
pub const GU64_BOX: u16 = 959;

/// `[lhs, rhs, op]` → one operation performed at unsigned 64-bit width, `op`
/// being a [`u64_op`] code: the operations whose result depends on the sign bit
/// (`/`, `%`, `>>`, the four ordered comparisons, and the conversion to
/// `float64`).
pub const GU64_ARITH: u16 = 960;

/// The [`GU64_ARITH`] operator codes, shared with the compiler.
pub mod u64_op {
    pub const DIV: i64 = 0;
    pub const MOD: i64 = 1;
    pub const SHR: i64 = 2;
    pub const LT: i64 = 3;
    pub const LE: i64 = 4;
    pub const GT: i64 = 5;
    pub const GE: i64 = 6;
    /// Unary: `float64(u)` — the unsigned value widened, not the signed one.
    pub const TOFLOAT: i64 = 7;
}

/// `["[]T" | "map[K]V"]` → the typed nil that is that type's zero value
/// (`HostObj::Nil`). Emitted wherever the compiler needs a slice's or map's
/// zero value, so `fmt` can print `[]` / `map[]` rather than `<nil>`.
pub const GNIL_OF: u16 = 956;

/// Register every go-rs builtin on a VM. This is the single install choke point
/// later waves (slices, maps, `strings`/`strconv`, structs) grow into.
pub fn install(vm: &mut VM) {
    vm.register_builtin(GPRINTLN, b_println);
    vm.register_builtin(GPRINTLN_N, b_println_n);
    vm.register_builtin(GPRINT_N, b_print_n);
    vm.register_builtin(GPRINTF_N, b_printf_n);
    vm.register_builtin(GPRINT, b_print);
    vm.register_builtin(GPRINTF, b_printf);
    vm.register_builtin(GEPRINTLN, b_eprintln);
    vm.register_builtin(GEPRINT, b_eprint);
    vm.register_builtin(GFFI_COMPILE, b_ffi_compile);
    vm.register_builtin(GFFI_CALL, b_ffi_call);
    vm.register_builtin(GMAKE, b_make);
    vm.register_builtin(GSLICE_LIT, b_slice_lit);
    vm.register_builtin(GMAP_LIT, b_map_lit);
    vm.register_builtin(GINDEX_GET, b_index_get);
    vm.register_builtin(GINDEX_SET, b_index_set);
    vm.register_builtin(GLEN, b_len);
    vm.register_builtin(GCAP, b_cap);
    vm.register_builtin(GAPPEND, b_append);
    vm.register_builtin(GDELETE, b_delete);
    vm.register_builtin(GSTRUCT_NEW, b_struct_new);
    vm.register_builtin(GFIELD_GET, b_field_get);
    vm.register_builtin(GFIELD_SET, b_field_set);
    vm.register_builtin(GSTRUCT_COPY, b_struct_copy);
    vm.register_builtin(GSTRUCT_BIND, b_struct_bind);
    vm.register_builtin(GWRITE_FD, b_write_fd);
    vm.register_builtin(GREAD_FD, b_read_fd);
    vm.register_builtin(GOPEN_FD, b_open_fd);
    vm.register_builtin(GCLOSE_FD, b_close_fd);
    vm.register_builtin(GFD_SIZE, b_fd_size);
    vm.register_builtin(GUNLINK_PATH, b_unlink_path);
    vm.register_builtin(GRMDIR_PATH, b_rmdir_path);
    vm.register_builtin(GSTAT_PATH, b_stat_path);
    vm.register_builtin(GSTAT_FD, b_stat_fd);
    vm.register_builtin(GSEEK_FD, b_seek_fd);
    vm.register_builtin(GDIR_ENTRIES, b_dir_entries);
    vm.register_builtin(GMKDIR_PATH, b_mkdir_path);
    vm.register_builtin(GRENAME_PATH, b_rename_path);
    vm.register_builtin(GSYMLINK_PATH, b_symlink_path);
    vm.register_builtin(GCHMOD_PATH, b_chmod_path);
    vm.register_builtin(GCHDIR_PATH, b_chdir_path);
    vm.register_builtin(GLINK_TARGET, b_link_target);
    vm.register_builtin(GWORK_DIR, b_work_dir);
    vm.register_builtin(GENV_VALUE, b_env_value);
    vm.register_builtin(GENV_SET, b_env_set);
    vm.register_builtin(GRUNTIME_RAND, b_runtime_rand);
    vm.register_builtin(GSTRERROR, b_strerror);
    vm.register_builtin(GSYS_CONST, b_sys_const);
    vm.register_builtin(GPTR_ELEM_KIND, b_ptr_elem_kind);
    vm.register_builtin(GPTR_ELEM_SET, b_ptr_elem_set);
    vm.register_builtin(GSLICE_OVERLAP, b_slice_overlap);
    vm.register_builtin(GARRAY_COPY, b_array_copy);
    vm.register_builtin(GLIT_EXTEND, b_lit_extend);
    vm.register_builtin(GARRAY_TAG, b_array_tag);
    vm.register_builtin(GELEM_TAG, b_elem_tag);
    vm.register_builtin(GNAMED_BOX, b_named_box);
    vm.register_builtin(GUNNAME, b_unname);
    vm.register_builtin(GTAG_IS, b_tag_is);
    vm.register_builtin(GSTRUCT_TARGS, b_struct_targs);
    vm.register_builtin(GRECV_TARG, b_recv_targ);
    vm.register_builtin(GSHOWN, b_shown);
    vm.register_builtin(GDEREF, b_deref);
    vm.register_builtin(GCHAN_HANDLE, b_chan_handle);
    vm.register_builtin(GCHAN_CLOSE_CHECK, b_chan_close_check);
    vm.register_builtin(GADDR_FIELD, b_addr_field);
    vm.register_builtin(GADDR_ELEM, b_addr_elem);
    vm.register_builtin(GNIL_RECV, b_nil_recv);
    vm.register_builtin(GTIME_NOW, b_time_now);
    vm.register_builtin(GTIME_MONO, b_time_mono);
    vm.register_builtin(GTIME_SLEEP, b_time_sleep);
    vm.register_builtin(GSET_TARGS, b_set_targs);
    vm.register_builtin(GTARG, b_targ);
    vm.register_builtin(GZERO_OF, b_zero_of);
    vm.register_builtin(GSLICE_TO_ARRAY, b_slice_to_array);
    vm.register_builtin(GNIL_BOX, b_nil_box);
    vm.register_builtin(GSHIFT_COUNT, b_shift_count);
    vm.register_builtin(GPRINT_TEXT, b_print_text);
    vm.register_builtin(GAPPEND_SIZE, b_append_size);
    vm.register_builtin(GCHAN_SEND_CHECK, b_chan_send_check);
    vm.register_builtin(GSPREAD, b_spread);
    vm.register_builtin(GIFACE_EQ, b_iface_eq);
    vm.register_builtin(GRANGE_KEYS, b_range_keys);
    vm.register_builtin(GTYPEOF, b_typeof);
    vm.register_builtin(GMIN, b_min);
    vm.register_builtin(GMAX, b_max);
    vm.register_builtin(GCLOSURE_NEW, b_closure_new);
    vm.register_builtin(GCLOSURE_GET, b_closure_get);
    vm.register_builtin(GCLOSURE_NAMEIDX, b_closure_nameidx);
    vm.register_builtin(GDEFER_ENTER, b_defer_enter);
    vm.register_builtin(GDEFER_PUSH, b_defer_push);
    vm.register_builtin(GDEFER_LEN, b_defer_len);
    vm.register_builtin(GDEFER_POP, b_defer_pop);
    vm.register_builtin(GDEFER_LEAVE, b_defer_leave);
    vm.register_builtin(GDEFER_PARK, b_defer_park);
    vm.register_builtin(GDEFER_UNPARK, b_defer_unpark);
    vm.register_builtin(GCHAN_VAL, b_chan_val);
    vm.register_builtin(GCHAN_OK, b_chan_ok);
    vm.register_builtin(GPANIC, b_panic);
    vm.register_builtin(GPANIC_ACTIVE, b_panic_active);
    vm.register_builtin(GRECOVER, b_recover);
    vm.register_builtin(GPANIC_FINISH, b_panic_finish);
    vm.register_builtin(GPANIC_FATAL, b_panic_fatal);
    vm.register_builtin(GPANIC_FATAL_VALUE, b_panic_fatal_value);
    vm.register_builtin(GPANIC_GOROUTINE_EXIT, b_panic_goroutine_exit);
    vm.register_builtin(GPANIC_CHAIN_TODO, b_panic_chain_todo);
    vm.register_builtin(GPANIC_CHAIN_NEXT, b_panic_chain_next);
    vm.register_builtin(GPANIC_CHAIN_RENDER, b_panic_chain_render);
    vm.register_builtin(GSTRUCT_WITH, b_struct_with);
    vm.register_builtin(GMAP_KEYS, b_map_keys);
    vm.register_builtin(GMAP_VALS, b_map_vals);
    vm.register_builtin(GMAP_SHOWN, b_map_shown);
    vm.register_builtin(GCELL_NEW, b_cell_new);
    vm.register_builtin(GCELL_GET, b_cell_get);
    vm.register_builtin(GCELL_SET, b_cell_set);
    vm.register_builtin(GSPRINTF, b_sprintf);
    vm.register_builtin(GSPRINT, b_sprint);
    vm.register_builtin(GSPRINTLN, b_sprintln);
    vm.register_builtin(GSLICE_SUB, b_slice_sub);
    vm.register_builtin(GSET_PANIC_MODE, b_set_panic_mode);
    vm.register_builtin(GIDIV, b_idiv);
    vm.register_builtin(GIMOD, b_imod);
    vm.register_builtin(GCONV, b_conv);
    vm.register_builtin(GTYPETAG, b_typetag);
    vm.register_builtin(GASSERT, b_assert);
    vm.register_builtin(GRANGE_VAL, b_range_val);
    vm.register_builtin(GCOPY, b_copy);
    vm.register_builtin(GMAP_GET2, b_map_get2);
    vm.register_builtin(GAPPEND_SPREAD, b_append_spread);
    vm.register_builtin(GDYNDIV, b_dyndiv);
    vm.register_builtin(GFDIV, b_fdiv);
    vm.register_builtin(GPTR_MARK, b_ptr_mark);
    vm.register_builtin(GPTR_TO, b_ptr_to);
    vm.register_builtin(GPTR_TO_VAR, b_ptr_to_var);
    vm.register_builtin(GFATAL, b_fatal);
    vm.register_builtin(GDEREF_SET, b_deref_set);
    vm.register_builtin(GNIL_OF, b_nil_of);
    vm.register_builtin(GF32_BOX, b_f32_box);
    vm.register_builtin(GF32_ARITH, b_f32_arith);
    vm.register_builtin(GU64_BOX, b_u64_box);
    vm.register_builtin(GU64_ARITH, b_u64_arith);
    vm.register_builtin(GREG_METHODS, b_reg_methods);
    vm.register_builtin(GREG_INSTANCE, b_reg_instance);
    vm.register_builtin(GIFACE_OK, b_iface_ok);
    vm.register_builtin(GASSERT_IFACE, b_assert_iface);
    vm.register_builtin(GCLEAR, b_clear);
    stdlib::install(vm);
}

/// `os.Args` as `go run` hands them over: the program's name, then the
/// arguments after the source file. Unset — a binary `go build` produced — the
/// process's own arguments are the program's.
static PROGRAM_ARGS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Record `os.Args` for the program about to run.
pub fn set_program_args(args: Vec<String>) {
    let _ = PROGRAM_ARGS.set(args);
}

thread_local! {
    /// `os.Args` for the program running on this thread, ahead of
    /// [`PROGRAM_ARGS`]: an embedded run sets it so the program never sees the
    /// host's arguments. Goroutines share the thread, so they see it too.
    static THREAD_PROGRAM_ARGS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// Record `os.Args` for the program about to run on this thread only.
pub(crate) fn set_thread_program_args(args: Vec<String>) {
    THREAD_PROGRAM_ARGS.with(|a| *a.borrow_mut() = Some(args));
}

/// `os.Args`: this thread's, else the process's recorded ones, else the
/// process's own arguments.
fn program_args() -> Vec<String> {
    THREAD_PROGRAM_ARGS
        .with(|a| a.borrow().clone())
        .or_else(|| PROGRAM_ARGS.get().cloned())
        .unwrap_or_else(|| std::env::args().collect())
}

thread_local! {
    /// The subroutine name-index of the stub a call through a nil func value
    /// lands in ([`set_nil_func`]).
    static NIL_FUNC: std::cell::Cell<i64> = const { std::cell::Cell::new(-1) };
}

/// Record the name-index of the nil-func stub the compiler emitted.
pub(crate) fn set_nil_func(idx: i64) {
    NIL_FUNC.with(|n| n.set(idx));
}

thread_local! {
    /// Every concrete type's method set, keyed by the tag [`type_tag_of`]
    /// produces. Populated by [`GREG_METHODS`] in the program prologue; the
    /// interface tests read it to decide satisfaction.
    static METHOD_SETS: RefCell<std::collections::HashMap<String, Vec<String>>> =
        RefCell::new(std::collections::HashMap::new());
}

/// The program's [`crate::ast::Instance`]s, by name and by what they are of.
#[derive(Default)]
struct Instances {
    by_name: HashMap<String, (String, std::rc::Rc<[String]>)>,
    by_args: HashMap<(String, std::rc::Rc<[String]>), String>,
}

thread_local! {
    static INSTANCES: RefCell<Instances> = RefCell::default();
}

/// Record that the program's type `name` is `base[targs]`; the compiler spells
/// types too, so it records them as well as the program it emits.
pub(crate) fn register_instance(name: String, base: String, targs: std::rc::Rc<[String]>) {
    INSTANCES.with(|t| {
        let mut t = t.borrow_mut();
        t.by_args
            .insert((base.clone(), targs.clone()), name.clone());
        t.by_name.insert(name, (base, targs));
    });
}

/// Forget the previous program's instances.
pub(crate) fn clear_instances() {
    INSTANCES.take();
}

/// The base and type arguments of the instance `name`.
pub(crate) fn instance_parts(name: &str) -> Option<(String, std::rc::Rc<[String]>)> {
    if !name.contains(crate::ast::INSTANCE_MARK) {
        return None;
    }
    INSTANCES.with(|t| t.borrow().by_name.get(name).cloned())
}

/// [`GREG_INSTANCE`].
fn b_reg_instance(vm: &mut VM, argc: u8) -> Value {
    let mut args = pop_args(vm, argc).into_iter().map(|a| go_str(&a));
    let (name, base) = (
        args.next().unwrap_or_default(),
        args.next().unwrap_or_default(),
    );
    register_instance(name, base, args.collect());
    Value::Undef
}

/// A diagnostic with every instance named as Go names it.
pub(crate) fn show_instances(msg: &str) -> String {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(start) = rest.find(word) {
        out.push_str(&rest[..start]);
        let len = rest[start..]
            .find(|c| !word(c))
            .unwrap_or(rest.len() - start);
        let name = &rest[start..start + len];
        match instance_parts(name) {
            Some((base, targs)) => out.push_str(&instance_text(&base, &targs, show_instances)),
            None => out.push_str(name),
        }
        rest = &rest[start + len..];
    }
    out + rest
}

/// `base[targ,…]`, or `base` alone without type arguments.
fn instance_text(base: &str, targs: &[String], spell: impl Fn(&str) -> String) -> String {
    if targs.is_empty() {
        return base.to_string();
    }
    let args: Vec<String> = targs.iter().map(|a| spell(a)).collect();
    format!("{base}[{}]", args.join(","))
}

/// `[typeName, "m1,m2,…"]` — record a concrete type's method set.
fn b_reg_methods(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let ty = args.first().map(go_str).unwrap_or_default();
    let methods: Vec<String> = args
        .get(1)
        .map(go_str)
        .unwrap_or_default()
        .split(',')
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .collect();
    METHOD_SETS.with(|m| m.borrow_mut().insert(ty, methods));
    Value::Undef
}

/// The first method of `want` that `v`'s dynamic type does not have, or `None`
/// when it implements them all. A nil value has no methods, so it satisfies only
/// the empty interface — as in Go, where a nil interface fails every assertion.
fn missing_method(v: &Value, want: &str) -> Option<String> {
    let tag = type_tag_of(v);
    METHOD_SETS.with(|m| {
        let m = m.borrow();
        let have = m.get(&tag);
        want.split(',')
            .filter(|w| !w.is_empty())
            .find(|w| !have.is_some_and(|h| h.iter().any(|x| x == w)))
            .map(str::to_string)
    })
}

/// `[value, "m1,m2,…"]` → whether the value's dynamic type implements them all.
fn b_iface_ok(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.first().cloned().unwrap_or(Value::Undef);
    let want = args.get(1).map(go_str).unwrap_or_default();
    Value::bool(missing_method(&v, &want).is_none())
}

/// `[value, "m1,m2,…", display]` → the value, or an `interface conversion` panic.
fn b_assert_iface(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.first().cloned().unwrap_or(Value::Undef);
    let want = args.get(1).map(go_str).unwrap_or_default();
    let display = args.get(2).map(go_str).unwrap_or_default();
    match missing_method(&v, &want) {
        None => v,
        Some(m) => {
            // Go's `TypeAssertionError` is not one of the `runtime error: `
            // messages — its text starts at `interface conversion`.
            let msg = if matches!(v, Value::Undef) {
                // A nil interface holds no dynamic type, so Go words it as the
                // absence of one rather than naming a missing method.
                format!("interface conversion: interface is nil, not {display}")
            } else {
                // `missing_method` answers with the `name/arity:results` key the
                // method table uses; Go's panic names only the method.
                let name = m.split('/').next().unwrap_or(&m);
                format!(
                    "interface conversion: {} is not {display}: missing method {name}",
                    go_type_name(&v)
                )
            };
            plain_panic(vm, msg);
            Value::Undef
        }
    }
}

/// `[value, "tag", "interface"]` → a single-result type assertion. Returns the
/// value when its runtime type matches; otherwise a recoverable panic naming the
/// interface type it was asserted out of. `tag` empty (an interface type like
/// `any`) always matches.
fn b_assert(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.first().cloned().unwrap_or(Value::Undef);
    let want = args.get(1).map(go_str).unwrap_or_default();
    let got = type_tag_of(&v);
    if want.is_empty() {
        v
    } else if tag_is(&got, &want) {
        // Asserted to its concrete type, a boxed value leaves its box.
        raw_value(&v)
    } else {
        // Not a `runtime error: ` message: Go's `TypeAssertionError` text starts
        // at `interface conversion`.
        let from = args.get(2).map(go_str).unwrap_or_default();
        let got = match v {
            Value::Undef => "nil".to_string(),
            _ => go_type_name(&v),
        };
        let want = go_type_spelling(&want);
        plain_panic(
            vm,
            format!("interface conversion: {from} is {got}, not {want}"),
        );
        Value::Undef
    }
}

/// The runtime type tag of a value (shared by [`b_typetag`] and [`b_assert`]).
fn type_tag_of(v: &Value) -> String {
    match v {
        Value::Int(_) => "int".to_string(),
        Value::Float(_) => "float64".to_string(),
        Value::Str(_) => "string".to_string(),
        Value::Bool(_) => "bool".to_string(),
        Value::Obj(id) => HEAP.with(|h| match h.borrow().get(follow(*id) as usize) {
            // A pointer to a struct (`&T{…}`, `new(T)`, `&x`) is a different
            // dynamic type from the struct value, with its own method set.
            Some(HostObj::Struct { type_name, .. }) if ptr_identity(v).is_some() => {
                format!("*{type_name}")
            }
            Some(HostObj::Struct { type_name, .. }) => type_name.clone(),
            Some(HostObj::Slice { .. }) | Some(HostObj::SliceView { .. }) => "[]".to_string(),
            Some(HostObj::Map(_)) => "map".to_string(),
            // A typed nil keeps its type's tag, so a type switch on a nil slice
            // still picks the `[]T` case rather than the nil default.
            Some(HostObj::Nil { kind, .. }) => match kind {
                NilKind::Slice => "[]".to_string(),
                NilKind::Map => "map".to_string(),
            },
            Some(HostObj::Closure { .. }) => "func".to_string(),
            // A defined type in an interface is tagged by its own name, which
            // is what a type switch or assertion naming it compares against.
            Some(HostObj::Named { ty, .. }) => ty.clone(),
            _ => "nil".to_string(),
        }),
        _ => "nil".to_string(),
    }
}

/// Whether a runtime tag names the written type `want` ([`GTAG_IS`]).
fn tag_is(tag: &str, want: &str) -> bool {
    tag == want
        // In an erased body `*Node[T]` is written `*Node`, whatever `T` is.
        || (!want.contains(crate::ast::INSTANCE_MARK) && crate::ast::instance_base(tag) == want)
        || match tag {
            "[]" => want.starts_with('['),
            "map" => want.starts_with("map["),
            "func" => want.starts_with("func("),
            _ => false,
        }
}

/// [`GTAG_IS`].
fn b_tag_is(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let text = |i: usize| args.get(i).map(go_str).unwrap_or_default();
    Value::bool(tag_is(&text(0), &text(1)))
}

/// `[value]` → the runtime type name used by type switches and assertions.
fn b_typetag(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    Value::str(type_tag_of(args.first().unwrap_or(&Value::Undef)))
}

/// `[value, "type"]` → a Go type conversion `T(value)`. Integer types truncate
/// and wrap to their width; float types widen/narrow; `string(n)` is the UTF-8
/// encoding of code point `n`, and `string([]byte/[]rune)` joins the elements.
fn b_conv(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.first().cloned().unwrap_or(Value::Undef);
    let ty = underlying_ty(&args.get(1).map(go_str).unwrap_or_default());
    match ty.as_str() {
        "int" | "int64" | "uint" | "uint64" | "uintptr" => Value::Int(to_int_wide(&v)),
        "int8" => Value::Int(to_int_wide(&v) as i8 as i64),
        "int16" => Value::Int(to_int_wide(&v) as i16 as i64),
        "int32" | "rune" => Value::Int(to_int_wide(&v) as i32 as i64),
        "uint8" | "byte" => Value::Int(to_int_wide(&v) as u8 as i64),
        "uint16" => Value::Int(to_int_wide(&v) as u16 as i64),
        "uint32" => Value::Int(to_int_wide(&v) as u32 as i64),
        "float32" => Value::Float(v.to_float() as f32 as f64),
        "float64" => Value::Float(v.to_float()),
        "bool" => Value::bool(v.is_truthy()),
        "string" => conv_string(&v),
        // `[]byte(s)` — the string's UTF-8 bytes as a slice of ints.
        "[]byte" => match &v {
            Value::Str(s) => {
                let elems = s.bytes().map(|b| Value::Int(b as i64)).collect();
                Value::Obj(heap_alloc(HostObj::slice(elems)))
            }
            _ => v,
        },
        // `[]rune(s)` — the string's Unicode code points as a slice of ints.
        "[]rune" => match &v {
            Value::Str(s) => {
                let elems = s.chars().map(|c| Value::Int(c as i64)).collect();
                Value::Obj(heap_alloc(HostObj::slice(elems)))
            }
            _ => v,
        },
        // An unknown/named type conversion is the identity (dynamic value model).
        _ => v,
    }
}

/// The integer value of `v` for a conversion (a float truncates toward zero).
fn to_int_wide(v: &Value) -> i64 {
    match v {
        Value::Float(f) => *f as i64,
        other => other.to_int(),
    }
}

/// `string(v)`: a code point becomes its UTF-8 char; a `[]byte`/`[]rune` slice
/// joins its elements; a string is unchanged.
fn conv_string(v: &Value) -> Value {
    match v {
        Value::Str(_) => v.clone(),
        Value::Int(n) => {
            let s = char::from_u32(*n as u32)
                .map(|c| c.to_string())
                .unwrap_or_else(|| "\u{FFFD}".to_string());
            Value::str(s)
        }
        Value::Obj(id) => {
            if let Some((_, _, len)) = slice_backing(*id) {
                let elems: Vec<i64> = (0..len)
                    .filter_map(|i| slice_get(*id, i))
                    .map(|e| e.to_int())
                    .collect();
                // go-rs erases the slice element type, so `string(slice)` must
                // disambiguate `[]byte` (UTF-8 bytes to decode) from `[]rune`
                // (code points to join). If every element is a byte and they form
                // a valid multibyte UTF-8 sequence, decode as bytes; otherwise
                // join as code points. This makes `string([]byte(s)) == s` for a
                // real string while a lone code point ≥ 128 (not valid standalone
                // UTF-8) still joins as a rune.
                let all_bytes = elems.iter().all(|&e| (0..=255).contains(&e));
                let has_high = elems.iter().any(|&e| e >= 128);
                if all_bytes && has_high {
                    let bytes: Vec<u8> = elems.iter().map(|&e| e as u8).collect();
                    if let Ok(s) = std::str::from_utf8(&bytes) {
                        return Value::str(s.to_string());
                    }
                }
                let s: String = elems
                    .iter()
                    .filter_map(|&e| char::from_u32(e as u32))
                    .collect();
                Value::str(s)
            } else {
                v.clone()
            }
        }
        // An untyped `nil` passed for a `[]byte` / `[]rune` parameter arrives
        // as `Undef` rather than a typed nil slice, and `string` of a nil slice
        // is `""`. `string(nil)` itself does not compile, so a nil slice is the
        // only `Undef` a conversion to string can see.
        Value::Undef => Value::str(""),
        _ => Value::str(go_str(v)),
    }
}

/// `[a, b]` → `a / b` (integer), panicking on divide-by-zero like Go.
fn b_idiv(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let a = args.first().map(Value::to_int).unwrap_or(0);
    let b = args.get(1).map(Value::to_int).unwrap_or(0);
    if b == 0 {
        runtime_panic(vm, "integer divide by zero");
        return Value::Int(0);
    }
    Value::Int(a.wrapping_div(b))
}

/// `[a, b]` → `a / b`, picking Go's integer or float division from the operand
/// representations. Both integers ⇒ truncating integer division (panicking on a
/// zero divisor); anything else ⇒ float division, where `x / 0.0` is ±Inf.
fn b_dyndiv(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let a = args.first().cloned().unwrap_or(Value::Undef);
    let b = args.get(1).cloned().unwrap_or(Value::Undef);
    match (&a, &b) {
        (Value::Int(x), Value::Int(y)) => {
            if *y == 0 {
                runtime_panic(vm, "integer divide by zero");
                return Value::Int(0);
            }
            Value::Int(x.wrapping_div(*y))
        }
        _ => Value::Float(a.to_float() / b.to_float()),
    }
}

/// `[a, b]` → IEEE float `a / b` (`±Inf` / `NaN` on a zero divisor).
fn b_fdiv(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let a = args.first().map(Value::to_float).unwrap_or(0.0);
    let b = args.get(1).map(Value::to_float).unwrap_or(0.0);
    Value::Float(a / b)
}

/// `[a, b]` → `a % b` (integer), panicking on divide-by-zero like Go.
fn b_imod(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let a = args.first().map(Value::to_int).unwrap_or(0);
    let b = args.get(1).map(Value::to_int).unwrap_or(0);
    if b == 0 {
        runtime_panic(vm, "integer divide by zero");
        return Value::Int(0);
    }
    Value::Int(a.wrapping_rem(b))
}

/// `s[low:high:max]` on a slice, or `s[low:high]` on a slice or string: stack
/// `[recv, low, high, max]`. Returns a view sharing the parent's backing array
/// (or a substring). A bound of `-1` means "omitted": `0` / `len` / `cap`.
fn b_slice_sub(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let recv = args.first().cloned().unwrap_or(Value::Undef);
    // An omitted bound is `undef`; a written one is checked as written.
    let bound = |i: usize| match args.get(i) {
        None | Some(Value::Undef) => None,
        Some(v) => Some(v.to_int()),
    };
    let (lo, hi, max) = (bound(1), bound(2), bound(3));
    match recv {
        // A sub-slice shares the parent's backing array (so element writes are
        // visible both ways), matching Go — collapse a view-of-a-view to the
        // original backing.
        Value::Obj(id) => {
            let Some((backing, base, len)) = slice_backing(id) else {
                return Value::Undef;
            };
            // Go bounds a re-slice by capacity, not length: `s[:cap(s)]` is
            // legal and exposes the backing array's spare room, so an element an
            // append wrote past `len` is reachable through `s[0:len+1]`. An
            // array's capacity is its length, and Go says "length" for it.
            let cap = slice_cap(id).unwrap_or(len) as i64;
            let is_array = HEAP.with(|h| {
                matches!(
                    h.borrow().get(id as usize),
                    Some(HostObj::Slice {
                        arr_ty: Some(_),
                        ..
                    })
                )
            });
            let Some((lo, hi, mx)) = slice_bounds(vm, len as i64, cap, !is_array, lo, hi, max)
            else {
                return Value::Undef;
            };
            Value::Obj(heap_alloc(HostObj::SliceView {
                backing,
                offset: base + lo,
                len: hi - lo,
                cap: mx - lo,
            }))
        }
        Value::Str(s) => {
            // Byte-indexed substring, matching Go's string slicing.
            let bytes = s.as_bytes();
            let len = bytes.len() as i64;
            let Some((lo, hi, _)) = slice_bounds(vm, len, len, false, lo, hi, max) else {
                return Value::Undef;
            };
            Value::str(String::from_utf8_lossy(&bytes[lo..hi]).into_owned())
        }
        _ => Value::Undef,
    }
}

/// Go's bounds checks for `x[lo:hi]` / `x[lo:hi:max]`, in the order and with
/// the messages the compiler's `ssagen` emits them (checked high to low, so
/// each is compared against a value already known to be in range). Returns
/// `(lo, hi, max)` resolved against `len` / `cap`, or raises the runtime panic
/// and returns `None`. `is_slice` picks "with capacity" over "with length".
fn slice_bounds(
    vm: &mut VM,
    len: i64,
    cap: i64,
    is_slice: bool,
    lo: Option<i64>,
    hi: Option<i64>,
    max: Option<i64>,
) -> Option<(usize, usize, usize)> {
    // `x` must lie in `0..=y`; otherwise the `runtime.boundsError` of `kind`.
    let check = |vm: &mut VM, x: i64, y: i64, kind: BoundsKind| -> bool {
        if (0..=y).contains(&x) {
            return true;
        }
        runtime_panic(vm, bounds_error(kind, x, y, is_slice));
        false
    };
    let i = lo.unwrap_or(0);
    if let Some(k) = max {
        let j = hi.unwrap_or(len);
        if !(check(vm, k, cap, BoundsKind::Slice3A)
            && check(vm, j, k, BoundsKind::Slice3B)
            && check(vm, i, j, BoundsKind::Slice3C))
        {
            return None;
        }
        return Some((i as usize, j as usize, k as usize));
    }
    let j = hi.unwrap_or(len);
    if !(check(vm, j, cap, BoundsKind::SliceA) && check(vm, i, j, BoundsKind::SliceB)) {
        return None;
    }
    Some((i as usize, j as usize, cap as usize))
}

/// The `runtime.boundsError` kinds a slice expression raises.
#[derive(Clone, Copy)]
enum BoundsKind {
    SliceA,
    SliceB,
    Slice3A,
    Slice3B,
    Slice3C,
}

/// The text of a `runtime.boundsError` (runtime/error.go): the
/// `boundsErrorFmt` form, or the shorter `boundsNegErrorFmt` one, which drops
/// `y`, when `x` is negative.
fn bounds_error(kind: BoundsKind, x: i64, y: i64, is_slice: bool) -> String {
    let a = if is_slice { "capacity" } else { "length" };
    if x < 0 {
        return match kind {
            BoundsKind::SliceA => format!("slice bounds out of range [:{x}]"),
            BoundsKind::SliceB => format!("slice bounds out of range [{x}:]"),
            BoundsKind::Slice3A => format!("slice bounds out of range [::{x}]"),
            BoundsKind::Slice3B => format!("slice bounds out of range [:{x}:]"),
            BoundsKind::Slice3C => format!("slice bounds out of range [{x}::]"),
        };
    }
    match kind {
        BoundsKind::SliceA => format!("slice bounds out of range [:{x}] with {a} {y}"),
        BoundsKind::SliceB => format!("slice bounds out of range [{x}:{y}]"),
        BoundsKind::Slice3A => format!("slice bounds out of range [::{x}] with {a} {y}"),
        BoundsKind::Slice3B => format!("slice bounds out of range [:{x}:{y}]"),
        BoundsKind::Slice3C => format!("slice bounds out of range [{x}:{y}:]"),
    }
}

/// The text of an index `runtime.boundsError`: `boundsIndex`, or its negative
/// form, which omits the length.
fn index_error(i: i64, len: usize) -> String {
    if i < 0 {
        format!("index out of range [{i}]")
    } else {
        format!("index out of range [{i}] with length {len}")
    }
}

/// `fmt.Sprintf(format, …)` — the formatted string (no output).
fn b_sprintf(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    Value::str(sprintf(&args))
}

/// `fmt.Sprint(…)` — operands concatenated with Go's between-non-strings spacing.
fn b_sprint(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    Value::str(go_print_spacing(&args))
}

/// `fmt.Sprintln(…)` — operands space-separated with a trailing newline.
fn b_sprintln(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let text: Vec<String> = args.iter().map(go_str).collect();
    Value::str(format!("{}\n", text.join(" ")))
}

/// `[value]` → a fresh heap cell boxing `value` (a by-reference-captured var).
fn b_cell_new(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.into_iter().next().unwrap_or(Value::Undef);
    Value::Obj(heap_alloc(HostObj::Cell(v)))
}

/// `[cell]` → the boxed value.
fn b_cell_get(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    match args.first() {
        Some(Value::Obj(id)) => HEAP.with(|h| match h.borrow().get(*id as usize) {
            Some(HostObj::Cell(v)) => v.clone(),
            _ => Value::Undef,
        }),
        _ => Value::Undef,
    }
}

/// `[value, cell]` → store `value` into the shared cell (writes reach closures).
fn b_cell_set(vm: &mut VM, argc: u8) -> Value {
    let mut args = pop_args(vm, argc);
    // Stack order is [value, cell]; `cell` is the top (last) argument.
    let cell = args.pop().unwrap_or(Value::Undef);
    let value = args.pop().unwrap_or(Value::Undef);
    if let Value::Obj(id) = cell {
        HEAP.with(|h| {
            if let Some(HostObj::Cell(slot)) = h.borrow_mut().get_mut(id as usize) {
                *slot = value;
            }
        });
    }
    Value::Undef
}

/// `(*runtime.PanicNilError).Error()` (runtime/panic.go).
const PANIC_NIL_MSG: &str = "runtime error: panic called with nil argument";

/// `[value]` → begin a panic: store the value; unwinding is driven by the
/// compiler (jump to the defer drain, propagate past calls while active).
fn b_panic(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let mut v = args.into_iter().next().unwrap_or(Value::Undef);
    // `panic(nil)` panics with a `*runtime.PanicNilError` (Go 1.21), whose
    // `Error()` carries the `runtime error: ` prefix.
    if matches!(v, Value::Undef) {
        v = runtime_error_value(PANIC_NIL_MSG).unwrap_or_else(|| Value::str(PANIC_NIL_MSG));
    }
    PANIC.with(|p| *p.borrow_mut() = Some(v));
    Value::Undef
}

/// → whether a panic is propagating (an unwind check after each call).
fn b_panic_active(_vm: &mut VM, _argc: u8) -> Value {
    Value::bool(PANIC.with(|p| p.borrow().is_some()))
}

/// Go's `recover()`: return the propagating panic value and stop the panic, or
/// nil when nothing is panicking.
fn b_recover(vm: &mut VM, _argc: u8) -> Value {
    // Go: `recover()` is only effective when the function calling it was itself
    // invoked directly as a deferred call of a panicking frame. The drain loop
    // parks the panic at the draining frame's depth, so the deferred function's
    // own body runs exactly [`DEFERRED_BODY_DEPTH`] frames deeper; anything it
    // calls in turn is deeper still and gets nil.
    PARKED.with(|p| {
        let mut parked = p.borrow_mut();
        let Some(top) = parked.last_mut() else {
            return Value::Undef;
        };
        if top.recovered || vm.frames.len() != top.depth + DEFERRED_BODY_DEPTH {
            return Value::Undef;
        }
        match top.val.take() {
            Some(v) => {
                top.recovered = true;
                v
            }
            None => Value::Undef,
        }
    })
}

/// [`GDEFER_PARK`] — take the in-flight panic out of circulation for one
/// deferred call, remembering the depth its `recover()` must be called from.
fn b_defer_park(vm: &mut VM, _argc: u8) -> Value {
    let val = PANIC.with(|p| p.borrow_mut().take());
    PARKED.with(|p| {
        p.borrow_mut().push(Park {
            orig: val.clone(),
            val,
            depth: vm.frames.len(),
            recovered: false,
        })
    });
    Value::Undef
}

/// The value a receive on a **closed and drained** channel yields, installed on
/// the scheduler with `Scheduler::with_recv_zero`.
///
/// `Scheduler::recv` returns this — and only this — for the one case Go reports
/// as `ok == false`, so it is the exact signal `v, ok := <-ch` and
/// `for v := range ch` need, decided atomically inside the scheduler rather than
/// by a racy "is it closed *and* empty?" check afterwards. It is a fresh heap
/// handle, and `Value::Obj` is identity-comparable, so no Go value can collide
/// with it — unlike the default `Value::Int(0)`, which a channel carrying a real
/// `0` produces all the time.
pub fn chan_closed_sentinel() -> Value {
    CHAN_CLOSED.with(|c| {
        c.borrow_mut()
            .get_or_insert_with(|| Value::Obj(heap_alloc(HostObj::ChanClosed)))
            .clone()
    })
}

/// Whether `v` is the drained-closed-channel sentinel.
fn is_chan_closed(v: &Value) -> bool {
    let Value::Obj(id) = v else { return false };
    HEAP.with(|h| matches!(h.borrow().get(*id as usize), Some(HostObj::ChanClosed)))
}

/// [`GCHAN_VAL`] — a receive's value: the element type's zero when the channel
/// was closed and drained, else what the channel delivered.
fn b_chan_val(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.first().cloned().unwrap_or(Value::Undef);
    if is_chan_closed(&v) {
        return args.get(1).cloned().unwrap_or(Value::Undef);
    }
    v
}

/// [`GCHAN_OK`] — a receive's `ok`.
fn b_chan_ok(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    Value::bool(!args.first().map(is_chan_closed).unwrap_or(false))
}

/// [`GDEFER_UNPARK`] — the deferred call has returned. Resume the panic it was
/// running under unless that call recovered it, or unless the call raised a
/// panic of its own, which Go lets supersede the one it was deferred for.
fn b_defer_unpark(_vm: &mut VM, _argc: u8) -> Value {
    let Some(park) = PARKED.with(|p| p.borrow_mut().pop()) else {
        return Value::Undef;
    };
    let superseded = PANIC.with(|p| p.borrow().is_some());
    if superseded {
        // Go keeps the panic this call was deferred for on the `_panic.link`
        // chain beneath the new one, and prints it above the new one if that
        // turns fatal — marked `[recovered]` if this call had recovered it.
        if let Some(val) = park.orig {
            PANIC_CHAIN.with(|c| {
                c.borrow_mut().push(Superseded {
                    val,
                    recovered: park.recovered,
                    depth: park.depth,
                    rendered: None,
                })
            });
        }
    } else if let Some(v) = park.val {
        PANIC.with(|p| *p.borrow_mut() = Some(v));
    } else if park.recovered {
        // The recovery completed: execution resumes in the frame draining at
        // `park.depth`, so every superseded panic raised at or below it is
        // gone, as Go's `recovery` drops the aborted panics it unwinds past.
        PANIC_CHAIN.with(|c| c.borrow_mut().retain(|s| s.depth < park.depth));
    }
    Value::Undef
}

/// [`GPANIC_CHAIN_TODO`].
fn b_panic_chain_todo(_vm: &mut VM, _argc: u8) -> Value {
    Value::bool(PANIC_CHAIN.with(|c| c.borrow().iter().any(|s| s.rendered.is_none())))
}

/// [`GPANIC_CHAIN_NEXT`].
fn b_panic_chain_next(_vm: &mut VM, _argc: u8) -> Value {
    PANIC_CHAIN.with(|c| {
        c.borrow()
            .iter()
            .find(|s| s.rendered.is_none())
            .map_or(Value::Undef, |s| s.val.clone())
    })
}

/// [`GPANIC_CHAIN_RENDER`].
fn b_panic_chain_render(vm: &mut VM, argc: u8) -> Value {
    let rendered = pop_args(vm, argc)
        .into_iter()
        .next()
        .unwrap_or(Value::Undef);
    PANIC_CHAIN.with(|c| {
        if let Some(s) = c.borrow_mut().iter_mut().find(|s| s.rendered.is_none()) {
            s.rendered = Some(rendered);
        }
    });
    Value::Undef
}

/// The text `printpanicval` prints for a panic value: a run-time fault's
/// message, else its `$stringify` rendering when there is one
/// (`preprintpanics` turns an `error` or `Stringer` into its string).
///
/// A string is written by `printindented`, which follows every newline with
/// a tab. A value of a defined type over a basic kind is written by
/// `printanycustomtype` as `main.T(v)`, or `main.T("s")` for a string kind
/// (runtime/error.go).
fn panic_text(v: &Value, rendered: Option<&Value>) -> String {
    if let Some(msg) = runtime_error_message(v) {
        return print_indented(&msg);
    }
    let shown = rendered.unwrap_or(v);
    let custom = match shown {
        Value::Obj(id) => HEAP.with(|h| match h.borrow().get(*id as usize) {
            Some(HostObj::Named { ty, inner }) if ty != PRINT_TEXT_TY => {
                Some((go_type_spelling(ty), inner.clone()))
            }
            _ => None,
        }),
        _ => None,
    };
    match custom {
        // A basic type's own name (`uint8`) has no package; a defined type's
        // always does.
        Some((ty, Value::Str(s))) if ty.contains('.') => {
            format!("{ty}(\"{}\")", print_indented(&s))
        }
        Some((ty, inner @ (Value::Int(_) | Value::Float(_) | Value::Bool(_))))
            if ty.contains('.') =>
        {
            format!("{ty}({})", go_str(&inner))
        }
        _ => match shown {
            Value::Str(s) => print_indented(s),
            other => go_str(other),
        },
    }
}

/// Go's `printindented`: every newline in `s` is followed by a tab, so a
/// multi-line panic value stays inside its `panic: ` block.
fn print_indented(s: &str) -> String {
    s.replace('\n', "\n\t")
}

/// Go's `printpanics` over the superseded chain plus the fatal panic `last`,
/// oldest first, every line after the first indented by a tab. A panic whose
/// successor carries the identical value (`panic(recover())`) is marked
/// `repanicked`, and that successor is not printed again (`preprintpanics`).
/// Returns the lines rather than printing them.
fn panic_lines(last: &Value, last_rendered: Option<&Value>) -> String {
    let chain = PANIC_CHAIN.with(|c| std::mem::take(&mut *c.borrow_mut()));
    let mut out = String::new();
    let mut prev_repanicked = false;
    for (i, s) in chain.iter().enumerate() {
        let next = chain.get(i + 1).map_or(last, |n| &n.val);
        let repanicked = next == &s.val;
        if !prev_repanicked {
            if i > 0 {
                out.push('\t');
            }
            out.push_str("panic: ");
            out.push_str(&panic_text(&s.val, s.rendered.as_ref()));
            match (s.recovered, repanicked) {
                (true, true) => out.push_str(" [recovered, repanicked]"),
                (true, false) => out.push_str(" [recovered]"),
                _ => {}
            }
            out.push('\n');
        }
        prev_repanicked = repanicked;
    }
    if !prev_repanicked {
        if !chain.is_empty() {
            out.push('\t');
        }
        out.push_str("panic: ");
        out.push_str(&panic_text(last, last_rendered));
        out.push('\n');
    }
    out
}

/// At program end, a still-propagating panic is fatal: print it like Go's first
/// line (`panic: <value>`) on stderr and exit with status 2. (The goroutine
/// stack trace Go prints below that line is not reproduced.)
///
/// With one argument it is the value [`GPANIC_FATAL`] moved aside, already
/// rendered by `$stringify` — Go's `printpanicval` prints an `error` through
/// `Error()` and a `Stringer` through `String()` (`runtime.preprintpanics`).
fn b_panic_finish(vm: &mut VM, argc: u8) -> Value {
    let rendered = pop_args(vm, argc).into_iter().next();
    let live = match rendered {
        Some(_) => FATAL.with(|f| f.borrow_mut().take()),
        None => PANIC.with(|p| p.borrow_mut().take()),
    };
    if let Some(v) = live {
        // A run-time fault's error prints its message, as Go prints `Error()`.
        let lines = panic_lines(&v, rendered.as_ref());
        crate::stdio::exit(vm, 2, lines);
    }
    Value::Undef
}

/// [`GPANIC_FATAL`].
fn b_panic_fatal(vm: &mut VM, argc: u8) -> Value {
    let in_goroutine = pop_args(vm, argc).first().is_some_and(|v| v.is_truthy());
    let ops = vm.chunk.ops.len();
    if in_goroutine && !vm.frames.last().is_some_and(|f| f.return_ip == ops) {
        return Value::bool(false);
    }
    let Some(v) = PANIC.with(|p| p.borrow_mut().take()) else {
        return Value::bool(false);
    };
    FATAL.with(|f| *f.borrow_mut() = Some(v));
    Value::bool(true)
}

/// [`GPANIC_FATAL_VALUE`].
fn b_panic_fatal_value(_vm: &mut VM, _argc: u8) -> Value {
    FATAL.with(|f| f.borrow().clone()).unwrap_or(Value::Undef)
}

/// [`GPANIC_GOROUTINE_EXIT`]. The scheduler positions a goroutine on a frame
/// whose return address is one past the program's last op — returning from it
/// ends the goroutine's run — so that address is what marks the entry frame.
fn b_panic_goroutine_exit(vm: &mut VM, argc: u8) -> Value {
    let ops = vm.chunk.ops.len();
    if vm.frames.last().is_some_and(|f| f.return_ip == ops) {
        return b_panic_finish(vm, argc);
    }
    Value::Undef
}

/// Open a fresh defer frame at the start of a function that has `defer`s and
/// return its handle, which the function keeps in a local for the calls below.
fn b_defer_enter(_vm: &mut VM, _argc: u8) -> Value {
    let reused = DEFER_FREE.with(|f| f.borrow_mut().pop());
    let handle = DEFERS.with(|d| {
        let mut d = d.borrow_mut();
        match reused {
            Some(i) => i,
            None => {
                d.push(Vec::new());
                d.len() - 1
            }
        }
    });
    Value::Int(handle as i64)
}

/// The defer-frame handle a call passed as its last argument.
fn defer_handle(args: &[Value]) -> usize {
    args.last().map_or(0, Value::to_int) as usize
}

/// `[closure, frame]` → record a deferred closure in `frame` (LIFO order).
fn b_defer_push(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let frame = defer_handle(&args);
    if let Some(c) = args.into_iter().next() {
        DEFERS.with(|d| {
            if let Some(f) = d.borrow_mut().get_mut(frame) {
                f.push(c);
            }
        });
    }
    Value::Undef
}

/// `[frame]` → the number of deferred closures still to run in `frame`.
fn b_defer_len(vm: &mut VM, argc: u8) -> Value {
    let frame = defer_handle(&pop_args(vm, argc));
    Value::Int(DEFERS.with(|d| d.borrow().get(frame).map_or(0, Vec::len)) as i64)
}

/// `[frame]` → pop the most-recently-deferred closure of `frame` (LIFO).
fn b_defer_pop(vm: &mut VM, argc: u8) -> Value {
    let frame = defer_handle(&pop_args(vm, argc));
    DEFERS.with(|d| {
        d.borrow_mut()
            .get_mut(frame)
            .and_then(Vec::pop)
            .unwrap_or(Value::Undef)
    })
}

/// `[frame]` → release the drained defer frame on function exit.
fn b_defer_leave(vm: &mut VM, argc: u8) -> Value {
    let frame = defer_handle(&pop_args(vm, argc));
    DEFERS.with(|d| {
        if let Some(f) = d.borrow_mut().get_mut(frame) {
            f.clear();
        }
    });
    DEFER_FREE.with(|f| f.borrow_mut().push(frame));
    Value::Undef
}

/// `[closure]` → the closure's target subroutine name-index (drives dynamic
/// dispatch of a function value via `Op::CallDynamic`).
fn b_closure_nameidx(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    // Calling a nil func value is a nil dereference. The call still happens —
    // into a stub that returns at once — and the caller's unwind check finds
    // the panic.
    if matches!(args.first(), Some(Value::Undef) | None) {
        runtime_panic(vm, "invalid memory address or nil pointer dereference");
        return Value::Int(NIL_FUNC.with(|n| n.get()));
    }
    match args.first() {
        Some(Value::Obj(id)) => HEAP.with(|h| {
            let h = h.borrow();
            match h.get(*id as usize) {
                Some(HostObj::Closure { name_idx, .. }) => Value::Int(*name_idx),
                _ => Value::Int(-1),
            }
        }),
        _ => Value::Int(-1),
    }
}

/// `[cap0, …, capN, name_idx]` → a closure value carrying its target subroutine
/// name-index and captured values (by value — Go captures by reference, a
/// documented gap).
fn b_closure_new(vm: &mut VM, argc: u8) -> Value {
    let mut args = pop_args(vm, argc);
    let name_idx = args.pop().map(|v| v.to_int()).unwrap_or(-1);
    Value::Obj(heap_alloc(HostObj::Closure {
        name_idx,
        captures: args,
    }))
}

/// `[closure, idx]` → the closure's captured value at `idx`.
fn b_closure_get(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let idx = args.get(1).map(|v| v.to_int()).unwrap_or(0);
    match args.first() {
        Some(Value::Obj(id)) => HEAP.with(|h| {
            let h = h.borrow();
            match h.get(*id as usize) {
                Some(HostObj::Closure { captures, .. }) => usize::try_from(idx)
                    .ok()
                    .and_then(|i| captures.get(i))
                    .cloned()
                    .unwrap_or(Value::Undef),
                _ => Value::Undef,
            }
        }),
        _ => Value::Undef,
    }
}

/// `min(a, b, …)` — the smallest argument, preserving int vs float, compared
/// numerically (or lexicographically when all arguments are strings).
fn b_min(vm: &mut VM, argc: u8) -> Value {
    fold_extreme(vm, argc, true)
}

/// `max(a, b, …)` — the largest argument (see [`b_min`]).
fn b_max(vm: &mut VM, argc: u8) -> Value {
    fold_extreme(vm, argc, false)
}

fn fold_extreme(vm: &mut VM, argc: u8, want_min: bool) -> Value {
    let args = pop_args(vm, argc);
    let all_str = args.iter().all(|v| matches!(v, Value::Str(_)));
    args.into_iter()
        .reduce(|a, b| {
            let pick_b = if all_str {
                let (x, y) = (go_str(&a), go_str(&b));
                if want_min {
                    y < x
                } else {
                    y > x
                }
            } else {
                let (x, y) = (a.to_float(), b.to_float());
                if x.is_nan() {
                    false // a NaN operand makes the result NaN
                } else if y.is_nan() {
                    true
                } else if x == 0.0 && y == 0.0 {
                    // -0 is the smaller zero
                    x.is_sign_negative() != want_min && x.is_sign_negative() != y.is_sign_negative()
                } else if want_min {
                    y < x
                } else {
                    y > x
                }
            };
            if pick_b {
                b
            } else {
                a
            }
        })
        .unwrap_or(Value::Undef)
}

/// The runtime type name of a struct value, or `""` for a non-struct. Used by
/// the compiler's interface method dispatch (a runtime type-switch).
fn b_typeof(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    match args.first() {
        Some(Value::Obj(id)) => HEAP.with(|h| {
            let h = h.borrow();
            // Through a pointer: dynamic dispatch switches on the *pointee*'s
            // type, which is the type whose method set the pointer satisfies.
            match h.get(follow(*id) as usize) {
                Some(HostObj::Struct { type_name, .. }) => Value::str(type_name.clone()),
                // A pointer to a defined scalar is boxed as `*T`
                // (`emit_iface_box`); it dispatches on `T` like a struct
                // pointer, and the arm reads through it for a value method.
                Some(HostObj::Named { ty, .. }) => Value::str(ty.trim_start_matches('*')),
                _ => Value::str(""),
            }
        }),
        _ => Value::str(""),
    }
}

/// The range keys of a value as a fresh slice: `0..len` for a slice or string,
/// the map's keys for a map. Drives `for … range` uniformly for both.
fn b_range_keys(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let keys: Vec<Value> = match args.first() {
        // Go ranges a string by rune: the keys are the byte offsets where each
        // rune starts (its index in `range`), not every byte offset.
        Some(Value::Str(s)) => s
            .char_indices()
            .map(|(i, _)| Value::Int(i as i64))
            .collect(),
        Some(Value::Obj(id)) => {
            if let Some((_, _, len)) = slice_backing(*id) {
                (0..len as i64).map(Value::Int).collect()
            } else {
                HEAP.with(|h| match h.borrow().get(*id as usize) {
                    Some(HostObj::Map(m)) => m.iter().map(|(k, _)| k.clone()).collect(),
                    _ => Vec::new(),
                })
            }
        }
        // Go 1.22's range-over-int: `for i := range n` yields 0 … n-1. A
        // non-positive `n` yields nothing, which is why this is a range and not
        // an error. Without this arm an integer produced *no* keys, so the loop
        // silently ran zero times.
        Some(Value::Int(n)) => (0..*n).map(Value::Int).collect(),
        _ => Vec::new(),
    };
    Value::Obj(heap_alloc(HostObj::slice(keys)))
}

/// `[iter, key]` → the loop value for `for key := range iter`. A string yields
/// the rune (code point) starting at byte offset `key`; anything else indexes
/// by the key (slice element or map value).
fn b_range_val(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let iter = args.first().cloned().unwrap_or(Value::Undef);
    let key = args.get(1).cloned().unwrap_or(Value::Undef);
    match &iter {
        Value::Str(s) => {
            let off = key.to_int().max(0) as usize;
            match s.get(off..).and_then(|rest| rest.chars().next()) {
                Some(c) => Value::Int(c as i64),
                None => Value::Int(0),
            }
        }
        // Range-over-int has only one loop variable — the integer itself — so
        // the "value" is the key. Go rejects a second variable there, which the
        // parser reports rather than inventing one.
        Value::Int(_) => key,
        _ => {
            // Slice/map: index normally.
            vm.push(iter);
            vm.push(key);
            b_index_get(vm, 2)
        }
    }
}

// ── host-owned heap for Go composite types ─────────────────────────────────
//
// `Value::Obj(id)` is an opaque handle into [`HEAP`]; slices and maps are Go
// reference types, so sharing a handle is exactly right. Structs are value
// types — the compiler emits a `GSTRUCT_COPY` on assignment / parameter bind /
// return so a struct handle is never aliased (Go copy semantics).

/// One object on the host-owned Go heap.
pub(crate) enum HostObj {
    /// A slice that owns its backing array. Go slices are reference types.
    ///
    /// `arr_ty` is `Some` when the object is a fixed-size **array** rather than
    /// a slice, and holds the type as written (`[3]int`, `[2][3]int`). The two
    /// are the same object here — a `[N]T` is a value and a `[]T` a reference,
    /// which the *static* type drives at every copy site — but `%T` and `%#v`
    /// read the run-time value, and nothing in the elements distinguishes a
    /// `[3]int` from a 3-element `[]int`. The tag is set where an array is born
    /// (a composite literal, a zero value) and carried by [`array_copy`], so it
    /// survives into an `any` where a `fmt`-position box could not.
    ///
    /// `elem_ty` is the written element type (`byte`, `int`, `string`, …) and is
    /// set only by [`b_elem_tag`], on the display copy of a `fmt` argument. It
    /// exists because `fmt` reads a `[]byte` as text under `%s`/`%q`/`%x` and
    /// distributes those verbs over the elements of every other slice, and the
    /// elements alone cannot tell a `[]byte` from a `[]int`. `None` means the
    /// compiler had no static type for the operand, and the formatter falls back
    /// to guessing from the element values.
    Slice {
        elems: Vec<Value>,
        arr_ty: Option<String>,
        elem_ty: Option<String>,
    },
    /// A sub-slice view `s[lo:hi]` sharing another slice's backing array at an
    /// offset, so element writes are visible through the parent (and vice versa).
    /// `backing` indexes a [`HostObj::Slice`]. `cap` is the view's own capacity:
    /// normally `backing.len() - offset`, but the three-index form `s[lo:hi:max]`
    /// records the smaller `max - lo` so an append past it reallocates instead of
    /// writing into backing the view no longer owns.
    SliceView {
        backing: u32,
        offset: usize,
        len: usize,
        cap: usize,
    },
    /// A map, insertion-ordered for stable iteration; keys compared by value.
    Map(GoMap),
    /// A pointer to another heap object: what `&x` on an existing *variable*
    /// evaluates to.
    ///
    /// `&T{…}` can mark its own handle `by_ref` because that handle is born a
    /// pointer and nothing else refers to it. `&x` cannot: the handle is `x`'s,
    /// and marking it would make `x` itself compare by identity where Go
    /// compares field by field. So the pointer becomes an object of its own,
    /// which leaves the pointee's identity exactly as it was — and gives two
    /// `&x` of the same variable the same `target` to compare, which is Go's
    /// rule for pointer equality.
    Ptr { target: u32 },
    /// A struct: its type name and ordered `(field, value)` pairs.
    ///
    /// `by_ref` marks a handle produced by `&T{…}` / `new(T)` — a Go *pointer*
    /// rather than a struct value. go-rs models both as the same heap handle, but
    /// `==` does not treat them alike: Go compares struct values field by field
    /// and pointers by address. A `by_ref` handle therefore compares by identity,
    /// which is what makes two `errors.New("x")` values distinct (and so what
    /// `errors.Is` walks a wrap chain looking for). A [`GSTRUCT_COPY`] of one
    /// clears the flag: the copy is a value, not the pointer.
    Struct {
        type_name: String,
        fields: Vec<(String, Value)>,
        by_ref: bool,
    },
    /// A closure: the name-index of its compiled `$lambda_N` subroutine (for
    /// dynamic dispatch when passed as a value) plus its captured values.
    Closure { name_idx: i64, captures: Vec<Value> },
    /// A one-slot mutable box for a variable captured by reference: the enclosing
    /// scope and every capturing closure share this handle, so writes propagate.
    ///
    /// It is also what `&x` evaluates to for a scalar variable whose address is
    /// taken: the variable lives in the cell, and the pointer *is* the cell.
    Cell(Value),
    /// `&s.f` for a scalar field: the struct that owns the field and its name.
    /// Reads and writes through the pointer go to that field.
    FieldRef { obj: u32, field: String },
    /// `&s[i]` for a scalar element: the backing array and the element's
    /// position in it, so every slice sharing the array sees the write.
    ElemRef { backing: u32, pos: usize },
    /// A `float32` at a `fmt` argument position. Go's `fmt` renders a float with
    /// the shortest decimal that round-trips **at the value's own width**, so a
    /// `float32` and the `float64` holding the same bits print differently
    /// (`0.33333334` vs `0.3333333333333333`). The value model has one float
    /// width, so the compiler boxes a statically-`float32` operand here on its
    /// way into `fmt` — and nowhere else, which keeps the box out of arithmetic.
    F32(f32),
    /// A `uint64` / `uint` / `uintptr` at a `fmt` argument position. The value
    /// model holds one integer width (`Value::Int`, an `i64`) whose bit pattern
    /// is already right for unsigned arithmetic; only *rendering* reads the sign
    /// bit, so the compiler boxes a statically-unsigned operand on its way into
    /// `fmt` — and nowhere else, which keeps the box out of arithmetic. `ty` is
    /// the written type so `%T` names it exactly.
    U64 { val: u64, ty: String },
    /// The unique marker a receive on a closed, drained channel yields — see
    /// [`chan_closed_sentinel`]. It is never stored in a Go variable: every
    /// receive site maps it to the element type's zero immediately.
    ChanClosed,
    /// The operands of a `f(xs...)` spread into a variadic builtin, waiting to be
    /// expanded back into the argument list — see [`GSPREAD`]. Like
    /// [`HostObj::ChanClosed`] it never reaches a Go variable: [`pop_args`]
    /// unwraps it on the way into the builtin that was handed it.
    Spread(Vec<Value>),
    /// The zero value of a slice or map type — Go's *typed* nil. It is not
    /// `Value::Undef`, because Go distinguishes a nil slice (`[]`, `len` 0,
    /// appendable) and a nil map (`map[]`, readable, not writable) from a nil
    /// interface (`<nil>`), and prints all three differently. `ty` is the written
    /// type, so `%T` and `%#v` name it exactly.
    ///
    /// It still compares equal to `nil`: [`numeric_hook`] answers `Eq`/`Ne`
    /// against [`Value::Undef`] for these handles, so `s == nil` stays true.
    Nil { kind: NilKind, ty: String },
    /// A value at a `fmt` argument position whose static type was a defined one
    /// (`type Weekday int`). A defined type is represented exactly like its
    /// base, so this box holds the base value untouched and adds only the name
    /// `%T` and `%#v` print. [`b_named_box`] applies it; the formatter unwraps
    /// it everywhere else, and it never reaches the program.
    Named { ty: String, inner: Value },
    /// A `fmt` operand together with its method's text ([`GSHOWN`]).
    Shown { text: Value, operand: Value },
    /// A slice or map operand of `fmt` awaiting its element-type tag: the
    /// operand itself, not a copy, so a later argument that mutates it is
    /// reflected, as it is in Go (which prints after every argument is
    /// evaluated). [`pop_args`] rebuilds it with [`tag_elem_ty`] at the call.
    ElemTagged { inner: Value, ty: String },
    /// A map at a `fmt` argument position whose keys or values print through
    /// `String()` / `Error()` ([`GMAP_SHOWN`]): each pair's original key, which
    /// `fmt` sorts by (`internal/fmtsort` orders the keys, not their text), beside
    /// the rendered key and value. `ty` is the map's own `%T`. Like
    /// [`HostObj::Named`] it is a display copy the program never holds.
    MapShown {
        pairs: Vec<(Value, Value, Value)>,
        ty: String,
    },
}

impl HostObj {
    /// A plain slice — the untagged [`HostObj::Slice`] every slice-producing
    /// path wants. An array is this plus a tag, which [`b_array_tag`] stamps on
    /// where the array is born and [`array_copy`] carries across.
    fn slice(elems: Vec<Value>) -> HostObj {
        HostObj::Slice {
            elems,
            arr_ty: None,
            elem_ty: None,
        }
    }
}

/// Which kind of typed nil a [`HostObj::Nil`] is — the two Go composite types
/// whose zero value is usable rather than a fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NilKind {
    Slice,
    Map,
}

thread_local! {
    /// One [`HostObj::Nil`] handle per written type. Nil slices and maps are
    /// immutable (an `append` reallocates, a map write panics), so every
    /// `var s []int` can share a handle; memoizing keeps a loop that declares one
    /// per iteration from growing the heap. Cleared by [`heap_reset`].
    static NILS: RefCell<std::collections::HashMap<String, Value>> =
        RefCell::new(std::collections::HashMap::new());
}

/// The typed nil for a slice or map type, shared per type name so `== nil` and
/// `%#v` see one object.
fn typed_nil(ty: &str) -> Value {
    let ty = ty.to_string();
    NILS.with(|n| {
        n.borrow_mut()
            .entry(ty.clone())
            .or_insert_with(|| {
                let kind = if ty.starts_with("map[") {
                    NilKind::Map
                } else {
                    NilKind::Slice
                };
                Value::Obj(heap_alloc(HostObj::Nil { kind, ty }))
            })
            .clone()
    })
}

/// `[typeName]` → the typed nil for that slice or map type.
fn b_nil_of(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    typed_nil(&args.first().map(go_str).unwrap_or_default())
}

/// [`GF32_BOX`] — tag the `float32`s in a `fmt` argument. Stack `[value, spec]`:
/// an empty `spec` tags the value itself, otherwise `spec` names the struct
/// fields to tag (`"x,y"`). Either way a slice or map operand is handled
/// element-wise, so `[]float32`, `map[string]float32` and `[]point` all work.
fn b_f32_box(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.first().cloned().unwrap_or(Value::Undef);
    let spec = args.get(1).map(go_str).unwrap_or_default();
    box_for_fmt(&v, &spec, BoxTag::F32)
}

/// [`GU64_BOX`] — tag the unsigned 64-bit integers in a `fmt` argument. Stack
/// `[value, spec, ty]`, with `spec` read exactly as [`b_f32_box`] reads it.
fn b_u64_box(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.first().cloned().unwrap_or(Value::Undef);
    let spec = args.get(1).map(go_str).unwrap_or_default();
    let ty = args
        .get(2)
        .map(go_str)
        .unwrap_or_else(|| "uint64".to_string());
    box_for_fmt(&v, &spec, BoxTag::U64(&ty))
}

/// Which width tag [`box_for_fmt`] applies to the leaves it reaches.
#[derive(Clone, Copy)]
enum BoxTag<'a> {
    F32,
    U64(&'a str),
}

/// Apply `tag` to one leaf value.
fn box_leaf(v: &Value, tag: BoxTag) -> Value {
    match tag {
        BoxTag::F32 => box_f32(v),
        BoxTag::U64(ty) => box_u64(v, ty),
    }
}

/// One value tagged as an unsigned 64-bit integer. A non-integer passes through
/// untouched, so the box is safe wherever the static type says `uint64`.
fn box_u64(v: &Value, ty: &str) -> Value {
    match v {
        Value::Int(n) => Value::Obj(heap_alloc(HostObj::U64 {
            val: *n as u64,
            ty: ty.to_string(),
        })),
        other => other.clone(),
    }
}

/// The `u64` a value carries when it is a [`HostObj::U64`] box.
fn unbox_u64(v: &Value) -> Option<u64> {
    let Value::Obj(id) = v else { return None };
    HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::U64 { val, .. }) => Some(*val),
        _ => None,
    })
}

/// [`GU64_ARITH`] — one operation at unsigned 64-bit width. Both operands are
/// read as the `u64` their `i64` bit pattern denotes, so no caller has to have
/// boxed them.
fn b_u64_arith(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let a = args.first().map(arg_int).unwrap_or(0) as u64;
    let b = args.get(1).map(arg_int).unwrap_or(0) as u64;
    match args.get(2).map(Value::to_int).unwrap_or(u64_op::DIV) {
        // Go panics on a zero divisor whatever the signedness.
        u64_op::DIV => match a.checked_div(b) {
            Some(q) => Value::Int(q as i64),
            None => {
                runtime_panic(vm, "integer divide by zero");
                Value::Int(0)
            }
        },
        u64_op::MOD => match a.checked_rem(b) {
            Some(r) => Value::Int(r as i64),
            None => {
                runtime_panic(vm, "integer divide by zero");
                Value::Int(0)
            }
        },
        // A shift count at or past the width yields 0 in Go, where Rust's `>>`
        // would panic on overflow.
        u64_op::SHR => Value::Int(if b >= 64 { 0 } else { (a >> b) as i64 }),
        u64_op::LT => Value::bool(a < b),
        u64_op::LE => Value::bool(a <= b),
        u64_op::GT => Value::bool(a > b),
        u64_op::GE => Value::bool(a >= b),
        // Unary — `b` is unused.
        _ => Value::Float(a as f64),
    }
}

/// Tag every `float32` a `fmt` argument holds, per [`b_f32_box`]'s `spec`.
/// Composites are rebuilt rather than mutated — the tag is a display detail and
/// must not be visible to the program that owns the original.
fn box_for_fmt(v: &Value, spec: &str, tag: BoxTag) -> Value {
    if let Some(es) = slice_elems(v) {
        let elems = es.iter().map(|e| box_for_fmt(e, spec, tag)).collect();
        // The rebuild keeps the `[N]T` tag, or `%T` on an array of `float32` /
        // `uint64` would fall back to naming it a slice.
        let arr_ty = match v {
            Value::Obj(id) => HEAP.with(|h| match h.borrow().get(*id as usize) {
                Some(HostObj::Slice { arr_ty, .. }) => arr_ty.clone(),
                _ => None,
            }),
            _ => None,
        };
        return Value::Obj(heap_alloc(HostObj::Slice {
            elems,
            arr_ty,
            elem_ty: None,
        }));
    }
    if let Some(pairs) = map_pairs(v) {
        let boxed = pairs
            .into_iter()
            .map(|(k, val)| (k, box_for_fmt(&val, spec, tag)))
            .collect();
        return Value::Obj(heap_alloc(HostObj::Map(GoMap::from_pairs(boxed))));
    }
    if spec.is_empty() {
        return box_leaf(v, tag);
    }
    let Value::Obj(id) = v else { return v.clone() };
    // Snapshot before boxing: `box_leaf` allocates, and the heap borrow is not
    // re-entrant.
    let snapshot = HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::Struct {
            type_name,
            fields,
            by_ref,
        }) => Some((type_name.clone(), fields.clone(), *by_ref)),
        _ => None,
    });
    let Some((type_name, fields, by_ref)) = snapshot else {
        return v.clone();
    };
    let fields = fields
        .into_iter()
        .map(|(n, fv)| {
            let named = spec.split(',').any(|f| f == n);
            let fv = if named { box_leaf(&fv, tag) } else { fv };
            (n, fv)
        })
        .collect();
    Value::Obj(heap_alloc(HostObj::Struct {
        type_name,
        fields,
        by_ref,
    }))
}

/// A map value's `(key, value)` pairs, or `None` when it is not a map.
fn map_pairs(v: &Value) -> Option<Vec<(Value, Value)>> {
    let Value::Obj(id) = v else { return None };
    HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::Map(m)) => Some(m.to_vec()),
        _ => None,
    })
}

/// One value tagged `float32`. A non-float (a nil, a string in an `any`) passes
/// through untouched, so the box is safe wherever the static type says `float32`.
fn box_f32(v: &Value) -> Value {
    match v {
        Value::Float(f) => Value::Obj(heap_alloc(HostObj::F32(*f as f32))),
        Value::Int(n) => Value::Obj(heap_alloc(HostObj::F32(*n as f32))),
        other => other.clone(),
    }
}

/// The `f32` a value carries when it is a [`HostObj::F32`] box.
fn unbox_f32(v: &Value) -> Option<f32> {
    let Value::Obj(id) = v else { return None };
    HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::F32(f)) => Some(*f),
        _ => None,
    })
}

/// A `fmt` argument's numeric value, seeing through a [`HostObj::F32`] box.
fn arg_float(v: &Value) -> f64 {
    unbox_f32(v).map_or_else(|| v.to_float(), f64::from)
}

/// A `fmt` argument's integer value, seeing through a [`HostObj::F32`] or
/// [`HostObj::U64`] box. The `u64` is returned as its `i64` bit pattern, which
/// is what every unsigned operation consumes; only *rendering* re-reads it as
/// unsigned (see [`arg_uint`]).
fn arg_int(v: &Value) -> i64 {
    if let Some(u) = unbox_u64(v) {
        return u as i64;
    }
    unbox_f32(v).map_or_else(|| v.to_int(), |f| f as i64)
}

/// A `fmt` argument's value as an unsigned 64-bit integer when it is tagged one
/// — the only thing that makes `%d`/`%x`/`%o`/`%b` print the unsigned digits.
fn arg_uint(v: &Value) -> Option<u64> {
    unbox_u64(v)
}

/// [`GF32_ARITH`] — one arithmetic operation at 32-bit width.
fn b_f32_arith(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let a = args.first().map(Value::to_float).unwrap_or(0.0) as f32;
    let b = args.get(1).map(Value::to_float).unwrap_or(0.0) as f32;
    let r = match args.get(2).map(Value::to_int).unwrap_or(f32_op::ADD) {
        f32_op::SUB => a - b,
        f32_op::MUL => a * b,
        f32_op::DIV => a / b,
        _ => a + b,
    };
    Value::Float(f64::from(r))
}

/// The kind of typed nil `v` is, if it is one.
fn nil_kind(v: &Value) -> Option<NilKind> {
    let Value::Obj(id) = v else { return None };
    HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::Nil { kind, .. }) => Some(*kind),
        _ => None,
    })
}

/// How many VM frames deeper than the draining frame a deferred function's own
/// body runs. `defer f(a)` never calls `f` from the drain loop directly: the
/// compiler snapshots the callee and arguments into a synthesized zero-argument
/// closure (see `compile_defer`) and the drain loop calls *that*, which then
/// calls `f`. So the chain is always `draining frame → snapshot closure → f`,
/// two frames, whatever `f` is — a function literal, a named function, a
/// func-valued variable, or a method value. `recover()` is Go's "direct" one
/// exactly at this depth.
const DEFERRED_BODY_DEPTH: usize = 2;

/// A panic parked for the duration of one deferred call — see [`GDEFER_PARK`].
struct Park {
    /// The panic value as it was parked; kept after a `recover()` takes `val`
    /// so a panic the deferred call then raises can print it as `[recovered]`.
    orig: Option<Value>,
    /// The panic value, taken by the `recover()` that claims it.
    val: Option<Value>,
    /// The VM call depth of the frame that is draining defers. A `recover()` is
    /// Go's "direct" one exactly when it runs at `depth + 1`.
    depth: usize,
    /// Whether a `recover()` has already claimed this panic.
    recovered: bool,
}

/// A panic a deferred call superseded by panicking itself — one link of Go's
/// `_panic.link` chain.
struct Superseded {
    val: Value,
    /// Whether the deferred call had recovered it before panicking.
    recovered: bool,
    /// The depth of the frame whose defer drain it was parked in.
    depth: usize,
    /// Its `$stringify` rendering, filled in just before the fatal print.
    rendered: Option<Value>,
}

thread_local! {
    /// Superseded panics, oldest first. Printed above a fatal panic; a
    /// completed recovery drops the ones it unwinds past.
    static PANIC_CHAIN: RefCell<Vec<Superseded>> = const { RefCell::new(Vec::new()) };

    /// The host-owned Go object heap. `Value::Obj(id)` indexes this slab; it
    /// grows per run and is cleared by [`heap_reset`] at the start of every
    /// program so handles never leak across runs.
    static HEAP: RefCell<Vec<HostObj>> = const { RefCell::new(Vec::new()) };

    /// The defer frames of every in-flight function invocation that has `defer`
    /// statements, addressed by the handle [`GDEFER_ENTER`] returned. Each frame
    /// holds its deferred closures in push order; the drain loop pops them LIFO
    /// before the function returns.
    ///
    /// It is a slab rather than a stack because goroutines interleave: they
    /// share this thread, so a goroutine can enter a function while another is
    /// still inside one, and the top of a stack would be the wrong goroutine's
    /// frame. A released slot is reused through [`DEFER_FREE`].
    static DEFERS: RefCell<Vec<Vec<Value>>> = const { RefCell::new(Vec::new()) };

    /// Released [`DEFERS`] slots, ready for the next [`GDEFER_ENTER`].
    static DEFER_FREE: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };

    /// The value of an in-flight `panic`, or `None`. Set by `panic()`, cleared by
    /// `recover()`; the compiler unwinds through defer drains while it is `Some`.
    static PANIC: RefCell<Option<Value>> = const { RefCell::new(None) };
    /// A fatal panic's value while `$stringify` renders it ([`GPANIC_FATAL`]).
    static FATAL: RefCell<Option<Value>> = const { RefCell::new(None) };

    /// One entry per deferred call currently running, innermost last. A drain
    /// loop parks the propagating panic here before each deferred call and
    /// restores it after, so `recover()` can be answered by frame depth.
    static PARKED: RefCell<Vec<Park>> = const { RefCell::new(Vec::new()) };

    /// The per-run drained-closed-channel sentinel handle, allocated on first
    /// use and dropped by [`heap_reset`] along with the heap slot it names.
    static CHAN_CLOSED: RefCell<Option<Value>> = const { RefCell::new(None) };

    /// Scheduler handles of the channels the program has closed — see
    /// [`GCHAN_CLOSE_CHECK`].
    static CLOSED_CHANS: RefCell<std::collections::HashSet<i64>> =
        RefCell::new(std::collections::HashSet::new());

    /// The pointer handle already made for each addressed field or element, so
    /// `&s.f == &s.f`. Keyed by (object, field name or `#position`).
    static ADDR_REFS: RefCell<std::collections::HashMap<(u32, String), u32>> =
        RefCell::new(std::collections::HashMap::new());

    /// Struct type name → the `(name, written type)` of each of its fields that
    /// holds a **value**: a field declared `T` where `T` is a struct type (not
    /// `*T`), or a fixed-size array `[N]T`. Written once per compile by
    /// [`set_struct_plan`], read by [`b_struct_copy`] so a copy recurses exactly
    /// as far as Go's value semantics reach and no further: a `*T` field is a
    /// pointer and must stay aliased, and slices/maps/channels are reference
    /// types whose handle the copy shares.
    ///
    /// The field's type is carried, not just its name, because an array field's
    /// copy needs its element type — the heap cannot tell `[2][3]int` (copy the
    /// inner arrays) from `[2][]int` (share the inner slices).
    ///
    /// Keyed by field *name* rather than position: a keyed composite literal
    /// (`T{B: 1, A: 2}`) may build the field vector in written order, so a
    /// positional plan would recurse into the wrong field.
    static STRUCT_PLAN: RefCell<HashMap<String, Vec<(String, String)>>> =
        RefCell::new(HashMap::new());
}

/// Record which struct fields a value-copy must recurse into. Called by the
/// compiler, which is the only place the declared field types are known — the
/// runtime sees a `Value::Obj` handle with no type information beyond the
/// struct's own name.
pub fn set_struct_plan(plan: HashMap<String, Vec<(String, String)>>) {
    STRUCT_PLAN.with(|p| *p.borrow_mut() = plan);
}

thread_local! {
    /// Every struct type's declared field types, in field order — what `%#v`
    /// reads to name the type of a nil field.
    static STRUCT_FIELD_TYPES: RefCell<HashMap<String, Vec<(String, String)>>> =
        RefCell::new(HashMap::new());
}

/// Install the declared field types of every struct type.
pub fn set_struct_field_types(types: HashMap<String, Vec<(String, String)>>) {
    STRUCT_FIELD_TYPES.with(|t| *t.borrow_mut() = types);
}

thread_local! {
    /// Every non-struct defined type's base as written (`type ID uint32` is
    /// `ID → uint32`) — what `%#v` follows to learn a declared type's kind.
    static DEFINED_BASES: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

/// Install the base of every non-struct defined type.
pub fn set_defined_bases(bases: HashMap<String, String>) {
    DEFINED_BASES.with(|b| *b.borrow_mut() = bases);
}

/// Whether `ty` is a defined (non-struct) type.
fn is_defined_ty(ty: &str) -> bool {
    DEFINED_BASES.with(|b| b.borrow().contains_key(ty))
}

/// `ty` with every defined type followed to its base. Go rejects a cyclic
/// type declaration, so the chain ends; the bound only guards a malformed table.
fn underlying_ty(ty: &str) -> String {
    let mut t = ty.to_string();
    for _ in 0..64 {
        match DEFINED_BASES.with(|b| b.borrow().get(&t).cloned()) {
            Some(base) if base != t => t = base,
            _ => break,
        }
    }
    t
}

/// Whether a value of declared type `ty` is an unsigned integer, which Go's
/// `printValue` writes under `%#v` with `fmt0x64(v, true)`: `0x2`, not `2`.
fn is_unsigned_ty(ty: &str) -> bool {
    matches!(
        underlying_ty(ty).as_str(),
        "uint" | "uint8" | "byte" | "uint16" | "uint32" | "uint64" | "uintptr"
    )
}

/// `%#v` of one element, field, key or value whose declared type is `ty`.
///
/// The declared type supplies what the value alone lacks: the type a nil
/// interface, pointer, func or channel is written with (`interface {}(nil)`,
/// `(*int)(nil)`), the hex form of an unsigned integer, and the defined name of
/// a composite stored without its box (`main.Names{"z"}` in a
/// `map[ID]Names`).
fn sharp_typed(v: &Value, ty: &str) -> String {
    match v {
        Value::Undef => sharp_nil(ty),
        Value::Int(n) if is_unsigned_ty(ty) => format!("{:#x}", *n as u64),
        _ if nil_composite_kind(v).is_some() && is_defined_ty(ty) => {
            format!("{}(nil)", go_type_spelling(ty))
        }
        // A slice built where no element type was stamped (`[]byte("ab")`)
        // takes the declared one: `B:[]uint8{0x61, 0x62}`, not `[]int{97, 98}`.
        _ if slice_untagged(v) && underlying_ty(ty).starts_with("[]") => {
            let under = underlying_ty(ty);
            let body: Vec<String> = slice_elems(v)
                .unwrap_or_default()
                .iter()
                .map(|e| sharp_typed(e, &under[2..]))
                .collect();
            format!("{}{{{}}}", go_type_spelling(ty), body.join(", "))
        }
        _ => {
            let body = go_str_mode(v, FmtMode::SharpV);
            let composite = slice_elems(v).is_some() || map_pairs(v).is_some();
            match body.find('{') {
                Some(i) if composite && is_defined_ty(ty) && !is_named(v) => {
                    format!("{}{}", go_type_spelling(ty), &body[i..])
                }
                _ => body,
            }
        }
    }
}

/// Clear the object heap, defer stack, and panic state. Called at each run start.
pub fn heap_reset() {
    STRUCT_TARGS.with(|t| t.borrow_mut().clear());
    HEAP.with(|h| h.borrow_mut().clear());
    METHOD_SETS.with(|m| m.borrow_mut().clear());
    DEFERS.with(|d| d.borrow_mut().clear());
    DEFER_FREE.with(|f| f.borrow_mut().clear());
    PANIC.with(|p| *p.borrow_mut() = None);
    PARKED.with(|p| p.borrow_mut().clear());
    PANIC_CHAIN.with(|c| c.borrow_mut().clear());
    CHAN_CLOSED.with(|c| *c.borrow_mut() = None);
    CLOSED_CHANS.with(|c| c.borrow_mut().clear());
    ADDR_REFS.with(|r| r.borrow_mut().clear());
    PANIC_MODE.with(|m| *m.borrow_mut() = false);
    NILS.with(|n| n.borrow_mut().clear());
    stdlib::sentinels_reset();
}

/// Allocate `obj` on the heap and return its handle.
fn heap_alloc(obj: HostObj) -> u32 {
    HEAP.with(|h| {
        let mut h = h.borrow_mut();
        let id = h.len() as u32;
        h.push(obj);
        id
    })
}

/// Resolve a slice handle to `(backing slice id, offset, len)`. A plain
/// [`HostObj::Slice`] is its own backing at offset 0; a [`HostObj::SliceView`]
/// names the backing it shares. `None` if `id` is not a slice.
fn slice_backing(id: u32) -> Option<(u32, usize, usize)> {
    let id = follow(id);
    HEAP.with(|h| match h.borrow().get(id as usize) {
        Some(HostObj::Slice { elems: a, .. }) => Some((id, 0, a.len())),
        Some(HostObj::SliceView {
            backing,
            offset,
            len,
            ..
        }) => Some((*backing, *offset, *len)),
        // A nil slice is a zero-length slice for every read: `len`, `cap`,
        // `range`, `copy` and indexing all behave as Go's do.
        Some(HostObj::Nil {
            kind: NilKind::Slice,
            ..
        }) => Some((id, 0, 0)),
        // A slice held in an interface (`sort.Slice`'s operand, which the Go
        // half swaps through) is the slice in the box.
        Some(HostObj::Named {
            inner: Value::Obj(inner),
            ..
        }) => slice_backing(*inner),
        _ => None,
    })
}

/// A slice handle's capacity — `len` for a slice that owns its backing, the
/// recorded `cap` for a view. `None` if `id` is not a slice.
fn slice_cap(id: u32) -> Option<usize> {
    let id = follow(id);
    HEAP.with(|h| match h.borrow().get(id as usize) {
        Some(HostObj::Slice { elems: a, .. }) => Some(a.len()),
        Some(HostObj::SliceView { cap, .. }) => Some(*cap),
        Some(HostObj::Nil {
            kind: NilKind::Slice,
            ..
        }) => Some(0),
        _ => None,
    })
}

/// Read element `i` of a slice-or-view (bounds-checked against its length).
fn slice_get(id: u32, i: usize) -> Option<Value> {
    let (backing, offset, len) = slice_backing(id)?;
    if i >= len {
        return None;
    }
    HEAP.with(|h| match h.borrow().get(backing as usize) {
        Some(HostObj::Slice { elems: a, .. }) => a.get(offset + i).cloned(),
        _ => None,
    })
}

/// Write element `i` of a slice-or-view (bounds-checked), through its backing so
/// a sub-slice write is visible to the parent. Returns whether it landed.
fn slice_set(id: u32, i: usize, v: Value) -> bool {
    let Some((backing, offset, len)) = slice_backing(id) else {
        return false;
    };
    if i >= len {
        return false;
    }
    HEAP.with(|h| {
        if let Some(HostObj::Slice { elems: a, .. }) = h.borrow_mut().get_mut(backing as usize) {
            if let Some(slot) = a.get_mut(offset + i) {
                *slot = v;
                return true;
            }
        }
        false
    })
}

/// `copy(dst, src)` — copy `min(len(dst), len(src))` elements into `dst`,
/// returning the count. `src` may be a slice or a string (`copy([]byte, s)`).
fn b_copy(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let Some(Value::Obj(dst)) = args.first().cloned() else {
        return Value::Int(0);
    };
    let dst_len = slice_backing(dst).map(|(_, _, l)| l).unwrap_or(0);
    let src_vals: Vec<Value> = match args.get(1) {
        Some(Value::Obj(sid)) => {
            let slen = slice_backing(*sid).map(|(_, _, l)| l).unwrap_or(0);
            (0..slen).filter_map(|i| slice_get(*sid, i)).collect()
        }
        Some(Value::Str(s)) => s.bytes().map(|b| Value::Int(b as i64)).collect(),
        _ => return Value::Int(0),
    };
    let n = dst_len.min(src_vals.len());
    for (i, v) in src_vals.into_iter().take(n).enumerate() {
        slice_set(dst, i, v);
    }
    Value::Int(n as i64)
}

/// Whether two values are equal as Go map keys (comparable kinds only).
fn key_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        // Struct (and array) keys compare by value, field-by-field — Go's rule
        // for comparable struct/array keys — not by heap identity.
        (Value::Obj(x), Value::Obj(y)) => {
            if x == y {
                return true;
            }
            HEAP.with(|h| {
                let h = h.borrow();
                match (h.get(*x as usize), h.get(*y as usize)) {
                    (
                        Some(HostObj::Struct {
                            type_name: tx,
                            fields: fx,
                            ..
                        }),
                        Some(HostObj::Struct {
                            type_name: ty,
                            fields: fy,
                            ..
                        }),
                    ) => {
                        tx == ty
                            && fx.len() == fy.len()
                            && fx.iter().zip(fy).all(|((_, va), (_, vb))| key_eq(va, vb))
                    }
                    // An *array* key compares elementwise, which is why
                    // `m[[2]int{1, 2}]` finds the entry a differently-allocated
                    // `[2]int{1, 2}` stored. Reaching a slice here is not
                    // possible in a program `go` accepts — a slice is not a
                    // comparable type and so cannot be a map key at all.
                    (
                        Some(HostObj::Slice { elems: ex, .. }),
                        Some(HostObj::Slice { elems: ey, .. }),
                    ) => ex.len() == ey.len() && ex.iter().zip(ey).all(|(a, b)| key_eq(a, b)),
                    // The width boxes a `Named` holds compare by their number.
                    (Some(HostObj::F32(x)), Some(HostObj::F32(y))) => x == y,
                    (Some(HostObj::U64 { val: x, .. }), Some(HostObj::U64 { val: y, .. })) => {
                        x == y
                    }
                    // Two defined values in a `map[any]V` are one key when the
                    // type and the value both match.
                    (
                        Some(HostObj::Named { ty: tx, inner: vx }),
                        Some(HostObj::Named { ty: ty_, inner: vy }),
                    ) => tx == ty_ && key_eq(vx, vy),
                    _ => false,
                }
            })
        }
        // `nil` is a key of its own: Go's `map[any]V` compares the dynamic type
        // before the value, so a nil key equals another nil and nothing else.
        (Value::Undef, Value::Undef) => true,
        // A string, a bool and a number are three different Go types, so a key
        // of one kind is never equal to a key of another. Comparing them by
        // `to_float` — which reads a `"1"` as `1` and a `true` as `1` — merged
        // three distinct keys of a `map[any]V` into one.
        (Value::Str(_) | Value::Bool(_) | Value::Obj(_) | Value::Undef, _)
        | (_, Value::Str(_) | Value::Bool(_) | Value::Obj(_) | Value::Undef) => false,
        // An integer and a float are two more different Go types, so `m[1]` and
        // `m[1.0]` are two keys of a `map[any]V`. Comparing them by `to_float`
        // merged those as well. It is the *compiler* that makes this safe: an
        // untyped constant in a `map[float64]V` index is converted to the key
        // type before it is pushed (`Compiler::emit_map_key`), so a float key
        // never arrives here as a `Value::Int`.
        (Value::Int(_), Value::Float(_)) | (Value::Float(_), Value::Int(_)) => false,
        // Within a kind, the value decides — and a `NaN` equals nothing, itself
        // included, exactly as Go's map says.
        _ => a.to_float() == b.to_float(),
    }
}

/// A Go map key projected to something hashable, for the index a [`GoMap`]
/// keeps beside its ordered pairs.
///
/// The projection has to agree with [`key_eq`] exactly, so numbers go through
/// `to_float` — that is what `key_eq` compares them by — with `-0.0` normalised
/// to `0.0` so the two hash alike. A `NaN` has no projection, which is also
/// Go's answer: a `NaN` key equals nothing, not even itself, so every insert of
/// one adds another entry no lookup can ever reach.
#[derive(PartialEq, Eq, Hash, Clone)]
enum MapKey {
    Nil,
    Str(std::sync::Arc<String>),
    Bool(bool),
    Int(i64),
    /// A float's bits, so `1` and `1.0` stay two keys of a `map[any]V`.
    Float(u64),
    /// A struct key: its type name and its *field values'* projections in
    /// declaration order — the field names are not part of it, because
    /// [`key_eq`] does not compare them either.
    Struct(String, Vec<MapKey>),
    /// An array key: its elements' projections, in order. A distinct variant
    /// from [`MapKey::Struct`] because `key_eq` never equates the two.
    Array(Vec<MapKey>),
    /// A defined value in an interface: its type name and the projection of
    /// the value it holds, so `Celsius(1)` and `1` stay two keys of a
    /// `map[any]V`.
    Named(String, Box<MapKey>),
}

/// A key's hash projection, or `None` when it has none: a `NaN`, a struct or
/// array holding one, or a heap object that is neither a struct nor an array
/// (a nil, a closure — things `key_eq` answers `false` for against anything but
/// themselves).
///
/// The variants partition keys exactly the way [`key_eq`] does, so two keys
/// with projections are equal if and only if their projections are. That is the
/// whole contract: the index is authoritative for any key this answers `Some`
/// for, so a projection that separated two keys `key_eq` calls equal would lose
/// entries.
///
/// **Reads the heap** for a struct or array key, so it must be called with no
/// *mutable* heap borrow held — which is why every [`GoMap`] method takes the
/// projection rather than computing it.
fn map_key(v: &Value) -> Option<MapKey> {
    match v {
        Value::Undef => Some(MapKey::Nil),
        Value::Str(s) => Some(MapKey::Str(s.clone())),
        Value::Bool(b) => Some(MapKey::Bool(*b)),
        // A struct or array key is compared field by field / element by
        // element, so it projects the same way: recursively, into a shape that
        // hashes. Without this every such key fell back to the ordered scan and
        // made a map of them O(n²) to build and to read.
        // The recursion re-enters `HEAP` for a nested struct or array field.
        // Both borrows are shared, which `RefCell` allows any number of.
        Value::Obj(id) => HEAP.with(|h| {
            let h = h.borrow();
            match h.get(*id as usize) {
                Some(HostObj::Struct {
                    type_name, fields, ..
                }) => Some(MapKey::Struct(
                    type_name.clone(),
                    fields
                        .iter()
                        .map(|(_, v)| map_key(v))
                        .collect::<Option<Vec<_>>>()?,
                )),
                Some(HostObj::Slice { elems, .. }) => Some(MapKey::Array(
                    elems.iter().map(map_key).collect::<Option<Vec<_>>>()?,
                )),
                Some(HostObj::F32(f)) => map_key(&Value::Float(f64::from(*f))),
                Some(HostObj::U64 { val, .. }) => Some(MapKey::Int(*val as i64)),
                Some(HostObj::Named { ty, inner }) => {
                    Some(MapKey::Named(ty.clone(), Box::new(map_key(inner)?)))
                }
                _ => None,
            }
        }),
        // Two variants, because `key_eq` never equates an integer with a float.
        // `-0.0` normalises to `0.0` so the two hash alike, as `==` says they
        // are; a `NaN` has no projection, which is also Go's answer — a `NaN`
        // key equals nothing, not even itself, so every insert of one adds an
        // entry no lookup can ever reach.
        Value::Int(n) => Some(MapKey::Int(*n)),
        other => {
            let f = other.to_float();
            (!f.is_nan()).then(|| MapKey::Float(if f == 0.0 { 0.0 } else { f }.to_bits()))
        }
    }
}

/// What the hash index can say about a key.
enum Probe {
    /// The index is authoritative: this is where the key sits, or it is absent.
    Answered(Option<usize>),
    /// The index cannot speak for this map or this key — scan in order.
    Scan,
}

/// A Go map: insertion-ordered `(key, value)` pairs plus a hash index over the
/// keys.
///
/// The order is load-bearing — it is what makes iteration stable, and `fmt`
/// sorts on top of it — so the index sits *beside* the pairs rather than
/// replacing them. Without one, every lookup, insert and `delete` was a linear
/// scan and building a map was O(n²).
///
/// The index is dropped, and every operation falls back to that scan, the
/// moment a key appears that a hash lookup could not answer: one with no
/// [`map_key`] projection, which is a struct or array key (compared
/// structurally, through the heap) or a `NaN`.
/// Pairs below which the ordered scan beats hashing, so no index is built. A
/// program that creates many small maps — a literal per loop iteration — would
/// otherwise pay a `HashMap` allocation for each one it never grows into.
const INDEX_THRESHOLD: usize = 8;

#[derive(Clone, Default)]
pub(crate) struct GoMap {
    pairs: Vec<(Value, Value)>,
    /// Each pair's key projected for the index, aligned with `pairs`.
    ///
    /// Kept rather than recomputed because projecting a struct or array key
    /// reads the heap, and [`GoMap::build_index`] runs from inside
    /// [`GoMap::put`], which its callers reach while holding a *mutable* heap
    /// borrow. Every projection the map ever needs is therefore taken once, by
    /// the caller, before that borrow.
    keys: Vec<Option<MapKey>>,
    /// `None` until the map outgrows [`INDEX_THRESHOLD`], and `None` for good
    /// once `unindexable` is set.
    index: Option<HashMap<MapKey, usize>>,
    /// Set by a key with no [`map_key`] projection. The scan is then the only
    /// thing that can find that key again, so the index is never built.
    unindexable: bool,
}

/// Read access to the ordered pairs. There is deliberately no `DerefMut`: every
/// write goes through a method that keeps the index in step.
impl std::ops::Deref for GoMap {
    type Target = [(Value, Value)];

    fn deref(&self) -> &Self::Target {
        &self.pairs
    }
}

impl GoMap {
    /// A map rebuilt from pairs already known to have distinct keys — a display
    /// copy of an existing one, not a fresh sequence of inserts.
    fn from_pairs(pairs: Vec<(Value, Value)>) -> Self {
        let mut m = GoMap::default();
        for (k, v) in pairs {
            let mk = map_key(&k);
            m.put(None, mk, k, v);
        }
        m
    }

    /// Where the key projecting to `mk` sits, when the index can answer without
    /// the ordered scan.
    fn probe(&self, mk: Option<&MapKey>) -> Probe {
        let (Some(index), Some(k)) = (self.index.as_ref(), mk) else {
            return Probe::Scan;
        };
        Probe::Answered(index.get(k).copied())
    }

    /// Where `key` sits, falling back to the ordered scan. Callable only with no
    /// heap borrow held: [`key_eq`] on a struct key reads the heap itself.
    fn find(&self, mk: Option<&MapKey>, key: &Value) -> Option<usize> {
        match self.probe(mk) {
            Probe::Answered(hit) => hit,
            Probe::Scan => self.pairs.iter().position(|(k, _)| key_eq(k, key)),
        }
    }

    /// Insert `key` — projected to `mk` by the caller — or overwrite the value
    /// at `at` when the caller has already located it. Splitting both the
    /// search and the projection out is what lets the heap borrow be taken
    /// *after* the two things that read the heap themselves.
    fn put(&mut self, at: Option<usize>, mk: Option<MapKey>, key: Value, val: Value) {
        if let Some(i) = at {
            self.pairs[i].1 = val;
            return;
        }
        let pos = self.pairs.len();
        match &mk {
            Some(k) => {
                if let Some(index) = self.index.as_mut() {
                    index.insert(k.clone(), pos);
                }
            }
            // A key the index cannot hold makes it unsound for the whole map:
            // the scan is the only thing that can find that key again.
            None => {
                self.unindexable = true;
                self.index = None;
            }
        }
        self.keys.push(mk);
        self.pairs.push((key, val));
        if self.index.is_none() && !self.unindexable && self.pairs.len() > INDEX_THRESHOLD {
            self.build_index();
        }
    }

    /// Index every pair from the projections already taken. Runs once, when the
    /// map outgrows the scan.
    fn build_index(&mut self) {
        let mut index = HashMap::with_capacity(self.pairs.len() * 2);
        for (i, mk) in self.keys.iter().enumerate() {
            let Some(mk) = mk else {
                self.unindexable = true;
                return;
            };
            index.insert(mk.clone(), i);
        }
        self.index = Some(index);
    }

    /// Drop the pair at `i`, keeping the order of the rest.
    fn remove(&mut self, i: usize) {
        self.pairs.remove(i);
        let removed = self.keys.remove(i);
        let Some(index) = self.index.as_mut() else {
            return;
        };
        if let Some(k) = removed {
            index.remove(&k);
        }
        // Everything after it moved down a slot.
        for pos in index.values_mut() {
            if *pos > i {
                *pos -= 1;
            }
        }
    }
}

/// The index of `key` in the map at heap `id`, comparing by value.
///
/// The hash index answers under the borrow, since projecting a key never reads
/// the heap. The scan it falls back to does — a struct key's [`key_eq`] reads
/// the heap itself — so the keys are snapshotted first and the borrow released.
fn map_find_index(id: u32, key: &Value) -> Option<usize> {
    // Projected first: a struct or array key reads the heap to project, and the
    // probe below holds a borrow of it.
    let mk = map_key(key);
    let probe = HEAP.with(|h| match h.borrow().get(id as usize) {
        Some(HostObj::Map(m)) => m.probe(mk.as_ref()),
        // Not a map at all; a nil map reads as an empty one.
        _ => Probe::Answered(None),
    });
    match probe {
        Probe::Answered(hit) => hit,
        Probe::Scan => {
            let keys: Vec<Value> = HEAP.with(|h| match h.borrow().get(id as usize) {
                Some(HostObj::Map(m)) => m.iter().map(|(k, _)| k.clone()).collect(),
                _ => Vec::new(),
            });
            keys.iter().position(|k| key_eq(k, key))
        }
    }
}

/// `make([]T, n)` (2 args: kind-tag, n) or `make(map[K]V)` (1 arg: kind-tag).
/// The kind tag is a string: "slice" or "map". A slice is zero-filled with the
/// element zero value passed as the last argument.
fn b_make(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let kind = args.first().map(go_str).unwrap_or_default();
    match kind.as_str() {
        "map" => Value::Obj(heap_alloc(HostObj::Map(GoMap::default()))),
        _ => {
            let n = args.get(1).map(|v| v.to_int()).unwrap_or(0);
            let zero = args.get(2).cloned().unwrap_or(Value::Int(0));
            // `undef` is the compiler's marker for an omitted capacity.
            let c = match args.get(3) {
                None | Some(Value::Undef) => n,
                Some(v) => v.to_int(),
            };
            // Go's `makeslice` checks: a negative length is reported as such,
            // and a capacity below the length (or negative) as the capacity.
            if n < 0 {
                runtime_panic(vm, "makeslice: len out of range");
                return Value::Undef;
            }
            if c < n {
                runtime_panic(vm, "makeslice: cap out of range");
                return Value::Undef;
            }
            let (len, cap) = (n as usize, c as usize);
            // Each element gets its *own* zero value. Cloning one `Value` would
            // share a struct (or array) zero's handle across every slot, so a
            // write to `s[0].f` would appear in every element. `value_copy` is
            // the identity on a scalar zero, so the scalar case is unchanged.
            let elem_ty = args.get(4).map(go_str).unwrap_or_default();
            let fill = |k: usize| -> Vec<Value> {
                (0..k).map(|_| value_copy(zero.clone(), &elem_ty)).collect()
            };
            if cap == len {
                return Value::Obj(heap_alloc(HostObj::slice(fill(len))));
            }
            // A `cap > len` slice is a view over a longer backing array — the
            // same shape Go's slice header has, so `cap` reports the spare room
            // and an append that fits writes into it instead of reallocating.
            let backing = heap_alloc(HostObj::slice(fill(cap)));
            Value::Obj(heap_alloc(HostObj::SliceView {
                backing,
                offset: 0,
                len,
                cap,
            }))
        }
    }
}

/// `[]T{a, b, …}` — build a slice from the popped element values.
fn b_slice_lit(vm: &mut VM, argc: u8) -> Value {
    let elems = pop_args(vm, argc);
    Value::Obj(heap_alloc(HostObj::slice(elems)))
}

/// Insert a flat `k0,v0,k1,v1,…` run into `pairs`, a duplicate key overwriting
/// in place so the map keeps its first-mention order — Go's literal rule, and
/// the same one whether the run is the whole literal or a later chunk of it.
fn map_insert_all(map: &mut GoMap, flat: Vec<Value>) {
    let mut it = flat.into_iter();
    while let (Some(k), Some(v)) = (it.next(), it.next()) {
        let mk = map_key(&k);
        let at = map.find(mk.as_ref(), &k);
        map.put(at, mk, k, v);
    }
}

/// `map[K]V{k0: v0, …}` — build a map from popped `k0,v0,k1,v1,…` pairs.
fn b_map_lit(vm: &mut VM, argc: u8) -> Value {
    let flat = pop_args(vm, argc);
    if let Some(ty) = flat.iter().step_by(2).find_map(uncomparable_type) {
        runtime_panic(vm, format!("hash of unhashable type {ty}"));
        return Value::Undef;
    }
    let mut m = GoMap::default();
    map_insert_all(&mut m, flat);
    Value::Obj(heap_alloc(HostObj::Map(m)))
}

/// [`GLIT_EXTEND`] — append a further chunk of a composite literal to the
/// container the earlier chunks built, and hand the container back.
///
/// The three literal builtins each take their items as call arguments, and
/// fusevm's arity byte stops one call at 255 stack values, so a longer literal
/// arrives here in pieces. What a piece means is read off the container: slice
/// elements, `k,v` map pairs, or `name,value` struct fields.
fn b_lit_extend(vm: &mut VM, argc: u8) -> Value {
    let mut args = pop_args(vm, argc);
    if args.is_empty() {
        return Value::Undef;
    }
    let container = args.remove(0);
    let Value::Obj(id) = container else {
        return container;
    };
    // Which composite this is, read and released before anything is written:
    // a map merge calls `key_eq` and a struct field name calls `go_str`, both
    // of which read the heap themselves, and the borrow is not re-entrant.
    enum Kind {
        Slice,
        Map,
        Struct,
        Other,
    }
    let id = follow(id);
    let kind = HEAP.with(|h| match h.borrow().get(id as usize) {
        Some(HostObj::Slice { .. }) => Kind::Slice,
        Some(HostObj::Map(_)) => Kind::Map,
        Some(HostObj::Struct { .. }) => Kind::Struct,
        _ => Kind::Other,
    });
    match kind {
        Kind::Slice => HEAP.with(|h| {
            if let Some(HostObj::Slice { elems, .. }) = h.borrow_mut().get_mut(id as usize) {
                elems.append(&mut args);
            }
        }),
        Kind::Map => {
            let mut pairs = HEAP.with(|h| match h.borrow_mut().get_mut(id as usize) {
                Some(HostObj::Map(p)) => std::mem::take(p),
                _ => GoMap::default(),
            });
            map_insert_all(&mut pairs, args);
            HEAP.with(|h| {
                if let Some(HostObj::Map(slot)) = h.borrow_mut().get_mut(id as usize) {
                    *slot = pairs;
                }
            });
        }
        Kind::Struct => {
            let mut more = Vec::with_capacity(args.len() / 2);
            let mut it = args.into_iter();
            while let (Some(name), Some(val)) = (it.next(), it.next()) {
                more.push((go_str(&name), val));
            }
            HEAP.with(|h| {
                if let Some(HostObj::Struct { fields, .. }) = h.borrow_mut().get_mut(id as usize) {
                    fields.append(&mut more);
                }
            });
        }
        Kind::Other => {}
    }
    container
}

/// [`GARRAY_TAG`] — stamp the written `[N]T` on an array object, so `%T` and
/// `%#v` name the array rather than guessing a slice from its elements.
fn b_array_tag(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let ty = args.get(1).map(go_str).unwrap_or_default();
    let val = args.first().cloned().unwrap_or(Value::Undef);
    if let Value::Obj(id) = val {
        HEAP.with(|h| {
            if let Some(HostObj::Slice { arr_ty, .. }) = h.borrow_mut().get_mut(id as usize) {
                *arr_ty = Some(ty);
            }
        });
    }
    val
}

/// `x[i]` — slice index (bounds-checked) or map lookup (zero value if absent).
fn b_index_get(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let recv = args.first().cloned().unwrap_or(Value::Undef);
    let key = args.get(1).cloned().unwrap_or(Value::Undef);
    let id = match recv {
        Value::Obj(id) => id,
        // Indexing a string yields the byte at that position (Go: byte value).
        Value::Str(ref s) => {
            let i = key.to_int();
            let len = s.len();
            return match usize::try_from(i).ok().and_then(|i| s.as_bytes().get(i)) {
                Some(b) => Value::Int(*b as i64),
                None => {
                    runtime_panic(vm, index_error(i, len));
                    Value::Undef
                }
            };
        }
        // Indexing through a nil pointer to an array (`var p *[3]int; p[1]`):
        // every other nil container is a typed nil object.
        Value::Undef => {
            runtime_panic(vm, "invalid memory address or nil pointer dereference");
            return Value::Undef;
        }
        _ => {
            ffi_fault(vm, "go-rs: invalid index of nil".to_string());
            return Value::Undef;
        }
    };
    // A slice or sub-slice view: index into its backing (bounds-checked).
    if let Some((_, _, len)) = slice_backing(id) {
        let i = key.to_int();
        return match usize::try_from(i).ok().filter(|&i| i < len) {
            Some(i) => slice_get(id, i).unwrap_or(Value::Undef),
            None => {
                runtime_panic(vm, index_error(i, len));
                Value::Undef
            }
        };
    }
    // A nil map reads like an empty one (every key is absent, yielding the
    // value type's zero); only writing to it is a fault.
    let is_map = HEAP.with(|h| {
        matches!(
            h.borrow().get(id as usize),
            Some(HostObj::Map(_))
                | Some(HostObj::Nil {
                    kind: NilKind::Map,
                    ..
                })
        )
    });
    if !is_map {
        ffi_fault(vm, "go-rs: invalid index target".to_string());
        return Value::Undef;
    }
    match map_find_index(id, &key) {
        Some(i) => HEAP.with(|h| match h.borrow().get(id as usize) {
            Some(HostObj::Map(m)) => m[i].1.clone(),
            _ => Value::Undef,
        }),
        // Go returns the value type's zero for a missing key. The map does not
        // carry its value type, so the compiler passes that zero as a third
        // argument wherever the receiver is statically a map; without one, the
        // integer `0` stands, which is right for the numeric case.
        None => args.get(2).cloned().unwrap_or(Value::Int(0)),
    }
}

/// `append(base, xs...)` — every element of each spread operand, appended to
/// `base` exactly as [`b_append`] appends listed elements: in place when
/// `base` has the capacity (so `append(s[:i], s[i+1:]...)` deletes from `s`'s
/// own backing array, as Go's does), reallocating when it does not. The spread
/// elements are collected before anything is written, which is Go's `memmove`
/// answer when the two overlap.
fn b_append_spread(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    // Argument 0 is the compiler's answer to "is the element type a Go *value*
    // type, and if so which?", from the static type of the spread operand —
    // empty when it is a reference type. Deciding it here instead, by looking at
    // what the elements happen to be, would copy a `[]*T`'s pointers and share a
    // `[][2]int`'s arrays; Go does the opposite of both.
    let elem_ty = args.first().map(go_str).unwrap_or_default();
    let mut out: Vec<Value> = Vec::new();
    let mut extend_from = |v: &Value| {
        // `append(b, s...)` where `s` is a *string* is Go's one non-slice
        // spread: it appends the string's bytes to a `[]byte`. Without this the
        // operand matched nothing and the append silently returned `b`.
        if let Value::Str(s) = v {
            out.extend(s.as_bytes().iter().map(|b| Value::Int(*b as i64)));
            return;
        }
        if let Value::Obj(id) = v {
            if let Some((_, _, len)) = slice_backing(*id) {
                for i in 0..len {
                    if let Some(e) = slice_get(*id, i) {
                        // `append(dst, src...)` copies each element of `src`, so a
                        // value element in the result is independent of `src`'s.
                        out.push(if elem_ty.is_empty() {
                            e
                        } else {
                            value_copy(e, &elem_ty)
                        });
                    }
                }
            }
        }
    };
    // Argument 1 is the base slice; the rest are the spread operands (normally
    // exactly one).
    for a in args.iter().skip(2) {
        extend_from(a);
    }
    let base = args.get(1).cloned().unwrap_or(Value::Undef);
    append_values(vm, base, out)
}

/// `[map, key]` → `[value, present]` for the comma-ok map lookup `v, ok := m[k]`.
fn b_map_get2(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let recv = args.first().cloned().unwrap_or(Value::Undef);
    let key = args.get(1).cloned().unwrap_or(Value::Undef);
    // The value a missing key yields — the value type's zero, which only the
    // compiler knows and passes as a third argument. See [`b_index_get`].
    let absent = args.get(2).cloned().unwrap_or(Value::Int(0));
    let (val, present) = match recv {
        Value::Obj(id) => match map_find_index(id, &key) {
            Some(i) => HEAP.with(|h| match h.borrow().get(id as usize) {
                Some(HostObj::Map(m)) => (m[i].1.clone(), true),
                _ => (absent.clone(), false),
            }),
            None => (absent, false),
        },
        _ => (absent, false),
    };
    Value::Obj(heap_alloc(HostObj::slice(vec![val, Value::bool(present)])))
}

/// `x[i] = v` — slice element write (bounds-checked) or map insert. Returns `v`.
fn b_index_set(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let recv = args.first().cloned().unwrap_or(Value::Undef);
    let key = args.get(1).cloned().unwrap_or(Value::Undef);
    let val = args.get(2).cloned().unwrap_or(Value::Undef);
    let id = match recv {
        Value::Obj(id) => id,
        // `p[i] = v` through a nil pointer to an array.
        Value::Undef => {
            runtime_panic(vm, "invalid memory address or nil pointer dereference");
            return Value::Undef;
        }
        _ => {
            ffi_fault(vm, "go-rs: assignment to entry in nil".to_string());
            return Value::Undef;
        }
    };
    // A slice or sub-slice view: write through the backing array at `offset+i`.
    if let Some((backing, offset, len)) = slice_backing(id) {
        let i = key.to_int();
        let err = match usize::try_from(i).ok().filter(|&i| i < len) {
            Some(i) => HEAP.with(|h| {
                if let Some(HostObj::Slice { elems: a, .. }) =
                    h.borrow_mut().get_mut(backing as usize)
                {
                    a[offset + i] = val.clone();
                }
                None::<String>
            }),
            None => Some(index_error(i, len)),
        };
        return match err {
            None => val,
            Some(msg) => {
                runtime_panic(vm, msg);
                Value::Undef
            }
        };
    }
    // Go's nil map is readable but not writable.
    if nil_kind(&recv) == Some(NilKind::Map) {
        plain_panic(vm, "assignment to entry in nil map".to_string());
        return Value::Undef;
    }
    // A key in an interface may have a type with no hash.
    if let Some(ty) = uncomparable_type(&key) {
        runtime_panic(vm, format!("hash of unhashable type {ty}"));
        return Value::Undef;
    }
    // Find an existing key (by value) without holding the borrow across key_eq,
    // then insert/overwrite under a fresh mutable borrow.
    let existing = map_find_index(id, &key);
    let mk = map_key(&key);
    let err = HEAP.with(|h| {
        let mut h = h.borrow_mut();
        match h.get_mut(id as usize) {
            Some(HostObj::Map(m)) => {
                m.put(existing, mk, key.clone(), val.clone());
                None
            }
            _ => Some("go-rs: invalid assignment target".to_string()),
        }
    });
    match err {
        None => val,
        Some(msg) => {
            // A Go runtime fault (index OOB) is recoverable; an internal type
            // error keeps its `go-rs:` prefix and aborts.
            if msg.starts_with("go-rs:") {
                ffi_fault(vm, msg);
            } else {
                runtime_panic(vm, msg);
            }
            Value::Undef
        }
    }
}

/// `len(x)` — slice/map element count or string byte length.
fn b_len(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    match args.first() {
        Some(Value::Str(s)) => Value::Int(s.len() as i64),
        Some(Value::Obj(id)) => {
            if let Some((_, _, len)) = slice_backing(*id) {
                return Value::Int(len as i64);
            }
            HEAP.with(|h| match h.borrow().get(*id as usize) {
                Some(HostObj::Map(m)) => Value::Int(m.len() as i64),
                _ => Value::Int(0),
            })
        }
        _ => Value::Int(0),
    }
}

/// `cap(x)` — a slice's capacity: normally the room left in its backing array
/// (a sub-slice can grow into it without reallocating, like Go), or the smaller
/// bound a three-index slice `s[lo:hi:max]` recorded.
fn b_cap(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    match args.first() {
        Some(Value::Str(s)) => Value::Int(s.len() as i64),
        Some(Value::Obj(id)) => Value::Int(slice_cap(*id).unwrap_or(0) as i64),
        _ => Value::Int(0),
    }
}

/// Go's `runtime.nextslicecap`: the capacity a slice grows to when an append
/// pushes its length to `new_len` past a capacity of `old_cap`.
///
/// Port of `runtime/slice.go`:
///
/// ```text
/// newcap := oldCap
/// doublecap := newcap + newcap
/// if newLen > doublecap { return newLen }
/// const threshold = 256
/// if oldCap < threshold { return doublecap }
/// for { newcap += (newcap + 3*threshold) >> 2; if newcap >= newLen { break } }
/// return newcap
/// ```
///
/// Go then rounds the byte size up to a malloc size class, which go-rs does not
/// model (it has no sized allocator), so `cap` can read low for an append that
/// grows by more than double into a non-size-class length.
fn next_slice_cap(new_len: usize, old_cap: usize) -> usize {
    let doublecap = old_cap.saturating_mul(2);
    if new_len > doublecap {
        return new_len;
    }
    const THRESHOLD: usize = 256;
    if old_cap < THRESHOLD {
        return doublecap;
    }
    let mut newcap = old_cap;
    loop {
        newcap += (newcap + 3 * THRESHOLD) >> 2;
        if newcap >= new_len {
            return newcap;
        }
    }
}

/// Grow `elems` into a fresh backing array sized by [`next_slice_cap`] and
/// return a view of the live prefix — the reallocating half of Go's
/// `growslice`. The spare room is zero-filled with the slice's own element
/// shape so later appends have somewhere to land.
fn grow_slice(elems: Vec<Value>, old_cap: usize, info: i64) -> Value {
    let new_len = elems.len();
    let (size, on_stack, has_ptrs) = ((info >> 2).max(0) as usize, info & 2 != 0, info & 1 != 0);
    // An append to an empty slice that stays in its frame, and whose elements
    // fit, lands in a 32-byte buffer on the stack: the buffer's capacity, and
    // no allocation. One that does not fit goes to `growslice` from the empty
    // slice as usual.
    if on_stack && old_cap == 0 && size > 0 && new_len * size <= 32 {
        let cap = 32 / size;
        return finish_grow(elems, new_len, cap);
    }
    let mut cap = next_slice_cap(new_len, old_cap);
    // `growslice` then rounds the new array's byte size up to the allocator's
    // block size, and the capacity is what fits in that block.
    if let Some(c) = round_up_size(cap * size, !has_ptrs).checked_div(size) {
        cap = c;
    }
    finish_grow(elems, new_len, cap)
}

/// The grown slice: `elems` zero-extended to `cap`, viewed at `new_len`.
fn finish_grow(elems: Vec<Value>, new_len: usize, cap: usize) -> Value {
    // Go zeroes the tail of the new array; go-rs has no element type here, so
    // the filler is the untyped zero. It is never readable through the returned
    // slice (indices past `len` are out of bounds) — only a later append or a
    // re-slice within `cap` can reach it, and both overwrite it first.
    let mut backing = elems;
    backing.resize(cap, Value::Int(0));
    let id = heap_alloc(HostObj::slice(backing));
    Value::Obj(heap_alloc(HostObj::SliceView {
        backing: id,
        offset: 0,
        len: new_len,
        cap,
    }))
}

/// `append(s, elems...)` — return a slice with `elems` appended, growing the
/// backing array per Go's `growslice` when the capacity is exhausted.
/// A nil slice (non-handle) is treated as empty, so `append(nil, x)` allocates.
fn b_append(vm: &mut VM, argc: u8) -> Value {
    let mut args = pop_args(vm, argc);
    if args.is_empty() {
        return Value::Undef;
    }
    let recv = args.remove(0);
    append_values(vm, recv, args)
}

/// Append `args` to the slice `recv` — the shared body of [`b_append`] and
/// [`b_append_spread`].
fn append_values(vm: &mut VM, recv: Value, args: Vec<Value>) -> Value {
    // The element-size hint is for this append alone, however it ends.
    let info = APPEND_SIZE.with(|c| c.replace(0));
    match recv {
        Value::Obj(id) => {
            // `append(*p, x)` hands over the pointer, not the slice it addresses.
            let id = follow(id);
            // Nothing to append: Go returns the slice itself — a nil slice
            // stays nil, and the result shares the operand's backing.
            if args.is_empty() {
                return Value::Obj(id);
            }
            // Appending to a sub-slice view reallocates into a fresh slice (its
            // own backing), so it never clobbers the parent's elements.
            let is_view = HEAP
                .with(|h| matches!(h.borrow().get(id as usize), Some(HostObj::SliceView { .. })));
            if is_view {
                let (backing, offset, len) = match slice_backing(id) {
                    Some(t) => t,
                    None => return Value::Obj(heap_alloc(HostObj::slice(args))),
                };
                let new_len = len + args.len();
                // Go semantics: if the view has spare capacity, the new elements
                // are written *in place* (clobbering the parent's data there);
                // exhausting the capacity forces a reallocation into a fresh,
                // independent slice. A three-index view's capacity stops short of
                // the backing's end, which is exactly what makes `s[a:b:b]`
                // guarantee the next append cannot clobber the parent.
                let cap = slice_cap(id).unwrap_or(0);
                if new_len <= cap {
                    HEAP.with(|h| {
                        if let Some(HostObj::Slice { elems: a, .. }) =
                            h.borrow_mut().get_mut(backing as usize)
                        {
                            for (k, v) in args.into_iter().enumerate() {
                                a[offset + len + k] = v;
                            }
                        }
                    });
                    return Value::Obj(heap_alloc(HostObj::SliceView {
                        backing,
                        offset,
                        len: new_len,
                        cap,
                    }));
                }
                let mut out = HEAP.with(|h| match h.borrow().get(backing as usize) {
                    Some(HostObj::Slice { elems: a, .. }) => a[offset..offset + len].to_vec(),
                    _ => Vec::new(),
                });
                out = moved_elems(out);
                out.extend(args);
                return grow_slice(out, cap, info);
            }
            // A plain slice is its own backing with `cap == len`, so every append
            // reallocates — as it does in Go, which is why `b := append(a, x)`
            // does not alias `a`. The new backing carries Go's growth headroom,
            // so the following appends land in place and `cap` doubles the way
            // Go's does.
            let existing = HEAP.with(|h| match h.borrow().get(id as usize) {
                Some(HostObj::Slice { elems: a, .. }) => Some(a.clone()),
                // `append` to a nil slice allocates, exactly as Go's does.
                Some(HostObj::Nil {
                    kind: NilKind::Slice,
                    ..
                }) => Some(Vec::new()),
                _ => None,
            });
            if let Some(out) = existing {
                let old_cap = out.len();
                let mut out = moved_elems(out);
                out.extend(args);
                return grow_slice(out, old_cap, info);
            }
            {
                ffi_fault(
                    vm,
                    "go-rs: first argument to append must be a slice".to_string(),
                );
                Value::Undef
            }
        }
        _ => Value::Obj(heap_alloc(HostObj::slice(args))),
    }
}

/// The elements of an outgrown backing array, as they land in the new one.
///
/// Go's `growslice` copies the old array, so a struct or array element of the
/// grown slice is a value of its own: writing `ys[0].N` after `ys :=
/// append(xs, v)` reallocated leaves `xs[0]` alone. A pointer, slice, map or
/// scalar element is the same value either way. An array element is recognised
/// by its `[N]T` stamp, a value struct by [`struct_bind`].
fn moved_elems(elems: Vec<Value>) -> Vec<Value> {
    elems
        .into_iter()
        .map(|e| {
            let arr_ty = match &e {
                Value::Obj(id) => HEAP.with(|h| match h.borrow().get(*id as usize) {
                    Some(HostObj::Slice {
                        arr_ty: Some(t), ..
                    }) => Some(t.clone()),
                    _ => None,
                }),
                _ => None,
            };
            match arr_ty {
                Some(t) => value_copy(e, &t),
                None => struct_bind(e),
            }
        })
        .collect()
}

/// `delete(m, k)` — remove key `k` from map `m` (no-op if absent).
fn b_delete(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let recv = args.first().cloned().unwrap_or(Value::Undef);
    let key = args.get(1).cloned().unwrap_or(Value::Undef);
    if let Value::Obj(id) = recv {
        // Locate the key (by value) before taking the mutable borrow, so a
        // struct-key `key_eq` doesn't re-enter the heap.
        if let Some(i) = map_find_index(id, &key) {
            HEAP.with(|h| {
                if let Some(HostObj::Map(m)) = h.borrow_mut().get_mut(id as usize) {
                    m.remove(i);
                }
            });
        }
    }
    Value::Undef
}

/// `T{f0: v0, …}` — build a struct (stack: typeName, f0name, f0val, …).
fn b_struct_new(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let type_name = args.first().map(go_str).unwrap_or_default();
    let mut fields = Vec::new();
    let mut it = args.into_iter().skip(1);
    while let (Some(name), Some(val)) = (it.next(), it.next()) {
        fields.push((go_str(&name), val));
    }
    Value::Obj(heap_alloc(HostObj::Struct {
        type_name,
        fields,
        by_ref: false,
    }))
}

/// A host-built error value: the same `&$errorString{s: …}` shape `fmt.Errorf`
/// builds and `errors.New` returns, so `fmt` renders it through the synthesized
/// `Error()` method and `err != nil` and `err == err` behave like any other Go
/// error. `strconv`'s `ErrSyntax` / `ErrRange` sentinels are these; the
/// `*strconv.NumError` wrapping them is [`stdlib::num_error`].
pub(crate) fn make_error(msg: String) -> Value {
    Value::Obj(heap_alloc(HostObj::Struct {
        type_name: "$errorString".to_string(),
        fields: vec![("s".to_string(), Value::str(msg))],
        by_ref: true,
    }))
}

/// [`GMAP_KEYS`].
fn b_map_keys(vm: &mut VM, argc: u8) -> Value {
    let m = pop_args(vm, argc)
        .into_iter()
        .next()
        .unwrap_or(Value::Undef);
    let keys = map_pairs(&m)
        .unwrap_or_default()
        .into_iter()
        .map(|(k, _)| k);
    Value::Obj(heap_alloc(HostObj::slice(keys.collect())))
}

/// [`GMAP_VALS`].
fn b_map_vals(vm: &mut VM, argc: u8) -> Value {
    let m = pop_args(vm, argc)
        .into_iter()
        .next()
        .unwrap_or(Value::Undef);
    let vals = map_pairs(&m)
        .unwrap_or_default()
        .into_iter()
        .map(|(_, v)| v);
    Value::Obj(heap_alloc(HostObj::slice(vals.collect())))
}

/// [`GMAP_SHOWN`]. A nil map is handed back as it is: it prints `map[]`
/// whatever its types' methods, and only the nil object knows its `%#v`.
fn b_map_shown(vm: &mut VM, argc: u8) -> Value {
    let mut args = pop_args(vm, argc).into_iter();
    let m = args.next().unwrap_or(Value::Undef);
    let keys = args
        .next()
        .and_then(|k| slice_elems(&k))
        .unwrap_or_default();
    let vals = args
        .next()
        .and_then(|v| slice_elems(&v))
        .unwrap_or_default();
    let Some(pairs) = map_pairs(&m) else { return m };
    let pairs = pairs
        .into_iter()
        .zip(keys.into_iter().zip(vals))
        .map(|((k, _), (sk, sv))| (k, sk, sv))
        .collect();
    let ty = go_type_name(&m);
    Value::Obj(heap_alloc(HostObj::MapShown { pairs, ty }))
}

/// [`GSTRUCT_WITH`]. The copy is for `fmt` alone — the program never holds it —
/// and a pointer operand yields a pointer copy, so it still prints behind `&`.
fn b_struct_with(vm: &mut VM, argc: u8) -> Value {
    let mut args = pop_args(vm, argc).into_iter();
    let s = args.next().unwrap_or(Value::Undef);
    let Value::Obj(id) = &s else { return s };
    let snapshot = HEAP.with(|h| match h.borrow().get(follow(*id) as usize) {
        Some(HostObj::Struct {
            type_name, fields, ..
        }) => Some((type_name.clone(), fields.clone())),
        _ => None,
    });
    let Some((type_name, mut fields)) = snapshot else {
        return s;
    };
    while let (Some(name), Some(v)) = (args.next(), args.next()) {
        let name = go_str(&name);
        if let Some(slot) = fields.iter_mut().find(|(n, _)| *n == name) {
            slot.1 = v;
        }
    }
    Value::Obj(heap_alloc(HostObj::Struct {
        type_name,
        fields,
        by_ref: ptr_identity(&s).is_some(),
    }))
}

/// `[value]` → the same handle, marked as a pointer. Emitted for `&T{…}` and
/// `new(T)`, whose results Go compares by address rather than field by field.
fn b_ptr_mark(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.first().cloned().unwrap_or(Value::Undef);
    if let Value::Obj(id) = v {
        HEAP.with(|h| {
            if let Some(HostObj::Struct { by_ref, .. }) = h.borrow_mut().get_mut(id as usize) {
                *by_ref = true;
            }
        });
    }
    v
}

/// Resolve a handle through any [`HostObj::Ptr`] indirection to the object it
/// points at. Every reader that wants the *pointed-to* struct goes through this;
/// the two that must not are [`struct_bind`], which has to hand a pointer back
/// unchanged, and pointer equality, which compares the target rather than
/// reading it.
///
/// The bound terminates a `**T` chain and a cycle alike; nothing in go-rs builds
/// either, so it is a guard rather than a limit.
fn follow(id: u32) -> u32 {
    let mut cur = id;
    for _ in 0..16 {
        match pointee_id(cur) {
            Some(t) => cur = t,
            None => break,
        }
    }
    cur
}

/// The object a pointer object addresses: a [`HostObj::Ptr`]'s target, or the
/// slice or map held by the variable, field or element a `*[]T` / `*map[K]V`
/// refers to. `None` for any other handle, a pointer to a scalar or a `**T`
/// included.
fn pointee_id(id: u32) -> Option<u32> {
    let target = HEAP.with(|h| match h.borrow().get(id as usize) {
        Some(HostObj::Ptr { target }) => Some(Ok(*target)),
        Some(HostObj::Cell(_) | HostObj::FieldRef { .. } | HostObj::ElemRef { .. }) => {
            Some(Err(()))
        }
        _ => None,
    })?;
    if let Ok(target) = target {
        return Some(target);
    }
    let Some(Value::Obj(held)) = scalar_ref_get(id) else {
        return None;
    };
    HEAP.with(|h| {
        matches!(
            h.borrow().get(held as usize),
            Some(HostObj::Slice { .. } | HostObj::SliceView { .. } | HostObj::Map(_))
                | Some(HostObj::Nil {
                    kind: NilKind::Slice | NilKind::Map,
                    ..
                })
        )
        .then_some(held)
    })
}

/// The identity Go's `==` compares two pointers by: a [`HostObj::Ptr`]'s target
/// (so two `&x` of one variable are equal and `&x` / `&y` are not), or a
/// `by_ref` handle itself (so two `&T{…}` are distinct). `None` for anything
/// that is not a pointer.
fn ptr_identity(v: &Value) -> Option<u32> {
    let Value::Obj(id) = v else { return None };
    HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::Ptr { target }) => Some(*target),
        Some(HostObj::Struct { by_ref: true, .. }) => Some(*id),
        // A pointer to a scalar variable, field or element is its own handle.
        Some(HostObj::Cell(_) | HostObj::FieldRef { .. } | HostObj::ElemRef { .. }) => Some(*id),
        _ => None,
    })
}

/// Whether `v` is a handle Go would compare by address (a `&T{…}` pointer).
fn is_ptr(v: &Value) -> bool {
    ptr_identity(v).is_some()
}

/// Go's `==` on two values go-rs holds as heap handles. A pointer compares by
/// address — here, by handle — so two separately allocated errors with the same
/// message are distinct; anything else falls back to the caller's structural
/// comparison. `None` when neither side is a pointer.
pub(crate) fn ptr_eq(a: &Value, b: &Value) -> Option<bool> {
    if !is_ptr(a) && !is_ptr(b) {
        return None;
    }
    Some(match (ptr_identity(a), ptr_identity(b)) {
        // Both are pointers: equal exactly when they address the same object.
        (Some(x), Some(y)) => x == y,
        // One is; a pointer never equals a non-pointer.
        _ => false,
    })
}

/// Go's `==` on two interface operands: dynamic type first, value second.
///
/// The type half is `go_type_name`, which is what `%T` prints — so a `pt` and
/// a `qt` with the same field are different types and unequal, and an interface
/// holding a nil *slice* is a `[]int` rather than a `<nil>` and so is not equal
/// to the untyped `nil` (Go's non-nil-interface-holding-nil rule falls out of
/// this rather than needing a case of its own).
///
/// The value half runs only once the types agree, so it never has to reconcile
/// two representations. A pointer compares by handle, the scalars by value, and
/// anything left — two structs of the same type, two strings — structurally,
/// which is the comparison the ordinary `==` path already performed. `Float` is
/// compared as `f64` rather than through the rendered string so that Go's
/// `NaN != NaN` survives.
///
/// Two interfaces holding a *slice*, *map* or *func* panic in Go ("comparing
/// uncomparable type []int"); go-rs answers structurally instead, which is
/// unchanged by this and not a case this function adds.
pub fn iface_eq(a: &Value, b: &Value) -> bool {
    if go_type_name(a) != go_type_name(b) {
        return false;
    }
    // Same dynamic type: two boxed defined values compare by what they hold.
    let (a, b) = (&raw_value(a), &raw_value(b));
    if let Some(same) = ptr_eq(a, b) {
        return same;
    }
    match (a, b) {
        (Value::Undef, Value::Undef) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Float(x), Value::Float(y)) => x == y,
        _ => go_str(a) == go_str(b),
    }
}

/// [`GIFACE_EQ`] — `[a, b, ne]` → the interface comparison, negated when `ne`.
fn b_iface_eq(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let a = args.first().cloned().unwrap_or(Value::Undef);
    let b = args.get(1).cloned().unwrap_or(Value::Undef);
    let ne = args.get(2).map(|v| v.to_int() != 0).unwrap_or(false);
    // Only an identical dynamic type is compared at all, and one with no `==`
    // panics (runtime/alg.go `efaceeq`).
    if let Some(ty) = uncomparable_type(&a) {
        if go_type_name(&a) == go_type_name(&b) {
            runtime_panic(vm, format!("comparing uncomparable type {ty}"));
            return Value::Undef;
        }
    }
    Value::bool(iface_eq(&a, &b) != ne)
}

/// Whether the written type `ty` has no `==`: a slice, map or func, or an array
/// or struct holding one. (An interface may hold one; that is found by value.)
fn type_uncomparable(ty: &str) -> bool {
    let under = underlying_ty(ty);
    if under.starts_with("[]") || under.starts_with("map[") || under.starts_with("func") {
        return true;
    }
    if under.starts_with('[') {
        return elem_ty_spelling(&under).is_some_and(|e| type_uncomparable(&e));
    }
    let fields = STRUCT_FIELD_TYPES.with(|t| t.borrow().get(under.as_str()).cloned());
    fields.is_some_and(|fs| fs.iter().any(|(_, t)| type_uncomparable(t)))
}

/// The name of the type that makes the interface value `v` uncomparable, or
/// `None` when `==` and map hashing are defined on it.
fn uncomparable_type(v: &Value) -> Option<String> {
    let Value::Obj(_) = v else { return None };
    let name = go_type_name(v);
    if name.starts_with('*') || name.starts_with("chan ") {
        return None;
    }
    if name.starts_with("[]") || name.starts_with("map[") || name.starts_with("func(") {
        return Some(name);
    }
    let raw = raw_value(v);
    let written = match v {
        Value::Obj(id) => HEAP.with(|h| match h.borrow().get(*id as usize) {
            Some(HostObj::Named { ty, .. }) => Some(ty.clone()),
            Some(HostObj::Struct { type_name, .. }) => Some(type_name.clone()),
            _ => None,
        }),
        _ => None,
    };
    if written.is_some_and(|t| !t.starts_with('*') && type_uncomparable(&t)) {
        return Some(name);
    }
    struct_fields_of(&raw)?
        .iter()
        .find_map(|(_, f)| uncomparable_type(f))
}

/// `s.field` read on a struct.
fn b_field_get(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let recv = args.first().cloned().unwrap_or(Value::Undef);
    let name = args.get(1).map(go_str).unwrap_or_default();
    let id = match recv {
        Value::Obj(id) => id,
        _ => {
            runtime_panic(vm, "invalid memory address or nil pointer dereference");
            return Value::Undef;
        }
    };
    let id = follow(id);
    HEAP.with(|h| {
        let h = h.borrow();
        match h.get(id as usize) {
            Some(HostObj::Struct { fields, .. }) => {
                if let Some((_, v)) = fields.iter().find(|(f, _)| *f == name) {
                    return v.clone();
                }
                // Not a direct field — try an embedded one (Go field promotion).
                match embedded_field_owner(&h, id, &name) {
                    Some(owner) => match h.get(owner as usize) {
                        Some(HostObj::Struct { fields, .. }) => fields
                            .iter()
                            .find(|(f, _)| *f == name)
                            .map(|(_, v)| v.clone())
                            .unwrap_or(Value::Undef),
                        _ => Value::Undef,
                    },
                    None => Value::Undef,
                }
            }
            _ => {
                ffi_fault(vm, format!("go-rs: no field `{name}`"));
                Value::Undef
            }
        }
    })
}

/// Follow [`HostObj::Ptr`] links from `id` within `heap` to the object they end at.
fn deref_in(heap: &[HostObj], mut id: u32) -> u32 {
    while let Some(HostObj::Ptr { target }) = heap.get(id as usize) {
        id = *target;
    }
    id
}

/// The field name Go gives an embedded field of struct type `type_name`: the
/// unqualified type name, without type arguments — `Inst` for the linker's
/// `regexp/syntax.Inst`, `Base` for `Base[int]`.
fn embedded_field_name(type_name: &str) -> &str {
    let bare = type_name.split('[').next().unwrap_or(type_name);
    crate::ast::instance_base(bare.rsplit('.').next().unwrap_or(bare))
}

/// Find the struct that declares `name` through `root`'s embedded fields, and
/// return its heap id. An embedded field is one whose field name equals the
/// type name of the struct it holds, unqualified ([`embedded_field_name`]) —
/// exactly how the parser records `struct { Base }` and `struct { pkg.Base }`.
/// The search is breadth-first so the shallowest depth wins, matching Go's
/// promotion rule.
fn embedded_field_owner(heap: &[HostObj], root: u32, name: &str) -> Option<u32> {
    let mut frontier = vec![root];
    // Embedding is acyclic in Go (a struct cannot embed itself by value), so
    // the walk terminates on the type graph's depth.
    for _ in 0..16 {
        let mut next = Vec::new();
        for id in frontier {
            let Some(HostObj::Struct { fields, .. }) = heap.get(id as usize) else {
                continue;
            };
            for (fname, fval) in fields {
                let Value::Obj(inner) = fval else { continue };
                // An embedded `*T` holds a pointer object; look through it.
                let inner = &deref_in(heap, *inner);
                let Some(HostObj::Struct {
                    type_name,
                    fields: inner_fields,
                    ..
                }) = heap.get(*inner as usize)
                else {
                    continue;
                };
                if fname != embedded_field_name(type_name) {
                    continue; // a named field, not an embedded one
                }
                if inner_fields.iter().any(|(f, _)| f == name) {
                    return Some(*inner);
                }
                next.push(*inner);
            }
        }
        if next.is_empty() {
            return None;
        }
        frontier = next;
    }
    None
}

/// `s.field = v` write on a struct. Returns `v`.
fn b_field_set(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let recv = args.first().cloned().unwrap_or(Value::Undef);
    let name = args.get(1).map(go_str).unwrap_or_default();
    let val = args.get(2).cloned().unwrap_or(Value::Undef);
    let id = match recv {
        Value::Obj(id) => id,
        _ => {
            runtime_panic(vm, "invalid memory address or nil pointer dereference");
            return Value::Undef;
        }
    };
    // Resolved before the mutable borrow: `follow` takes a shared one.
    let id = follow(id);
    let ok = HEAP.with(|h| {
        let mut h = h.borrow_mut();
        // A write to a promoted field lands on the embedded struct that owns
        // it, not as a new field on the outer one.
        let target = match h.get(id as usize) {
            Some(HostObj::Struct { fields, .. }) if !fields.iter().any(|(f, _)| *f == name) => {
                embedded_field_owner(&h, id, &name).unwrap_or(id)
            }
            _ => id,
        };
        match h.get_mut(target as usize) {
            Some(HostObj::Struct { fields, .. }) => {
                if let Some(slot) = fields.iter_mut().find(|(f, _)| *f == name) {
                    slot.1 = val.clone();
                } else {
                    fields.push((name.clone(), val.clone()));
                }
                true
            }
            _ => false,
        }
    });
    if ok {
        val
    } else {
        ffi_fault(vm, format!("go-rs: cannot assign field `{name}`"));
        Value::Undef
    }
}

/// Copy a struct value (Go value semantics). Non-struct values pass through
/// unchanged (slices/maps are reference types and must NOT be copied).
fn b_struct_copy(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    struct_copy(args.first().cloned().unwrap_or(Value::Undef))
}

/// Two slices overlap when they view the same backing array and their
/// `[offset, offset+len)` ranges intersect — what Go's `slices.overlaps`
/// computes from element addresses. An empty slice overlaps nothing.
fn b_slice_overlap(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let view = |v: Option<&Value>| match v {
        Some(Value::Obj(id)) => slice_backing(*id),
        _ => None,
    };
    let overlap = match (view(args.first()), view(args.get(1))) {
        (Some((ba, oa, la)), Some((bb, ob, lb))) => {
            la > 0 && lb > 0 && ba == bb && oa < ob + lb && ob < oa + la
        }
        _ => false,
    };
    Value::Bool(overlap)
}

/// The bytes of a `[]byte` (or a `string`) argument, as the syscall that
/// writes them sees them.
fn byte_arg(v: Option<&Value>) -> Vec<u8> {
    match v {
        Some(Value::Obj(id)) => {
            let len = slice_backing(*id).map(|(_, _, l)| l).unwrap_or(0);
            (0..len)
                .filter_map(|i| slice_get(*id, i))
                .map(|b| b.to_int() as u8)
                .collect()
        }
        Some(v) => go_str(v).into_bytes(),
        None => Vec::new(),
    }
}

/// A path argument as the C string the syscall takes. Go refuses a name with
/// a NUL byte (`EINVAL`) before making the call; `None` is that refusal.
fn path_arg(v: Option<&Value>) -> Option<std::ffi::CString> {
    std::ffi::CString::new(v.map(go_str).unwrap_or_default()).ok()
}

/// The calling thread's `errno` after a failed syscall.
fn last_errno() -> i64 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO) as i64
}

/// `os.writeFd(fd, p)` — one `write(2)` of `p` (a `[]byte` or a `string`):
/// the count written, or the negated errno. Descriptor 1 goes through
/// [`crate::stdio::write_stdout`] and 2 through the process's stderr handle,
/// each flushed at once, so a write to `os.Stdout` interleaves with
/// `fmt.Println` in the order the program made them.
fn b_write_fd(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let bytes = byte_arg(args.get(1));
    let fd = args.first().map(|v| v.to_int()).unwrap_or(1);
    let status = |r: std::io::Result<()>| match r {
        Ok(()) => bytes.len() as i64,
        Err(e) => -(e.raw_os_error().unwrap_or(libc::EIO) as i64),
    };
    let n = match fd {
        1 => status(crate::stdio::write_stdout(&bytes).and_then(|_| crate::stdio::flush_stdout())),
        2 => {
            use std::io::Write as _;
            let mut err = std::io::stderr();
            status(err.write_all(&bytes).and_then(|_| err.flush()))
        }
        _ => {
            // SAFETY: `bytes` outlives the call and its length is passed with it.
            let n = unsafe { libc::write(fd as i32, bytes.as_ptr().cast(), bytes.len()) };
            match n < 0 {
                true => -last_errno(),
                false => n as i64,
            }
        }
    };
    Value::Int(n)
}

/// `os.readFd(fd, p)` — one `read(2)` into `p`: the count read (0 at end of
/// file), or the negated errno. A short read is returned as is and the caller
/// (`bufio`, `io.ReadAll`, `os.ReadFile`) asks again. Descriptor 0 reads
/// through [`crate::stdio::read_stdin`].
fn b_read_fd(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let Some(Value::Obj(dst)) = args.get(1).cloned() else {
        return Value::Int(0);
    };
    let want = slice_backing(dst).map(|(_, _, l)| l).unwrap_or(0);
    let mut buf = vec![0u8; want];
    let n = match args.first().map(|v| v.to_int()).unwrap_or(0) {
        0 => match crate::stdio::read_stdin(&mut buf) {
            Ok(n) => n as i64,
            Err(e) => -(e.raw_os_error().unwrap_or(libc::EIO) as i64),
        },
        fd => {
            // SAFETY: `buf` is `want` bytes long and outlives the call.
            let n = unsafe { libc::read(fd as i32, buf.as_mut_ptr().cast(), want) };
            match n < 0 {
                true => -last_errno(),
                false => n as i64,
            }
        }
    };
    for (i, &b) in buf.iter().take(n.max(0) as usize).enumerate() {
        slice_set(dst, i, Value::Int(b as i64));
    }
    Value::Int(n)
}

/// `os.openFd(name, flag, perm)` — `open(2)` with Go's `O_*` flag bits (the
/// platform's own, see [`b_sys_const`]) plus `O_CLOEXEC`, as Go's `os` always
/// adds it: the new descriptor, or the negated errno.
fn b_open_fd(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let Some(path) = path_arg(args.first()) else {
        return Value::Int(-(libc::EINVAL as i64));
    };
    let flag = args.get(1).map(|v| v.to_int()).unwrap_or(0) as i32;
    let perm = args.get(2).map(|v| v.to_int()).unwrap_or(0) as libc::c_uint;
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    let fd = unsafe { libc::open(path.as_ptr(), flag | libc::O_CLOEXEC, perm) };
    Value::Int(match fd < 0 {
        true => -last_errno(),
        false => fd as i64,
    })
}

/// `os.closeFd(fd)` — `close(2)`: 0, or the errno.
fn b_close_fd(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let fd = args.first().map(|v| v.to_int()).unwrap_or(-1) as i32;
    // SAFETY: closing a descriptor number has no memory effects.
    let rc = unsafe { libc::close(fd) };
    Value::Int(if rc < 0 { last_errno() } else { 0 })
}

/// `os.fdSize(fd)` — the size `fstat(2)` reports, or -1 when it fails; what
/// `os.ReadFile` sizes its first buffer from (Go's `f.Stat().Size()`).
fn b_fd_size(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let fd = args.first().map(|v| v.to_int()).unwrap_or(-1) as i32;
    // SAFETY: `st` is a plain-data out-parameter `fstat` fills.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    Value::Int(if rc < 0 { -1 } else { st.st_size as i64 })
}

/// `os.unlinkPath(name)` / `os.rmdirPath(name)` — the two syscalls Go's
/// `os.Remove` tries in turn: 0, or the errno.
fn b_unlink_path(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let Some(path) = path_arg(args.first()) else {
        return Value::Int(libc::EINVAL as i64);
    };
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    let rc = unsafe { libc::unlink(path.as_ptr()) };
    Value::Int(if rc < 0 { last_errno() } else { 0 })
}
fn b_rmdir_path(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let Some(path) = path_arg(args.first()) else {
        return Value::Int(libc::EINVAL as i64);
    };
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    let rc = unsafe { libc::rmdir(path.as_ptr()) };
    Value::Int(if rc < 0 { last_errno() } else { 0 })
}

/// Fill the integer slice `dst` with the six fields [`GSTAT_PATH`] lists.
fn store_stat(dst: Option<&Value>, st: &libc::stat) {
    let Some(Value::Obj(dst)) = dst else { return };
    let fields = [
        st.st_size,
        st.st_mode as i64,
        st.st_mtime,
        st.st_mtime_nsec,
        st.st_dev as i64,
        st.st_ino as i64,
    ];
    for (i, f) in fields.into_iter().enumerate() {
        slice_set(*dst, i, Value::Int(f));
    }
}

/// [`GSTAT_PATH`].
fn b_stat_path(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let Some(path) = path_arg(args.first()) else {
        return Value::Int(libc::EINVAL as i64);
    };
    let follow = args.get(1).is_some_and(|v| v.to_int() != 0);
    // SAFETY: `st` is a plain-data out-parameter the call fills, and `path` is
    // a NUL-terminated string that outlives it.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = match follow {
        true => unsafe { libc::stat(path.as_ptr(), &mut st) },
        false => unsafe { libc::lstat(path.as_ptr(), &mut st) },
    };
    if rc < 0 {
        return Value::Int(last_errno());
    }
    store_stat(args.get(2), &st);
    Value::Int(0)
}

/// [`GSTAT_FD`].
fn b_stat_fd(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let fd = args.first().map(|v| v.to_int()).unwrap_or(-1) as i32;
    // SAFETY: `st` is a plain-data out-parameter `fstat` fills.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return Value::Int(last_errno());
    }
    store_stat(args.get(1), &st);
    Value::Int(0)
}

/// [`GSEEK_FD`].
fn b_seek_fd(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let arg = |i: usize| args.get(i).map(|v| v.to_int()).unwrap_or(0);
    // SAFETY: moving a descriptor's offset has no memory effects.
    let at = unsafe { libc::lseek(arg(0) as i32, arg(1) as libc::off_t, arg(2) as i32) };
    Value::Int(if at < 0 { -last_errno() } else { at as i64 })
}

/// [`GDIR_ENTRIES`]. The stream is opened on a duplicate, so closing it leaves
/// the program's descriptor open.
fn b_dir_entries(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let fd = args.first().map(|v| v.to_int()).unwrap_or(-1) as i32;
    let fail = || Value::str(format!("!{}", last_errno()));
    // SAFETY: `dup` takes a descriptor number only.
    let dup = unsafe { libc::dup(fd) };
    if dup < 0 {
        return fail();
    }
    // SAFETY: `dup` is an open descriptor this function owns.
    let dir = unsafe { libc::fdopendir(dup) };
    if dir.is_null() {
        let err = fail();
        // SAFETY: as above; `fdopendir` failed, so it is still ours to close.
        unsafe { libc::close(dup) };
        return err;
    }
    let mut out = String::new();
    loop {
        // SAFETY: `dir` is open, and the entry is read before the next call.
        let entry = unsafe { libc::readdir(dir) };
        if entry.is_null() {
            break;
        }
        // SAFETY: a non-null entry holds a NUL-terminated name.
        let (kind, name) = unsafe {
            (
                (*entry).d_type,
                std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()),
            )
        };
        let name = name.to_string_lossy();
        if name != "." && name != ".." {
            out.push((b'0' + kind) as char);
            out.push_str(&name);
            out.push('\0');
        }
    }
    // SAFETY: `dir` is open and not used again; this closes `dup` too.
    unsafe { libc::closedir(dir) };
    Value::str(out)
}

/// [`GMKDIR_PATH`].
fn b_mkdir_path(vm: &mut VM, argc: u8) -> Value {
    path_mode_call(vm, argc, |path, mode| {
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        unsafe { libc::mkdir(path.as_ptr(), mode) }
    })
}

/// [`GCHMOD_PATH`].
fn b_chmod_path(vm: &mut VM, argc: u8) -> Value {
    path_mode_call(vm, argc, |path, mode| {
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        unsafe { libc::chmod(path.as_ptr(), mode) }
    })
}

/// [`GCHDIR_PATH`].
fn b_chdir_path(vm: &mut VM, argc: u8) -> Value {
    path_mode_call(vm, argc, |path, _| {
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        unsafe { libc::chdir(path.as_ptr()) }
    })
}

/// `call(name, mode)` over an intrinsic's operands: 0, or the errno.
fn path_mode_call(
    vm: &mut VM,
    argc: u8,
    call: impl Fn(&std::ffi::CStr, libc::mode_t) -> i32,
) -> Value {
    let args = pop_args(vm, argc);
    let Some(path) = path_arg(args.first()) else {
        return Value::Int(libc::EINVAL as i64);
    };
    let mode = args.get(1).map(|v| v.to_int()).unwrap_or(0) as libc::mode_t;
    Value::Int(if call(&path, mode) < 0 {
        last_errno()
    } else {
        0
    })
}

/// [`GRENAME_PATH`].
fn b_rename_path(vm: &mut VM, argc: u8) -> Value {
    two_path_call(vm, argc, |old, new| {
        // SAFETY: both are NUL-terminated strings that outlive the call.
        unsafe { libc::rename(old.as_ptr(), new.as_ptr()) }
    })
}

/// [`GSYMLINK_PATH`].
fn b_symlink_path(vm: &mut VM, argc: u8) -> Value {
    two_path_call(vm, argc, |old, new| {
        // SAFETY: both are NUL-terminated strings that outlive the call.
        unsafe { libc::symlink(old.as_ptr(), new.as_ptr()) }
    })
}

/// `call(old, new)` over an intrinsic's operands: 0, or the errno.
fn two_path_call(
    vm: &mut VM,
    argc: u8,
    call: impl Fn(&std::ffi::CStr, &std::ffi::CStr) -> i32,
) -> Value {
    let args = pop_args(vm, argc);
    let (Some(old), Some(new)) = (path_arg(args.first()), path_arg(args.get(1))) else {
        return Value::Int(libc::EINVAL as i64);
    };
    Value::Int(if call(&old, &new) < 0 {
        last_errno()
    } else {
        0
    })
}

/// `=` and a path, or `!` and the errno of the failed call.
fn path_answer(r: std::io::Result<std::path::PathBuf>) -> Value {
    Value::str(match r {
        Ok(p) => format!("={}", p.to_string_lossy()),
        Err(e) => format!("!{}", e.raw_os_error().unwrap_or(libc::EINVAL)),
    })
}

/// [`GLINK_TARGET`].
fn b_link_target(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    path_answer(std::fs::read_link(
        args.first().map(go_str).unwrap_or_default(),
    ))
}

/// [`GWORK_DIR`].
fn b_work_dir(vm: &mut VM, argc: u8) -> Value {
    pop_args(vm, argc);
    path_answer(std::env::current_dir())
}

/// [`GENV_VALUE`].
fn b_env_value(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let key = args.first().map(go_str).unwrap_or_default();
    Value::str(match env_name_ok(&key).then(|| std::env::var_os(&key)) {
        Some(Some(v)) => format!("={}", v.to_string_lossy()),
        _ => String::new(),
    })
}

/// Whether `key` can name an environment variable; `std::env` panics on one
/// that cannot.
fn env_name_ok(key: &str) -> bool {
    !key.is_empty() && !key.contains(['=', '\0'])
}

/// [`GENV_SET`].
fn b_env_set(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let key = args.first().map(go_str).unwrap_or_default();
    let value = args.get(1).map(go_str).unwrap_or_default();
    if !env_name_ok(&key) || value.contains('\0') {
        return Value::Int(libc::EINVAL as i64);
    }
    match args.get(2).is_some_and(|v| v.to_int() != 0) {
        true => std::env::set_var(key, value),
        false => std::env::remove_var(key),
    }
    Value::Int(0)
}

/// [`GRUNTIME_RAND`]: each `RandomState` hashes with keys of its own, seeded
/// from the operating system.
fn b_runtime_rand(vm: &mut VM, argc: u8) -> Value {
    use std::hash::{BuildHasher, Hasher};
    pop_args(vm, argc);
    let state = std::collections::hash_map::RandomState::new();
    Value::Int(state.build_hasher().finish() as i64)
}

/// `syscall.strerror(n)` — the C library's message for errno `n` with its
/// first letter lowercased unless the second is uppercase, the rule Go's
/// `mkerrors.sh` applies when it generates the `Errno.Error` table
/// ("No such file or directory" → "no such file or directory"). Empty for a
/// number the C library does not know, where Go prints `errno N`.
fn b_strerror(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let n = args.first().map(|v| v.to_int()).unwrap_or(0) as i32;
    // SAFETY: `strerror` returns a NUL-terminated static or thread-local
    // buffer, copied out before any other libc call.
    let msg = unsafe { std::ffi::CStr::from_ptr(libc::strerror(n)) }
        .to_string_lossy()
        .into_owned();
    if n <= 0 || msg.starts_with("Unknown error") {
        return Value::str(String::new());
    }
    let mut b = msg.into_bytes();
    if b.len() >= 2 && b[0].is_ascii_uppercase() && b[1].is_ascii_lowercase() {
        b[0] = b[0].to_ascii_lowercase();
    }
    Value::str(String::from_utf8_lossy(&b).into_owned())
}

/// `syscall.sysConst(name)` — the running platform's value of an errno or
/// `open(2)` flag whose number differs between Linux and Darwin (`ENOTEMPTY` is
/// 39 on one and 66 on the other), which Go's per-platform `zerrors_*.go`
/// tables spell as constants.
fn b_sys_const(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = match args.first().map(go_str).unwrap_or_default().as_str() {
        "EAGAIN" => libc::EAGAIN,
        "EWOULDBLOCK" => libc::EWOULDBLOCK,
        "ETIMEDOUT" => libc::ETIMEDOUT,
        "ENOTEMPTY" => libc::ENOTEMPTY,
        "ENOSYS" => libc::ENOSYS,
        "ENOTSUP" => libc::ENOTSUP,
        "EOPNOTSUPP" => libc::EOPNOTSUPP,
        "O_RDONLY" => libc::O_RDONLY,
        "O_WRONLY" => libc::O_WRONLY,
        "O_RDWR" => libc::O_RDWR,
        "O_APPEND" => libc::O_APPEND,
        "O_CREAT" => libc::O_CREAT,
        "O_EXCL" => libc::O_EXCL,
        "O_SYNC" => libc::O_SYNC,
        "O_TRUNC" => libc::O_TRUNC,
        _ => -1,
    };
    Value::Int(v as i64)
}

/// [`GPTR_TO_VAR`].
fn b_ptr_to_var(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let cell = args.into_iter().next().unwrap_or(Value::Undef);
    let held = match cell {
        Value::Obj(id) => scalar_ref_get(id),
        _ => None,
    };
    match held {
        Some(Value::Obj(id)) if ptr_identity(&Value::Obj(id)).is_none() && is_struct(id) => {
            Value::Obj(heap_alloc(HostObj::Ptr { target: id }))
        }
        _ => cell,
    }
}

/// Whether heap object `id` is a struct.
fn is_struct(id: u32) -> bool {
    HEAP.with(|h| matches!(h.borrow().get(id as usize), Some(HostObj::Struct { .. })))
}

fn b_ptr_to(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.first().cloned().unwrap_or(Value::Undef);
    match v {
        // A pointer to a heap object addresses that object. Two `&x` of the
        // same variable are two `Ptr`s with one target, which is what makes
        // them `==` while `&x` and `&y` are not.
        Value::Obj(id) => Value::Obj(heap_alloc(HostObj::Ptr { target: id })),
        // A scalar is not a heap object, so there is no address to take and the
        // value stands in for the pointer — the gap BUGS.md records.
        other => other,
    }
}

fn b_deref_set(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let target = args.first().cloned().unwrap_or(Value::Undef);
    let val = args.get(1).cloned().unwrap_or(Value::Undef);
    if matches!(target, Value::Undef) {
        runtime_panic(vm, "invalid memory address or nil pointer dereference");
        return Value::Undef;
    }
    let Value::Obj(id) = target else {
        // `&x` on a scalar yields the value, not an address, so there is nothing
        // to write back through. Naming that beats faulting as if the pointer
        // were nil, which is what the address it never took would look like.
        ffi_fault(vm, "go-rs: cannot assign through a pointer to a non-composite value (`&x` on a scalar has no address)".to_string(),);
        return Value::Undef;
    };
    // A pointer that is a cell — a pointer-receiver method's receiver on a
    // non-struct type — takes the new value into the cell.
    if scalar_ref_set(id, &val) {
        return val;
    }
    // A pointer to a slice or map: assigning through it gives the variable a
    // new header, which must not reach a `t := s` copied from it earlier — so
    // the pointer is retargeted at the new value instead of overwriting the
    // old one, and the caller that passed `&s` reloads `s` through it.
    if let Value::Obj(new) = val {
        let retargeted = HEAP.with(|h| {
            let mut h = h.borrow_mut();
            let mut ptr = id;
            while let Some(HostObj::Ptr { target }) = h.get(ptr as usize) {
                match h.get(*target as usize) {
                    Some(HostObj::Ptr { .. }) => ptr = *target,
                    Some(
                        HostObj::Slice { .. }
                        | HostObj::SliceView { .. }
                        | HostObj::Map(_)
                        | HostObj::Nil { .. },
                    ) => break,
                    _ => return false,
                }
            }
            match h.get_mut(ptr as usize) {
                Some(HostObj::Ptr { target }) => {
                    *target = new;
                    true
                }
                _ => false,
            }
        });
        if retargeted {
            return val;
        }
    }
    // The *pointee* is overwritten rather than rebound, which is what makes the
    // write visible through every other pointer to it and through the variable
    // itself. The source is copied first: `*p = q` must not alias `q`'s fields.
    let id = follow(id);
    let fields = match struct_copy(val.clone()) {
        Value::Obj(src) => HEAP.with(|h| match h.borrow().get(follow(src) as usize) {
            Some(HostObj::Struct { fields, .. }) => Some(fields.clone()),
            _ => None,
        }),
        _ => None,
    };
    match fields {
        Some(f) => HEAP.with(|h| {
            if let Some(HostObj::Struct { fields, .. }) = h.borrow_mut().get_mut(id as usize) {
                *fields = f;
            }
        }),
        None => {
            ffi_fault(vm, "go-rs: cannot assign through a pointer to a non-composite value (`&x` on a scalar has no address)".to_string(),);
        }
    }
    val
}

fn b_struct_bind(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    struct_bind(args.first().cloned().unwrap_or(Value::Undef))
}

/// One value copy at a bind site: the identity on a pointer, a struct copy on
/// anything else.
///
/// `&T{…}` and `new(T)` mark their handle `by_ref` ([`HostObj::Struct`]) — it is
/// a Go pointer, and Go copies nothing through one. Copying it anyway is what
/// made `q := p`, `f(p)` and `[]*T{p}` each hand out a private struct whose
/// writes the original never saw.
///
/// The inverse — `*p`, which asks for the pointed-to *value* — keeps
/// [`struct_copy`], and so does a value-receiver method call. Those are the two
/// places a pointer is deliberately turned back into a value.
fn struct_bind(v: Value) -> Value {
    let Value::Obj(id) = v else { return v };
    let is_ptr = HEAP.with(|h| {
        matches!(
            h.borrow().get(id as usize),
            Some(HostObj::Struct { by_ref: true, .. }) | Some(HostObj::Ptr { .. })
        )
    });
    if is_ptr {
        return v;
    }
    struct_copy(v)
}

/// `clear(x)` — see [`GCLEAR`].
fn b_clear(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let Some(Value::Obj(id)) = args.first().cloned() else {
        return Value::Undef; // a nil map or slice: nothing to clear
    };
    let zero = args.get(1).cloned().unwrap_or(Value::Undef);
    let elem_ty = args.get(2).map(go_str).unwrap_or_default();
    let is_map = HEAP.with(|h| {
        let mut h = h.borrow_mut();
        match h.get_mut(id as usize) {
            Some(HostObj::Map(m)) => {
                *m = GoMap::from_pairs(Vec::new());
                true
            }
            _ => false,
        }
    });
    if !is_map {
        let len = slice_backing(id).map(|(_, _, l)| l).unwrap_or(0);
        for i in 0..len {
            slice_set(id, i, value_copy(zero.clone(), &elem_ty));
        }
    }
    Value::Undef
}

/// Copy a fixed-size array value (Go array value semantics), given its written
/// element type. Non-array values pass through unchanged.
fn b_array_copy(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let elem_ty = args.get(1).map(go_str).unwrap_or_default();
    let v = args.first().cloned().unwrap_or(Value::Undef);
    // The compiler's static type of `&a` is `a`'s own, so a `*[N]T` reaches
    // a bind site typed as the array; the pointer object says what it is, and
    // Go copies nothing through a pointer.
    let is_ptr = matches!(&v, Value::Obj(id)
        if HEAP.with(|h| matches!(h.borrow().get(*id as usize), Some(HostObj::Ptr { .. }))));
    if is_ptr {
        return v;
    }
    array_copy(v, &elem_ty)
}

/// One value copy for a value of written type `ty`: an array copy when `ty` is
/// `[N]T` or a defined type over one, a struct copy otherwise (which is the identity on anything that is
/// not a struct, so a scalar or a reference passes straight through).
fn value_copy(v: Value, ty: &str) -> Value {
    match crate::ast::array_elem_ty(&underlying_ty(ty)) {
        Some(elem) => array_copy(v, elem),
        // A bind, not a copy: a `[2]*T` array's elements are pointers, and Go
        // copies the array while sharing what each element points at.
        None => struct_bind(v),
    }
}

/// One fixed-size array copy, recursing into elements that are themselves
/// values.
///
/// Go copies an array elementwise: `b := a` on a `[2][3]int` gives two
/// independent 2×3 arrays, and on a `[2]pt` two independent structs — while a
/// `[2][]int`'s two slices stay shared, because a slice is a reference. Which of
/// those an element is cannot be read off the heap (an array and a slice are the
/// same [`HostObj::Slice`]), so `elem_ty` — the *written* element type — decides
/// it. A struct element needs no such hint: [`struct_copy`] recognises one at
/// run time and is the identity on everything else.
/// The copy also inherits the source's `[N]T` tag, so `%T` still names the
/// array after it has been assigned, passed, returned or boxed into an `any` —
/// every one of which goes through a copy.
fn array_copy(v: Value, elem_ty: &str) -> Value {
    let Value::Obj(id) = v else { return v };
    let Some((_, _, len)) = slice_backing(id) else {
        return v;
    };
    let elems: Vec<Value> = (0..len)
        .map(|i| value_copy(slice_get(id, i).unwrap_or(Value::Undef), elem_ty))
        .collect();
    let arr_ty = HEAP.with(|h| match h.borrow().get(id as usize) {
        Some(HostObj::Slice { arr_ty, .. }) => arr_ty.clone(),
        _ => None,
    });
    Value::Obj(heap_alloc(HostObj::Slice {
        elems,
        arr_ty,
        elem_ty: None,
    }))
}

/// One struct value copy, recursing into the fields [`STRUCT_PLAN`] records as
/// struct-valued.
///
/// Go copies a struct *transitively*: assigning `outer{inner{1}, 2}` copies the
/// embedded `inner` too, so a write through the copy is invisible to the
/// original at every depth. Cloning only the field vector would share the
/// nested struct's handle and let a write through the copy reach the original
/// (`y := x; y.I.N = 8` used to change `x.I.N`).
///
/// The recursion is bounded without a visited set: Go rejects a struct type
/// that contains itself by value ("invalid recursive type"), so the plan graph
/// over value fields is a DAG. A pointer field breaks the cycle and is shared,
/// which is what makes a self-referential `*T` node type copy correctly.
fn struct_copy(v: Value) -> Value {
    let Value::Obj(id) = v else { return v };
    let id = follow(id);
    let parts = HEAP.with(|h| match h.borrow().get(id as usize) {
        Some(HostObj::Struct {
            type_name, fields, ..
        }) => Some((type_name.clone(), fields.clone())),
        // slice/map/other: a reference type, share the handle.
        _ => None,
    });
    let Some((type_name, mut fields)) = parts else {
        return v;
    };
    let nested = STRUCT_PLAN.with(|p| p.borrow().get(&type_name).cloned().unwrap_or_default());
    for (name, fv) in fields.iter_mut() {
        if let Some((_, fty)) = nested.iter().find(|(n, _)| n == name) {
            *fv = value_copy(fv.clone(), fty);
        }
    }
    // The copy is a struct *value*, never the pointer it was taken from, so it
    // compares field-wise again.
    let copy = heap_alloc(HostObj::Struct {
        type_name,
        fields,
        by_ref: false,
    });
    STRUCT_TARGS.with(|t| {
        let mut t = t.borrow_mut();
        if let Some(targs) = t.get(&id).cloned() {
            t.insert(copy, targs);
        }
    });
    Value::Obj(copy)
}

thread_local! {
    /// The type arguments of each instantiated generic struct on the heap, by
    /// its handle ([`GSTRUCT_TARGS`]).
    static STRUCT_TARGS: RefCell<HashMap<u32, std::rc::Rc<[String]>>> =
        RefCell::new(HashMap::new());
}

/// [`GSTRUCT_TARGS`].
fn b_struct_targs(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.first().cloned().unwrap_or(Value::Undef);
    if let Value::Obj(id) = v {
        let id = follow(id);
        let targs: std::rc::Rc<[String]> = args[1..].iter().map(go_str).collect();
        // A literal of an erased body is of the same type as one written with
        // the arguments it runs with.
        HEAP.with(|h| {
            if let Some(HostObj::Struct { type_name, .. }) = h.borrow_mut().get_mut(id as usize) {
                let key = (type_name.to_string(), targs.clone());
                if let Some(name) = INSTANCES.with(|t| t.borrow().by_args.get(&key).cloned()) {
                    *type_name = name;
                }
            }
        });
        STRUCT_TARGS.with(|t| t.borrow_mut().insert(id, targs));
    }
    v
}

/// The type arguments of the struct `id`: those recorded with it, else those
/// its type is an instance with.
fn struct_targs(id: u32) -> Option<std::rc::Rc<[String]>> {
    let id = follow(id);
    if let Some(targs) = STRUCT_TARGS.with(|t| t.borrow().get(&id).cloned()) {
        return Some(targs);
    }
    HEAP.with(|h| match h.borrow().get(id as usize) {
        Some(HostObj::Struct { type_name, .. }) => instance_parts(type_name),
        _ => None,
    })
    .map(|(_, targs)| targs)
}

/// [`GRECV_TARG`].
fn b_recv_targ(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let i = args.get(1).map_or(0, Value::to_int) as usize;
    let name = match args.first() {
        Some(Value::Obj(id)) => struct_targs(*id).and_then(|a| a.get(i).cloned()),
        _ => None,
    };
    Value::str(name.unwrap_or_default())
}

/// Install the builtins plus the debug line-marker used by `go --dap`. The
/// marker fires synchronously at each statement and delegates to the DAP server,
/// which pauses in place on a breakpoint or step target.
pub fn install_debug(vm: &mut VM) {
    install(vm);
    vm.register_builtin(DBG_LINE, b_dbg_line);
}

thread_local! {
    /// Set by an inline-Rust FFI fault (compile error, call error, or an
    /// unresolved export). A builtin cannot return a `Result`, so it stashes the
    /// message here and halts the VM; [`crate::run_str`] reads it after
    /// `VM::run` returns and surfaces it as a `go-rs:` error.
    static FFI_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };

    /// Whether the running program uses `recover`, so a runtime fault (divide by
    /// zero, index out of range, nil dereference) should become a *recoverable*
    /// panic (set `PANIC` and let the compiler's unwind machinery run) rather than
    /// aborting the VM. Set once at program start by `GSET_PANIC_MODE`.
    static PANIC_MODE: RefCell<bool> = const { RefCell::new(false) };
}

/// Take and clear any pending FFI-fault message.
pub fn take_ffi_error() -> Option<String> {
    FFI_ERROR.with(|e| e.borrow_mut().take())
}

/// Record an FFI fault and halt the VM; the message surfaces after the run.
fn ffi_fault(vm: &mut VM, msg: impl Into<String>) {
    FFI_ERROR.with(|e| *e.borrow_mut() = Some(msg.into()));
    vm.request_halt();
}

/// A Go runtime fault. When the program uses `recover` (panic mode), record it as
/// a catchable panic whose value is `runtime error: <msg>` (what Go's `recover()`
/// yields) and let the compiler-emitted unwind checks handle it. Otherwise abort
/// the run with a terse `go-rs:` diagnostic, as before.
fn runtime_panic(vm: &mut VM, msg: impl Into<String>) {
    plain_panic(vm, format!("runtime error: {}", msg.into()));
}

/// A runtime fault whose message Go does *not* prefix with `runtime error: ` —
/// its `runtime.plainError` cases, such as writing to a nil map.
fn plain_panic(vm: &mut VM, full: String) {
    if PANIC_MODE.with(|m| *m.borrow()) {
        // Recoverable: record it and let the compiler's unwind checks run.
        let v = runtime_error_value(&full).unwrap_or_else(|| Value::str(full));
        PANIC.with(|p| *p.borrow_mut() = Some(v));
    } else {
        // Unrecovered: print like Go's first line and exit 2. The VM halts so
        // no further ops run (stdout is flushed before the message).
        crate::stdio::exit(vm, 2, format!("panic: {full}\n"));
    }
}

/// [`GFATAL`].
fn b_fatal(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let msg = args.first().map(go_str).unwrap_or_default();
    crate::stdio::exit(vm, 2, format!("fatal error: {msg}\n"));
    Value::Undef
}

/// The message of a value [`runtime_error_value`] built, or `None`.
fn runtime_error_message(v: &Value) -> Option<String> {
    let Value::Obj(id) = v else { return None };
    HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::Struct {
            type_name, fields, ..
        }) if type_name.starts_with("runtime.") => fields.first().map(|(_, s)| go_str(s)),
        _ => None,
    })
}

/// The `runtime` error a fault with message `full` panics with in Go, when the
/// program linked those types (`pkg::add_runtime_error_types`, gated on its
/// calling `recover`): `None` leaves the message a plain string, which is also
/// what a library panic such as `strconv`'s bad-base message is in Go.
fn runtime_error_value(full: &str) -> Option<Value> {
    let (ty, by_ref) = if full == PANIC_NIL_MSG {
        ("runtime.PanicNilError", true)
    } else if full.starts_with("runtime error: index out of range")
        || full.starts_with("runtime error: slice bounds out of range")
    {
        ("runtime.boundsError", false)
    } else if full.starts_with("runtime error: ") {
        ("runtime.errorString", false)
    } else if matches!(
        full,
        "close of closed channel"
            | "close of nil channel"
            | "send on closed channel"
            | "assignment to entry in nil map"
    ) {
        ("runtime.plainError", false)
    } else if full.starts_with("interface conversion: ") {
        ("runtime.TypeAssertionError", true)
    } else {
        return None;
    };
    if !METHOD_SETS.with(|m| m.borrow().contains_key(ty)) {
        return None;
    }
    Some(Value::Obj(heap_alloc(HostObj::Struct {
        type_name: ty.to_string(),
        fields: vec![("s".to_string(), Value::str(full.to_string()))],
        by_ref,
    })))
}

/// `GSET_PANIC_MODE`: enable recoverable runtime faults (the program uses
/// `recover`). Emitted once at program start.
fn b_set_panic_mode(_vm: &mut VM, _argc: u8) -> Value {
    PANIC_MODE.with(|m| *m.borrow_mut() = true);
    Value::Undef
}

/// `__rust_compile("<base64>", line)` builtin: pop the base64-encoded
/// `rust { ... }` block body, compile it to a cdylib, and register its exports.
fn b_ffi_compile(vm: &mut VM, argc: u8) -> Value {
    // The compiler emits `(base64, line)`; the base64 body is the deepest arg.
    let args = pop_args(vm, argc);
    let b64 = args.first().map(go_str).unwrap_or_default();
    if let Err(e) = fusevm::ffi::compile_and_register(&b64) {
        ffi_fault(vm, format!("go-rs: rust {{}} block: {e}"));
    }
    Value::Undef
}

/// `name(args...)` FFI dispatch: pop the function name (top of stack) and its
/// `argc - 1` arguments, call the exported symbol via `fusevm::ffi`, and return
/// its result.
fn b_ffi_call(vm: &mut VM, argc: u8) -> Value {
    let name = vm
        .stack
        .pop()
        .map(|v| v.as_str_cow().into_owned())
        .unwrap_or_default();
    let n = argc.saturating_sub(1) as usize;
    let mut args = Vec::with_capacity(n);
    for _ in 0..n {
        args.push(vm.stack.pop().unwrap_or(Value::Undef));
    }
    args.reverse();
    match fusevm::ffi::try_call(&name, &args) {
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            ffi_fault(vm, format!("go-rs: rust FFI call {name}: {e}"));
            Value::Undef
        }
        None => {
            ffi_fault(vm, format!("go-rs: undefined: {name}"));
            Value::Undef
        }
    }
}

/// The `DBG_LINE` marker builtin: hand control to the DAP server for this line,
/// then return nil (popped by the trailing `Op::Pop` the compiler emits).
fn b_dbg_line(vm: &mut VM, _argc: u8) -> Value {
    crate::dap::on_debug_line(vm);
    Value::Undef
}

/// Pop `argc` values off the VM stack, restoring source (left-to-right) order.
fn pop_args(vm: &mut VM, argc: u8) -> Vec<Value> {
    let mut v = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        v.push(vm.stack.pop().unwrap_or(Value::Undef));
    }
    v.reverse();
    expand_spread(v)
}

/// A map operand declared `map[K]V` with an unsigned 64-bit `K`, its keys
/// tagged so they print and sort unsigned.
fn tag_unsigned_keys(v: Value, ty: &str) -> Value {
    let key = key_ty_spelling(ty).map(|k| underlying_ty(&k));
    let Some(key) = key.filter(|k| matches!(k.as_str(), "uint64" | "uint" | "uintptr")) else {
        return v;
    };
    let Some(pairs) = map_pairs(&v).filter(|_| nil_composite_kind(&v).is_none()) else {
        return v;
    };
    let tagged = pairs
        .into_iter()
        .map(|(k, val)| (box_u64(&k, &key), val))
        .collect();
    Value::Obj(heap_alloc(HostObj::Map(GoMap::from_pairs(tagged))))
}

/// Expand a [`HostObj::Spread`] marker back into the operand list it stands for.
///
/// Only a `f(xs...)` into a variadic builtin ever produces one, so the common
/// path is a scan that finds nothing and hands the vector straight back.
fn expand_spread(args: Vec<Value>) -> Vec<Value> {
    let spread = |v: &Value| match v {
        Value::Obj(id) => HEAP.with(|h| match h.borrow().get(*id as usize) {
            Some(HostObj::Spread(xs)) => Some(xs.clone()),
            _ => None,
        }),
        _ => None,
    };
    let tagged = |v: &Value| match v {
        Value::Obj(id) => HEAP.with(|h| match h.borrow().get(*id as usize) {
            Some(HostObj::ElemTagged { inner, ty }) => Some((inner.clone(), ty.clone())),
            _ => None,
        }),
        _ => None,
    };
    let args: Vec<Value> = if args.iter().any(|v| tagged(v).is_some()) {
        args.into_iter()
            .map(|v| match tagged(&v) {
                // An empty map has no pair to name its type from.
                Some((inner, ty)) if map_pairs(&inner).is_some_and(|p| p.is_empty()) => {
                    Value::Obj(heap_alloc(HostObj::Named { ty, inner }))
                }
                Some((inner, ty)) => tag_unsigned_keys(tag_elem_ty(&inner, &ty), &ty),
                None => v,
            })
            .collect()
    } else {
        args
    };
    if !args.iter().any(|v| spread(v).is_some()) {
        return args;
    }
    let mut out = Vec::with_capacity(args.len());
    for v in args {
        match spread(&v) {
            Some(xs) => out.extend(xs),
            None => out.push(v),
        }
    }
    out
}

/// `[slice]` → the slice marked for expansion into a variadic builtin's operands.
fn b_spread(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.into_iter().next().unwrap_or(Value::Undef);
    // A nil slice spreads to nothing, which is what Go's `f()` passes.
    let elems = slice_elems(&v).unwrap_or_default();
    Value::Obj(heap_alloc(HostObj::Spread(elems)))
}

/// Render a value the way Go's `fmt` `%v` verb does. Composite values (slices,
/// maps, structs) are looked up on the heap and formatted with Go's bracket /
/// `map[…]` / `{…}` conventions.
pub fn go_str(v: &Value) -> String {
    go_str_mode(v, FmtMode::V)
}

/// Which of `fmt`'s three struct-rendering verbs is being applied. They differ
/// only in how composites and strings are printed, so one walker serves all
/// three.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FmtMode {
    /// `%v` — `{1 a}`, bare strings.
    V,
    /// `%+v` — `{X:1 Y:a}`, field names added, strings still bare.
    PlusV,
    /// `%#v` — `main.P{X:1, Y:"a"}`, Go-syntax with types and quoted strings.
    SharpV,
}

pub(crate) fn go_str_mode(v: &Value, mode: FmtMode) -> String {
    match v {
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Float(f) => format_float(*f),
        Value::Str(s) => {
            if mode == FmtMode::SharpV {
                go_quote(s.as_str())
            } else {
                s.as_str().to_string()
            }
        }
        // A nil operand renders as `<nil>` under all three verbs.
        Value::Undef => "<nil>".to_string(),
        Value::Obj(id) => obj_str_mode(*id, mode),
        other => other.as_str_cow().into_owned(),
    }
}

/// `%q` on a string: Go's `strconv.Quote` — double quotes, backslash escapes for
/// the C escapes and `\`/`"`, and `\xNN`/`\uNNNN` for other non-printables.
pub(crate) fn go_quote(s: &str) -> String {
    go_quote_with(s, '"', false, false)
}

/// Go's `strconv.appendQuotedWith`: `s` between `quote`s, every rune written
/// by [`append_escaped_rune`]. `ascii_only` is `QuoteToASCII` (and `%+q`),
/// `graphic_only` is `QuoteToGraphic`.
pub(crate) fn go_quote_with(s: &str, quote: char, ascii_only: bool, graphic_only: bool) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for r in s.chars() {
        append_escaped_rune(&mut out, r, quote, ascii_only, graphic_only);
    }
    out.push(quote);
    out
}

/// Go's `strconv.appendEscapedRune`: the rune itself when it may be written
/// literally, else its named escape (`\n`), else `\xNN` for a C0 control or
/// `DEL`, `\uNNNN` inside the basic plane and `\UNNNNNNNN` above it.
fn append_escaped_rune(
    out: &mut String,
    r: char,
    quote: char,
    ascii_only: bool,
    graphic_only: bool,
) {
    if r == quote || r == '\\' {
        // always backslashed
        out.push('\\');
        out.push(r);
        return;
    }
    let u = r as u32;
    if ascii_only {
        if r.is_ascii() && crate::isprint::is_print(u) {
            out.push(r);
            return;
        }
    } else if crate::isprint::is_print(u) || graphic_only && crate::isprint::is_in_graphic_list(u) {
        out.push(r);
        return;
    }
    match r {
        '\u{7}' => out.push_str("\\a"),
        '\u{8}' => out.push_str("\\b"),
        '\u{c}' => out.push_str("\\f"),
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        '\t' => out.push_str("\\t"),
        '\u{b}' => out.push_str("\\v"),
        _ if u < 0x20 || u == 0x7f => out.push_str(&format!("\\x{u:02x}")),
        _ if u < 0x10000 => out.push_str(&format!("\\u{u:04x}")),
        _ => out.push_str(&format!("\\U{u:08x}")),
    }
}

/// Whether Go's `strconv` writes a rune literally inside a quoted string —
/// `strconv.IsPrint`, ported with its tables in `src/isprint.rs`.
fn go_is_print(c: char) -> bool {
    crate::isprint::is_print(c as u32)
}

/// `%q` on an integer: Go quotes it as a rune literal (`'A'`, `'\n'`, `'世'`).
pub(crate) fn go_quote_rune(n: i64) -> String {
    go_quote_rune_with(n, false, false)
}

/// Go's `strconv.appendQuotedRuneWith`: an integer that is no valid code point
/// (negative, a surrogate, above `U+10FFFF`) is quoted as the replacement
/// character.
pub(crate) fn go_quote_rune_with(n: i64, ascii_only: bool, graphic_only: bool) -> String {
    let r = u32::try_from(n)
        .ok()
        .and_then(char::from_u32)
        .unwrap_or('\u{fffd}');
    let mut out = String::from('\'');
    append_escaped_rune(&mut out, r, '\'', ascii_only, graphic_only);
    out.push('\'');
    out
}

/// Go's `strconv.CanBackquote`: whether `s` can be written as a raw string
/// literal — a single line with no control characters other than tab, no
/// backquote, and no byte order mark.
pub(crate) fn go_can_backquote(s: &str) -> bool {
    !s.chars()
        .any(|r| r == '\u{feff}' || (r < ' ' && r != '\t') || r == '`' || r == '\u{7f}')
}

/// `%T`: the value's Go type name. go-rs carries no static element type for a
/// slice or map, so those are described from the values actually present and an
/// empty one falls back to `interface {}`.
///
/// A fixed-size array is the exception: its written `[N]T` is stamped on the
/// object, because the length is not recoverable from the elements and a
/// `[3]int` would otherwise be indistinguishable from a 3-element `[]int`.
pub(crate) fn go_type_name(v: &Value) -> String {
    match v {
        Value::Bool(_) => "bool".to_string(),
        Value::Int(_) => "int".to_string(),
        Value::Float(_) => "float64".to_string(),
        Value::Str(_) => "string".to_string(),
        Value::Undef => "<nil>".to_string(),
        // `&T{…}` / `new(T)` (a `by_ref` handle) and `&x` (a `Ptr`) are Go
        // pointers, so their type is the pointee's behind a `*`.
        Value::Obj(id) if ptr_identity(v).is_some() => format!("*{}", obj_type_name(follow(*id))),
        Value::Obj(id) => obj_type_name(follow(*id)),
        _ => "interface {}".to_string(),
    }
}

/// `%T` of the heap object `id` itself, with no pointer in front of it.
fn obj_type_name(id: u32) -> String {
    HEAP.with(|h| {
        let h = h.borrow();
        match h.get(id as usize) {
            // A `fmt`-tagged slice names its written element type, which is
            // the only way `[]uint8` and `[]int32` are distinguishable from
            // `[]int` — their elements are all plain integers.
            Some(HostObj::Slice {
                elems: a,
                arr_ty: None,
                elem_ty,
            }) => match elem_ty {
                Some(t) => format!("[]{}", go_type_spelling(t)),
                None => format!("[]{}", elem_type_name(a.first())),
            },
            Some(HostObj::Slice {
                arr_ty: Some(ty), ..
            }) => ty.clone(),
            Some(HostObj::SliceView {
                backing, offset, ..
            }) => {
                let e = match h.get(*backing as usize) {
                    Some(HostObj::Slice { elems: a, .. }) => a.get(*offset).cloned(),
                    _ => None,
                };
                format!("[]{}", elem_type_name(e.as_ref()))
            }
            Some(HostObj::Map(m)) => format!(
                "map[{}]{}",
                elem_type_name(m.first().map(|(k, _)| k)),
                elem_type_name(m.first().map(|(_, v)| v))
            ),
            // A user-declared struct is qualified by its package, and go-rs
            // only ever compiles `package main`.
            Some(HostObj::Struct { type_name, .. }) => struct_type_text(id, type_name),
            Some(HostObj::Closure { .. }) => "func()".to_string(),
            Some(HostObj::Shown { operand, .. }) => go_type_name(operand),
            Some(HostObj::Cell(v)) => go_type_name(v),
            Some(HostObj::FieldRef { .. } | HostObj::ElemRef { .. }) => {
                scalar_ref_get(id).map_or_else(|| "<nil>".to_string(), |v| go_type_name(&v))
            }
            // A defined type is named, not described: `main.Weekday`, never
            // the `int` it is represented as.
            Some(HostObj::Named { ty, .. }) => go_type_spelling(ty),
            Some(HostObj::ElemTagged { inner, ty }) => go_type_name(&tag_elem_ty(inner, ty)),
            Some(HostObj::MapShown { ty, .. }) => ty.clone(),
            // A typed nil records the type it was written as, so unlike a
            // populated slice or map it needs no guess from its contents.
            Some(HostObj::Nil { ty, .. }) => go_type_spelling(ty),
            Some(HostObj::F32(_)) => "float32".to_string(),
            Some(HostObj::U64 { ty, .. }) => ty.clone(),
            // Every receive site maps the sentinel away, so it is only
            // reachable if one was missed; name it after what it stands for.
            Some(HostObj::ChanClosed) => "<nil>".to_string(),
            // Unreachable: `follow` resolved any pointer above.
            Some(HostObj::Ptr { .. }) => "<nil>".to_string(),
            // A spread marker is expanded by `pop_args` before any builtin sees it;
            // naming it at all means one leaked, so name it after what it holds.
            Some(HostObj::Spread(xs)) => xs
                .first()
                .map(go_type_name)
                .unwrap_or_else(|| "<nil>".to_string()),
            None => "<nil>".to_string(),
        }
    })
}

/// The type of struct `id` as `%T` prints it: an instantiated generic type
/// lists its arguments (`main.Pair[string,int]`).
fn struct_type_text(id: u32, type_name: &str) -> String {
    let name = package_qualified(type_name);
    if type_name.contains(crate::ast::INSTANCE_MARK) {
        return name;
    }
    STRUCT_TARGS.with(|t| match t.borrow().get(&id) {
        Some(targs) if targs.iter().all(|a| !a.is_empty()) => {
            let args: Vec<String> = targs.iter().map(|a| go_type_spelling(a)).collect();
            format!("{name}[{}]", args.join(","))
        }
        _ => name,
    })
}

fn elem_type_name(v: Option<&Value>) -> String {
    match v {
        Some(v) => go_type_name(v),
        None => "interface {}".to_string(),
    }
}

/// How `%T` spells a written type.
///
/// `byte` and `rune` are Go aliases and `%T` prints the type they name, so a
/// `[]byte` is `[]uint8` and a `[]rune` is `[]int32`. Any identifier that is not
/// predeclared names a type declared in the program, which `%T` qualifies by its
/// package — always `main` here. Both are applied per identifier, so
/// `map[string]pt` renames only the element.
/// How Go names a declared type: by its package. A type the linker merged in
/// from an imported package is already `path.Name`, and Go shows the path's last
/// segment (`unicode/utf8.T` is `utf8.T`); anything else is `package main`'s.
pub(crate) fn package_qualified(name: &str) -> String {
    if name.starts_with("struct{") {
        return anon_struct_spelling(name);
    }
    // What `errors.New` returns, built by the host and the compiler.
    if name == "$errorString" {
        return "errors.errorString".to_string();
    }
    if let Some((base, targs)) = instance_parts(name) {
        return instance_text(&package_qualified(&base), &targs, go_type_spelling);
    }
    match name.rsplit_once('.') {
        Some((path, ty)) => format!("{}.{ty}", path.rsplit('/').next().unwrap_or(path)),
        None => format!("main.{name}"),
    }
}

/// How `%T` spells an anonymous struct type, which belongs to no package:
/// the parser's `struct{A int; B []pt}` is Go's `struct { A int; B []main.pt }`,
/// and the empty one is `struct {}`.
fn anon_struct_spelling(name: &str) -> String {
    let inner = name
        .strip_prefix("struct{")
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or("");
    if inner.is_empty() {
        return "struct {}".to_string();
    }
    // Fields are `; `-separated at brace depth 0; a field's type may itself be
    // an anonymous struct with fields of its own.
    let mut fields = Vec::new();
    let (mut depth, mut start) = (0usize, 0usize);
    for (i, c) in inner.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ';' if depth == 0 => {
                fields.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    fields.push(&inner[start..]);
    let fields: Vec<String> = fields
        .iter()
        .map(|f| match f.trim().split_once(' ') {
            Some((n, t)) => format!("{n} {}", go_type_spelling(t)),
            None => go_type_spelling(f.trim()),
        })
        .collect();
    format!("struct {{ {} }}", fields.join("; "))
}

pub(crate) fn go_type_spelling(ty: &str) -> String {
    let mut out = String::with_capacity(ty.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        match word.as_str() {
            "" => {}
            "byte" => out.push_str("uint8"),
            "rune" => out.push_str("int32"),
            // `any` is an alias too, for the empty interface.
            "any" => out.push_str("interface {}"),
            w if is_predeclared_type(w) => out.push_str(w),
            w => {
                out.push_str(&package_qualified(w));
            }
        }
        word.clear();
    };
    let mut chars = ty.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        // The empty interface is spelled with a space: `interface {}`.
        if word == "interface" && ty[i..].starts_with("{}") {
            out.push_str("interface {}");
            word.clear();
            chars.next();
            continue;
        }
        // An anonymous struct type is spelled as a whole, braces and all.
        if word == "struct" && c == '{' {
            let mut depth = 0usize;
            let mut end = ty.len();
            for (j, d) in ty[i..].char_indices() {
                match d {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = i + j + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            out.push_str(&anon_struct_spelling(&format!("struct{}", &ty[i..end])));
            word.clear();
            while chars.peek().is_some_and(|&(k, _)| k < end) {
                chars.next();
            }
            continue;
        }
        // A qualified name (`pkg.T`, `a/b.T`) is one word; a leading `.` (`...T`)
        // is punctuation.
        if c.is_alphanumeric() || c == '_' || (!word.is_empty() && (c == '.' || c == '/')) {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// Whether `w` is one of Go's predeclared type names (plus the keywords that
/// open a type literal), which `%T` prints unqualified. Everything else is
/// declared in the program and carries its package.
fn is_predeclared_type(w: &str) -> bool {
    matches!(
        w,
        "bool"
            | "string"
            | "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
            | "float32"
            | "float64"
            | "complex64"
            | "complex128"
            | "error"
            | "any"
            | "interface"
            | "struct"
            | "map"
            | "chan"
            | "func"
    ) || w.chars().all(|c| c.is_ascii_digit())
}

/// The element type of a written container type — `[]T` and `[N]T` name `T`,
/// `map[K]V` names `V` — or `None` when the type is not a container. The key of
/// a `map[K]V` can itself carry brackets (`map[[2]int]V`), so the key ends at
/// the `]` closing the one `map[` opened, found by depth.
fn elem_ty_spelling(ty: &str) -> Option<String> {
    if let Some(rest) = ty.strip_prefix("[]") {
        return Some(rest.to_string());
    }
    if let Some(rest) = ty.strip_prefix("map[") {
        let mut depth = 0usize;
        for (i, c) in rest.char_indices() {
            match c {
                '[' => depth += 1,
                ']' if depth == 0 => return Some(rest[i + 1..].to_string()),
                ']' => depth -= 1,
                _ => {}
            }
        }
        return None;
    }
    // `[N]T` — a fixed-size array, whose length is digits between the brackets.
    let rest = ty.strip_prefix('[')?;
    let close = rest.find(']')?;
    rest[..close]
        .chars()
        .all(|c| c.is_ascii_digit())
        .then(|| rest[close + 1..].to_string())
}

/// The map key type of a written `map[K]V`, or `None` for any other type.
fn key_ty_spelling(ty: &str) -> Option<String> {
    let rest = ty.strip_prefix("map[")?;
    let mut depth = 0usize;
    for (i, c) in rest.char_indices() {
        match c {
            '[' => depth += 1,
            ']' if depth == 0 => return Some(rest[..i].to_string()),
            ']' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Whether a value of type `ty` says less than its type at run time, so that it
/// enters an interface in a box. An `int`, a string or a struct names itself; a
/// type parameter can be bound to any of them.
fn needs_named_box(ty: &str) -> bool {
    match ty.strip_prefix('*') {
        Some(p) => STRUCT_FIELD_TYPES.with(|s| !s.borrow().contains_key(p)),
        None => {
            !matches!(
                ty,
                "" | "int" | "float64" | "string" | "bool" | "error" | "interface{}"
            ) && (is_defined_ty(ty)
                || is_predeclared_type(ty)
                || matches!(ty, "byte" | "rune")
                || !ty.starts_with(|c: char| c.is_alphabetic() || c == '_')
                || ty.contains(['(', '[', ' ']))
        }
    }
}

/// [`GNAMED_BOX`] — tag a `fmt` argument with the defined type it was written
/// as. Stack `[value, type]`.
fn b_named_box(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let inner = args.first().cloned().unwrap_or(Value::Undef);
    // A value that already crossed into an interface carries its own box, and
    // the `fmt` tag of the same static type does not wrap it a second time.
    if is_named(&inner) {
        return inner;
    }
    let ty = args.get(1).map(go_str).unwrap_or_default();
    if !needs_named_box(&ty) {
        return inner;
    }
    // A `float32` and an unsigned 64-bit integer print at their own width.
    let inner = match underlying_ty(&ty).as_str() {
        "float32" => box_f32(&inner),
        u @ ("uint64" | "uint" | "uintptr") => box_u64(&inner, u),
        _ => inner,
    };
    // A pointer type's tag (`*[]uint8`, `*int64`) names the pointer itself,
    // so it boxes the pointer as it is.
    if ty.starts_with('*') {
        return Value::Obj(heap_alloc(HostObj::Named { ty, inner }));
    }
    // `&g` of a defined composite is a pointer to the named value, so the name
    // goes behind the pointer: `%T` is `*main.Grid` and `%v` is `&[1 2]`.
    let target = match &inner {
        Value::Obj(id) => pointee_id(*id).map(|t| Value::Obj(follow(t))),
        _ => None,
    };
    if let Some(target) = target {
        if is_named(&target) {
            return inner;
        }
        let named = heap_alloc(HostObj::Named { ty, inner: target });
        return Value::Obj(heap_alloc(HostObj::Ptr { target: named }));
    }
    Value::Obj(heap_alloc(HostObj::Named { ty, inner }))
}

/// Whether `v` is an interface box ([`HostObj::Named`]).
fn is_named(v: &Value) -> bool {
    let Value::Obj(id) = v else { return false };
    HEAP.with(|h| matches!(h.borrow().get(*id as usize), Some(HostObj::Named { .. })))
}

/// [`GCHAN_CLOSE_CHECK`].
fn b_chan_close_check(vm: &mut VM, argc: u8) -> Value {
    let ch = pop_args(vm, argc)
        .into_iter()
        .next()
        .unwrap_or(Value::Undef);
    if matches!(ch, Value::Undef) {
        plain_panic(vm, "close of nil channel".to_string());
    } else if !CLOSED_CHANS.with(|c| c.borrow_mut().insert(ch.to_int())) {
        plain_panic(vm, "close of closed channel".to_string());
    }
    ch
}

/// [`GCHAN_SEND_CHECK`].
fn b_chan_send_check(vm: &mut VM, argc: u8) -> Value {
    let ch = pop_args(vm, argc)
        .into_iter()
        .next()
        .unwrap_or(Value::Undef);
    if !matches!(ch, Value::Undef) && CLOSED_CHANS.with(|c| c.borrow().contains(&ch.to_int())) {
        plain_panic(vm, "send on closed channel".to_string());
    }
    ch
}

thread_local! {
    /// The type arguments of the generic call being entered ([`GSET_TARGS`]).
    static TARGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// [`GSET_TARGS`].
fn b_set_targs(vm: &mut VM, argc: u8) -> Value {
    let names: Vec<String> = pop_args(vm, argc).iter().map(go_str).collect();
    TARGS.with(|t| *t.borrow_mut() = names);
    Value::Undef
}

/// [`GTARG`].
fn b_targ(vm: &mut VM, argc: u8) -> Value {
    let i = pop_args(vm, argc).first().map_or(0, Value::to_int);
    if i < 0 {
        TARGS.with(|t| t.borrow_mut().clear());
        return Value::Undef;
    }
    Value::str(TARGS.with(|t| t.borrow().get(i as usize).cloned().unwrap_or_default()))
}

thread_local! {
    /// [`GAPPEND_SIZE`]'s pending value.
    static APPEND_SIZE: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// [`GAPPEND_SIZE`].
fn b_append_size(vm: &mut VM, argc: u8) -> Value {
    let info = pop_args(vm, argc).first().map_or(0, Value::to_int);
    APPEND_SIZE.with(|c| c.set(info));
    Value::Undef
}

/// Go's malloc size classes up to the largest small object, in bytes.
const SIZE_CLASSES: [usize; 68] = [
    0, 8, 16, 24, 32, 48, 64, 80, 96, 112, 128, 144, 160, 176, 192, 208, 224, 240, 256, 288, 320,
    352, 384, 416, 448, 480, 512, 576, 640, 704, 768, 896, 1024, 1152, 1280, 1408, 1536, 1792,
    2048, 2304, 2688, 3072, 3200, 3456, 4096, 4864, 5376, 6144, 6528, 6784, 6912, 8192, 9472, 9728,
    10240, 10880, 12288, 13568, 14336, 16384, 18432, 19072, 20480, 21760, 24576, 27264, 28672,
    32768,
];

/// Port of `runtime.roundupsize`: the size of the block the allocator hands out
/// for a request of `size` bytes. A block of pointer-holding objects over 512
/// bytes carries an 8-byte malloc header the caller cannot use.
fn round_up_size(size: usize, noscan: bool) -> usize {
    const MAX_SMALL: usize = 32768;
    const HEADER: usize = 8;
    const MIN_FOR_HEADER: usize = 512;
    const PAGE: usize = 8192;
    let mut req = size;
    if req <= MAX_SMALL - HEADER {
        if !noscan && req > MIN_FOR_HEADER {
            req += HEADER;
        }
        let class = SIZE_CLASSES
            .iter()
            .copied()
            .find(|&c| c >= req)
            .unwrap_or(req);
        return class - (req - size);
    }
    (size + PAGE - 1) & !(PAGE - 1)
}

/// [`GSHIFT_COUNT`].
fn b_shift_count(vm: &mut VM, argc: u8) -> Value {
    let count = pop_args(vm, argc)
        .into_iter()
        .next()
        .unwrap_or(Value::Undef);
    if count.to_int() < 0 {
        runtime_panic(vm, "negative shift amount");
    }
    count
}

/// [`GPRINT_TEXT`].
fn b_print_text(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let rendered = args.first().cloned().unwrap_or(Value::Undef);
    let operand = args.get(1).cloned().unwrap_or(Value::Undef);
    if matches!(unname(&operand), Value::Str(_)) || !matches!(rendered, Value::Str(_)) {
        return rendered;
    }
    Value::Obj(heap_alloc(HostObj::Named {
        ty: PRINT_TEXT_TY.to_string(),
        inner: rendered,
    }))
}

/// [`GSHOWN`]. An operand no method rendered comes back as it is.
fn b_shown(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let text = args.first().cloned().unwrap_or(Value::Undef);
    let operand = args.get(1).cloned().unwrap_or(Value::Undef);
    let rendered = match (&text, &operand) {
        (Value::Obj(a), Value::Obj(b)) => a != b,
        (Value::Obj(_), _) | (_, Value::Obj(_)) => true,
        _ => false,
    };
    match rendered {
        true => Value::Obj(heap_alloc(HostObj::Shown { text, operand })),
        false => operand,
    }
}

/// The rendered text and the operand of a [`HostObj::Shown`].
fn shown_parts(v: &Value) -> Option<(Value, Value)> {
    let Value::Obj(id) = v else { return None };
    HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::Shown { text, operand }) => Some((text.clone(), operand.clone())),
        _ => None,
    })
}

/// The `HostObj::Named` tag [`b_print_text`] puts on rendered text. The text
/// prints as itself everywhere; only `Print` spacing sees it is not a string.
const PRINT_TEXT_TY: &str = "$text";

/// [`GNIL_BOX`].
fn b_nil_box(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let inner = args.first().cloned().unwrap_or(Value::Undef);
    if !matches!(inner, Value::Undef) {
        return inner;
    }
    let ty = args.get(1).map(go_str).unwrap_or_default();
    Value::Obj(heap_alloc(HostObj::Named { ty, inner }))
}

/// [`GSLICE_TO_ARRAY`].
fn b_slice_to_array(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let n = args.get(1).map_or(0, Value::to_int).max(0) as usize;
    let elem_ty = args.get(2).map(go_str).unwrap_or_default();
    let len = match args.first() {
        Some(Value::Obj(id)) => slice_backing(*id).map_or(0, |(_, _, l)| l),
        _ => 0,
    };
    if len < n {
        runtime_panic(
            vm,
            format!(
                "cannot convert slice with length {len} to array or pointer to array with length {n}"
            ),
        );
        return Value::Undef;
    }
    let id = match args.first() {
        Some(Value::Obj(id)) => *id,
        _ => 0,
    };
    // The two-operand form is `(*[N]T)(s)`: a pointer to an array sharing the
    // slice's backing.
    if args.len() == 2 {
        let (backing, offset, _) = slice_backing(id).unwrap_or((id, 0, 0));
        let target = heap_alloc(HostObj::SliceView {
            backing,
            offset,
            len: n,
            cap: n,
        });
        return Value::Obj(heap_alloc(HostObj::Ptr { target }));
    }
    let elems: Vec<Value> = (0..n)
        .map(|i| value_copy(slice_get(id, i).unwrap_or(Value::Undef), &elem_ty))
        .collect();
    Value::Obj(heap_alloc(HostObj::slice(elems)))
}

/// [`GZERO_OF`].
fn b_zero_of(vm: &mut VM, argc: u8) -> Value {
    zero_of(&pop_args(vm, argc).first().map(go_str).unwrap_or_default())
}

/// The zero value of the written type `ty`, `undef` for a pointer, func,
/// channel, interface or unknown name.
fn zero_of(ty: &str) -> Value {
    let ty = underlying_ty(ty);
    match ty.as_str() {
        "int" | "int8" | "int16" | "int32" | "int64" | "uint" | "uint8" | "uint16" | "uint32"
        | "uint64" | "uintptr" | "byte" | "rune" => Value::Int(0),
        "float32" | "float64" => Value::Float(0.0),
        "string" => Value::str(String::new()),
        "bool" => Value::bool(false),
        t if t.starts_with("[]") || t.starts_with("map[") => typed_nil(t),
        t => {
            if let Some((n, elem)) = t.strip_prefix('[').and_then(|r| r.split_once(']')) {
                let elems = (0..n.parse().unwrap_or(0)).map(|_| zero_of(elem)).collect();
                return Value::Obj(heap_alloc(HostObj::Slice {
                    elems,
                    arr_ty: Some(go_type_spelling(t)),
                    elem_ty: None,
                }));
            }
            let Some(decl) = STRUCT_FIELD_TYPES.with(|s| s.borrow().get(t).cloned()) else {
                return Value::Undef;
            };
            let fields = decl.into_iter().map(|(f, fty)| {
                let zero = zero_of(&fty);
                (f, zero)
            });
            let fields = fields.collect();
            Value::Obj(heap_alloc(HostObj::Struct {
                type_name: ty.clone(),
                fields,
                by_ref: false,
            }))
        }
    }
}

/// [`GTIME_NOW`].
fn b_time_now(_vm: &mut VM, _argc: u8) -> Value {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    Value::Int(d.as_nanos() as i64)
}

thread_local! {
    /// When the process's monotonic clock started: the zero of [`GTIME_MONO`].
    static CLOCK_START: std::time::Instant = std::time::Instant::now();
}

/// [`GTIME_MONO`].
fn b_time_mono(_vm: &mut VM, _argc: u8) -> Value {
    Value::Int(CLOCK_START.with(|s| s.elapsed().as_nanos() as i64))
}

/// [`GTIME_SLEEP`].
fn b_time_sleep(vm: &mut VM, argc: u8) -> Value {
    let ns = pop_args(vm, argc).first().map_or(0, Value::to_int);
    if ns > 0 {
        std::thread::sleep(std::time::Duration::from_nanos(ns as u64));
    }
    Value::Undef
}

/// [`GNIL_RECV`].
fn b_nil_recv(vm: &mut VM, argc: u8) -> Value {
    if matches!(pop_args(vm, argc).first(), Some(Value::Undef) | None) {
        runtime_panic(vm, "invalid memory address or nil pointer dereference");
    }
    Value::Undef
}

/// [`GADDR_FIELD`].
fn b_addr_field(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let name = args.get(1).map(go_str).unwrap_or_default();
    let Some(Value::Obj(id)) = args.first().cloned() else {
        runtime_panic(vm, "invalid memory address or nil pointer dereference");
        return Value::Undef;
    };
    let id = follow(id);
    let owner = HEAP.with(|h| {
        let h = h.borrow();
        match h.get(id as usize) {
            Some(HostObj::Struct { fields, .. }) if !fields.iter().any(|(f, _)| *f == name) => {
                embedded_field_owner(&h, id, &name).unwrap_or(id)
            }
            _ => id,
        }
    });
    addr_ref(
        (owner, name.clone()),
        HostObj::FieldRef {
            obj: owner,
            field: name,
        },
    )
}

/// [`GADDR_ELEM`].
fn b_addr_elem(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let i = args.get(1).map(Value::to_int).unwrap_or(0);
    let Some(Value::Obj(id)) = args.first().cloned() else {
        runtime_panic(vm, "invalid memory address or nil pointer dereference");
        return Value::Undef;
    };
    match slice_backing(id) {
        Some((backing, offset, len)) if i >= 0 && (i as usize) < len => {
            let pos = offset + i as usize;
            addr_ref(
                (backing, format!("#{pos}")),
                HostObj::ElemRef { backing, pos },
            )
        }
        Some((_, _, len)) => {
            runtime_panic(vm, format!("index out of range [{i}] with length {len}"));
            Value::Undef
        }
        None => {
            runtime_panic(vm, "invalid memory address or nil pointer dereference");
            Value::Undef
        }
    }
}

/// The pointer handle for `key`, allocating `obj` the first time it is asked.
fn addr_ref(key: (u32, String), obj: HostObj) -> Value {
    if let Some(id) = ADDR_REFS.with(|r| r.borrow().get(&key).copied()) {
        return Value::Obj(id);
    }
    let id = heap_alloc(obj);
    ADDR_REFS.with(|r| r.borrow_mut().insert(key, id));
    Value::Obj(id)
}

/// The value a scalar pointer object addresses: the variable's cell, a struct
/// field or a slice element. `None` for any other handle.
fn scalar_ref_get(id: u32) -> Option<Value> {
    HEAP.with(|h| {
        let h = h.borrow();
        match h.get(id as usize)? {
            HostObj::Cell(v) => Some(v.clone()),
            HostObj::FieldRef { obj, field } => match h.get(*obj as usize)? {
                HostObj::Struct { fields, .. } => fields
                    .iter()
                    .find(|(f, _)| f == field)
                    .map(|(_, v)| v.clone()),
                _ => None,
            },
            HostObj::ElemRef { backing, pos } => match h.get(*backing as usize)? {
                HostObj::Slice { elems, .. } => elems.get(*pos).cloned(),
                _ => None,
            },
            _ => None,
        }
    })
}

/// Store `val` through a scalar pointer object; whether `id` was one.
fn scalar_ref_set(id: u32, val: &Value) -> bool {
    HEAP.with(|h| {
        let mut h = h.borrow_mut();
        let (obj, kind) = match h.get(id as usize) {
            Some(HostObj::Cell(_)) => (id, None),
            Some(HostObj::FieldRef { obj, field }) => (*obj, Some(Ok(field.clone()))),
            Some(HostObj::ElemRef { backing, pos }) => (*backing, Some(Err(*pos))),
            _ => return false,
        };
        match (h.get_mut(obj as usize), kind) {
            (Some(HostObj::Cell(slot)), None) => *slot = val.clone(),
            (Some(HostObj::Struct { fields, .. }), Some(Ok(name))) => {
                match fields.iter_mut().find(|(f, _)| *f == name) {
                    Some(slot) => slot.1 = val.clone(),
                    None => fields.push((name, val.clone())),
                }
            }
            (Some(HostObj::Slice { elems, .. }), Some(Err(pos))) if pos < elems.len() => {
                elems[pos] = val.clone();
            }
            _ => return false,
        }
        true
    })
}

/// [`GCHAN_HANDLE`].
fn b_chan_handle(vm: &mut VM, argc: u8) -> Value {
    match pop_args(vm, argc).into_iter().next() {
        Some(Value::Undef) | None => Value::Int(-1),
        Some(ch) => ch,
    }
}

/// [`GDEREF`] — `*p`: read through a pointer to a non-struct value, or step
/// from an `&x` pointer object to the variable's own handle, so the result is
/// the value `x` rather than a pointer to it.
fn b_deref(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let p = args.into_iter().next().unwrap_or(Value::Undef);
    // `*p` of a nil pointer.
    if matches!(p, Value::Undef) {
        runtime_panic(vm, "invalid memory address or nil pointer dereference");
        return Value::Undef;
    }
    let Value::Obj(id) = p else { return p };
    if let Some(v) = scalar_ref_get(id) {
        return v;
    }
    HEAP.with(|h| match h.borrow().get(id as usize) {
        Some(HostObj::Ptr { target }) => Value::Obj(*target),
        _ => p.clone(),
    })
}

/// The pointer object inside a `*T` interface box of a defined scalar type,
/// with that type's underlying basic type.
fn scalar_defined_ptr(v: &Value) -> Option<(u32, String)> {
    let Value::Obj(id) = v else { return None };
    let (ty, inner) = HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::Named { ty, inner }) => Some((ty.clone(), inner.clone())),
        _ => None,
    })?;
    let pointee = ty.strip_prefix('*')?;
    let kind = underlying_ty(pointee);
    let Value::Obj(cell) = inner else { return None };
    (kind != pointee && scalar_ref_get(cell).is_some()).then_some((cell, kind))
}

/// [`GPTR_ELEM_KIND`].
fn b_ptr_elem_kind(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let kind = args.first().and_then(scalar_defined_ptr).map(|(_, k)| k);
    Value::str(kind.unwrap_or_default())
}

/// [`GPTR_ELEM_SET`].
fn b_ptr_elem_set(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    if let (Some((cell, _)), Some(v)) = (args.first().and_then(scalar_defined_ptr), args.get(1)) {
        scalar_ref_set(cell, &unname(v));
    }
    Value::Undef
}

/// [`GUNNAME`] — the value inside an interface box.
fn b_unname(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    raw_value(args.first().unwrap_or(&Value::Undef))
}

/// The value inside an interface box as the program computes with it: out of the
/// [`HostObj::Named`] tag and out of the `float32` / unsigned 64-bit box that
/// tag holds for display.
fn raw_value(v: &Value) -> Value {
    let v = named_parts(v).map_or_else(|| v.clone(), |(_, inner)| inner);
    if let Some(n) = unbox_u64(&v) {
        return Value::Int(n as i64);
    }
    unbox_f32(&v).map_or(v, |f| Value::Float(f64::from(f)))
}

/// The value inside a [`HostObj::Named`] tag, or the value itself. Every part of
/// the formatter but `%T` and `%#v` reads through the tag: a defined type is its
/// base at run time, so it prints, distributes and coerces as the base does.
///
/// A boxed slice or map comes out with its written element types on it, as a
/// statically typed `fmt` operand does ([`GELEM_TAG`]): they decide whether a
/// verb reads it as text or element by element.
pub(crate) fn unname(v: &Value) -> Value {
    match named_parts(v) {
        Some((ty, inner)) => tag_elem_ty(&inner, &underlying_ty(&ty)),
        None => v.clone(),
    }
}

/// The type name and value of an interface box, or `None` for any other value.
fn named_parts(v: &Value) -> Option<(String, Value)> {
    let Value::Obj(id) = v else { return None };
    HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::Named { ty, inner }) => Some((ty.clone(), inner.clone())),
        _ => None,
    })
}

/// [`GELEM_TAG`] — stamp the written element type on every slice inside a `fmt`
/// argument. Stack `[value, type]`, where `type` is the operand's written type.
fn b_elem_tag(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let v = args.first().cloned().unwrap_or(Value::Undef);
    let ty = args.get(1).map(go_str).unwrap_or_default();
    // A `*[]T` / `*map[K]V` operand is tagged through its pointee, and the copy
    // is pointed at again so `fmt` still writes the `&`.
    if let Value::Obj(id) = &v {
        if pointee_id(*id).is_some() {
            let tagged = tag_elem_ty(&Value::Obj(follow(*id)), &ty);
            return match tagged {
                Value::Obj(t) => Value::Obj(heap_alloc(HostObj::Ptr { target: t })),
                other => other,
            };
        }
    }
    // The tag is applied when the call has all its operands (see
    // [`HostObj::ElemTagged`]); a nil composite has nothing to rebuild.
    if nil_composite_kind(&v).is_some() || !matches!(v, Value::Obj(_)) {
        return v;
    }
    Value::Obj(heap_alloc(HostObj::ElemTagged { inner: v, ty }))
}

/// Rebuild `v` with each slice node carrying the element type `ty` names at that
/// depth. Like the width boxes, the result is a display copy: the program's own
/// slice keeps no tag, so nothing it can observe changes.
fn tag_elem_ty(v: &Value, ty: &str) -> Value {
    let Some(elem) = elem_ty_spelling(ty) else {
        return v.clone();
    };
    // A nil slice or map is not a rebuildable composite: it prints as `[]` /
    // `map[]` but `%#v` names it `[]int(nil)`, which only the nil object knows.
    if nil_composite_kind(v).is_some() {
        return v.clone();
    }
    if let Some(pairs) = map_pairs(v) {
        let key = key_ty_spelling(ty).unwrap_or_default();
        let tagged = pairs
            .into_iter()
            .map(|(k, val)| (tag_elem_ty(&k, &key), tag_elem_ty(&val, &elem)))
            .collect();
        return Value::Obj(heap_alloc(HostObj::Map(GoMap::from_pairs(tagged))));
    }
    let Some(es) = slice_elems(v) else {
        return v.clone();
    };
    let elems: Vec<Value> = es.iter().map(|e| tag_elem_ty(e, &elem)).collect();
    // The rebuild keeps the `[N]T` tag, or `%T` on a tagged array would fall
    // back to naming it a slice.
    let arr_ty = match v {
        Value::Obj(id) => HEAP.with(|h| match h.borrow().get(*id as usize) {
            Some(HostObj::Slice { arr_ty, .. }) => arr_ty.clone(),
            _ => None,
        }),
        _ => None,
    };
    Value::Obj(heap_alloc(HostObj::Slice {
        elems,
        arr_ty,
        elem_ty: Some(elem),
    }))
}

/// The elements of a slice value (materialising a sub-slice view), or `None`
/// when the value is not a slice. Lets a verb distribute over a slice the way
/// `fmt` does for `%d`/`%x`.
pub(crate) fn slice_elems(v: &Value) -> Option<Vec<Value>> {
    let Value::Obj(id) = v else { return None };
    HEAP.with(|h| {
        let h = h.borrow();
        match h.get(*id as usize) {
            Some(HostObj::Slice { elems: a, .. }) => Some(a.clone()),
            Some(HostObj::SliceView {
                backing,
                offset,
                len,
                ..
            }) => match h.get(*backing as usize) {
                Some(HostObj::Slice { elems: a, .. }) => Some(a[*offset..*offset + *len].to_vec()),
                _ => Some(Vec::new()),
            },
            Some(HostObj::Nil {
                kind: NilKind::Slice,
                ..
            }) => Some(Vec::new()),
            _ => None,
        }
    })
}

/// A value's bytes for the text-oriented verbs (`%s`, `%q`): a string's UTF-8,
/// or a slice whose elements are all byte-valued integers — go-rs has no static
/// element type, so a `[]byte` is recognised by its contents. A slice holding
/// anything outside `0..=255` is not text and yields `None`.
pub(crate) fn bytes_of(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Str(s) => Some(s.as_str().as_bytes().to_vec()),
        _ => {
            let es = slice_elems(v)?;
            es.iter()
                .map(|e| match e {
                    Value::Int(n) if (0..=255).contains(n) => Some(*n as u8),
                    _ => None,
                })
                .collect()
        }
    }
}

thread_local! {
    /// How many composites [`obj_str_mode`] is currently inside. `%#v` names a
    /// byte slice `[]byte` only as the operand itself — Go's `printArg` has a
    /// `[]byte` case — and `[]uint8` (its reflected type) at any depth below.
    static FMT_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Holds one level of [`FMT_DEPTH`] for as long as it lives.
struct FmtDepthGuard;

impl FmtDepthGuard {
    /// Enter a composite, returning the guard and the depth it was entered at
    /// (0 for the operand itself).
    fn enter() -> (Self, usize) {
        let depth = FMT_DEPTH.with(|d| {
            let n = d.get();
            d.set(n + 1);
            n
        });
        (FmtDepthGuard, depth)
    }
}

impl Drop for FmtDepthGuard {
    fn drop(&mut self) {
        FMT_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// The `%#v` name of a byte slice entered at `depth`.
fn byte_slice_name(depth: usize) -> &'static str {
    if depth == 0 {
        "[]byte"
    } else {
        "[]uint8"
    }
}

/// Format a heap object the way Go's `%v` does: `[e0 e1 …]` for a slice,
/// `map[k0:v0 …]` (keys sorted, as Go's fmt does) for a map, `{f0 f1 …}` for a
/// struct.
fn obj_str_mode(id: u32, mode: FmtMode) -> String {
    let (_guard, depth) = FmtDepthGuard::enter();
    // `%#v` uses Go source syntax: a typed composite literal, `, `-separated,
    // with every element itself in Go syntax. `%v`/`%+v` use the space-separated
    // display forms, differing only in whether struct fields are named.
    let sharp = mode == FmtMode::SharpV;
    let sep = if sharp { ", " } else { " " };
    let elems = |vs: &[Value]| -> String {
        vs.iter()
            .map(|v| go_str_mode(v, mode))
            .collect::<Vec<_>>()
            .join(sep)
    };
    // Go's `printValue` writes a pointer *operand* to an array, slice, struct
    // or map as `&` and the value it points at; nested one level down it is a
    // hex address, which is not reproducible, so only depth 0 takes the form.
    // A `*T` interface box of a defined slice or map (`emit_iface_box`) holds
    // the pointer itself, and prints as that pointer does.
    let amp = depth == 0
        && (pointer_to_composite(&Value::Obj(id))
            || HEAP.with(|h| match h.borrow().get(id as usize) {
                Some(HostObj::Named { ty, inner }) => {
                    ty.starts_with('*') && pointer_to_composite(inner)
                }
                _ => false,
            }));
    let id = follow(id);
    let body = HEAP.with(|h| {
        let h = h.borrow();
        match h.get(id as usize) {
            // Unreachable: `follow` resolved any pointer above.
            Some(HostObj::Ptr { .. }) => String::new(),
            Some(HostObj::Slice {
                elems: a,
                arr_ty,
                elem_ty,
                ..
            }) => {
                if !sharp {
                    return format!("[{}]", elems(a));
                }
                // `%#v` of a byte slice writes Go source for one: the alias name
                // `[]byte` for the operand itself, `[]uint8` nested (see
                // `FMT_DEPTH`), and hex element literals.
                // An array of bytes is the same literal under its array type
                // name; either way each element is `%#x` with no padding.
                let array_of_bytes = arr_ty
                    .as_deref()
                    .and_then(|t| t.split_once(']'))
                    .is_some_and(|(_, e)| is_byte_elem(e));
                if array_of_bytes || elem_ty.as_deref().is_some_and(is_byte_elem) {
                    let bytes: Vec<String> =
                        a.iter().map(|e| format!("{:#x}", e.to_int())).collect();
                    let name = match arr_ty {
                        Some(t) => go_type_spelling(t),
                        None => byte_slice_name(depth).to_string(),
                    };
                    return format!("{name}{{{}}}", bytes.join(", "));
                }
                // The written element type is what `%#v` reads for a nil
                // interface, pointer, func or channel element and for an
                // unsigned one (see `sharp_typed`).
                let declared = elem_ty
                    .clone()
                    .or_else(|| arr_ty.as_deref().and_then(elem_ty_spelling));
                let shown = match declared {
                    Some(e) => a
                        .iter()
                        .map(|v| sharp_typed(v, &e))
                        .collect::<Vec<_>>()
                        .join(sep),
                    None => elems(a),
                };
                format!("{}{{{}}}", go_type_name(&Value::Obj(id)), shown)
            }
            Some(HostObj::SliceView {
                backing,
                offset,
                len,
                ..
            }) => {
                let (view, declared) = match h.get(*backing as usize) {
                    Some(HostObj::Slice {
                        elems: a, elem_ty, ..
                    }) => (a[*offset..*offset + *len].to_vec(), elem_ty.clone()),
                    _ => (Vec::new(), None),
                };
                if sharp {
                    let shown = match declared {
                        Some(e) => view
                            .iter()
                            .map(|v| sharp_typed(v, &e))
                            .collect::<Vec<_>>()
                            .join(sep),
                        None => elems(&view),
                    };
                    format!("{}{{{}}}", go_type_name(&Value::Obj(id)), shown)
                } else {
                    format!("[{}]", elems(&view))
                }
            }
            Some(HostObj::Map(m)) => {
                let pairs = m.iter().map(|(k, v)| (k.clone(), k.clone(), v.clone()));
                let body = map_body(pairs.collect(), mode, sep);
                if sharp {
                    format!("{}{{{}}}", go_type_name(&Value::Obj(id)), body)
                } else {
                    format!("map[{body}]")
                }
            }
            Some(HostObj::MapShown { pairs, .. }) => {
                format!("map[{}]", map_body(pairs.clone(), mode, sep))
            }
            // A `float32` prints its own width's shortest decimal.
            Some(HostObj::F32(f)) => format_float32(*f),
            // An unsigned 64-bit integer prints its unsigned digits — in hex
            // under `%#v`, as every unsigned integer does there.
            Some(HostObj::U64 { val, .. }) if sharp => format!("{val:#x}"),
            Some(HostObj::U64 { val, .. }) => val.to_string(),
            // Only reachable if a receive site failed to map the sentinel away;
            // it stands for "no value", which is what Go's nil prints as.
            Some(HostObj::ChanClosed) => "<nil>".to_string(),
            // `pop_args` expands a spread marker before any builtin sees it, so
            // reaching here means one leaked past a non-builtin path; render the
            // operands it stands for, space-separated as an argument list.
            Some(HostObj::Spread(xs)) => xs
                .iter()
                .map(|x| go_str_mode(x, mode))
                .collect::<Vec<_>>()
                .join(" "),
            // Go prints a nil slice as `[]` and a nil map as `map[]` — the same
            // as an empty one — and `%#v` as the type followed by `(nil)`.
            Some(HostObj::Nil { kind, ty }) => match (mode, kind) {
                (FmtMode::SharpV, _) => match elem_ty_spelling(ty) {
                    Some(e) if *kind == NilKind::Slice && is_byte_elem(&e) => {
                        format!("{}(nil)", byte_slice_name(depth))
                    }
                    _ => format!("{}(nil)", go_type_spelling(ty)),
                },
                (_, NilKind::Slice) => "[]".to_string(),
                (_, NilKind::Map) => "map[]".to_string(),
            },
            Some(HostObj::Struct {
                type_name, fields, ..
            }) => match mode {
                FmtMode::V | FmtMode::PlusV => STRUCT_FIELD_TYPES.with(|t| {
                    let t = t.borrow();
                    let declared = t.get(type_name.as_str());
                    let parts: Vec<String> = fields
                        .iter()
                        .map(|(n, v)| {
                            let ty = declared.and_then(|d| d.iter().find(|(f, _)| f == n));
                            let text = match ty {
                                Some((_, ty)) => declared_text(v, ty, mode),
                                None => go_str_mode(v, mode),
                            };
                            match mode {
                                FmtMode::PlusV => format!("{n}:{text}"),
                                _ => text,
                            }
                        })
                        .collect();
                    format!("{{{}}}", parts.join(" "))
                }),
                FmtMode::SharpV => {
                    let declared = STRUCT_FIELD_TYPES.with(|t| {
                        t.borrow()
                            .get(type_name.as_str())
                            .cloned()
                            .unwrap_or_default()
                    });
                    let parts: Vec<String> = fields
                        .iter()
                        .map(|(n, v)| {
                            // The declared type names a nil pointer, func,
                            // channel or interface field and makes an unsigned
                            // one hex (see `sharp_typed`).
                            match declared.iter().find(|(f, _)| f == n) {
                                Some((_, ty)) => format!("{n}:{}", sharp_typed(v, ty)),
                                None => format!("{n}:{}", go_str_mode(v, mode)),
                            }
                        })
                        .collect();
                    format!(
                        "{}{{{}}}",
                        struct_type_text(id, type_name),
                        parts.join(", ")
                    )
                }
            },
            // Go prints a function value as a hex pointer; a fixed marker suffices.
            Some(HostObj::Closure { .. }) => "<func>".to_string(),
            Some(HostObj::Shown { text, .. }) => go_str_mode(text, mode),
            // A cell is an internal box; render its contents (a captured value).
            Some(HostObj::Cell(v)) => go_str_mode(v, mode),
            Some(HostObj::ElemTagged { inner, ty }) => go_str_mode(&tag_elem_ty(inner, ty), mode),
            Some(HostObj::FieldRef { .. } | HostObj::ElemRef { .. }) => {
                scalar_ref_get(id).map_or_else(String::new, |v| go_str_mode(&v, mode))
            }
            // A defined type prints as its base — except under `%#v`, where a
            // composite is written as a typed literal and the type is the
            // defined name (`main.mySlice{1, 2}`). A scalar's `%#v` carries no
            // type at all, so it needs nothing.
            // A typed nil pointer, func or channel: `%#v` writes the type.
            Some(HostObj::Named { ty, inner })
                if sharp
                    && matches!(inner, Value::Undef)
                    && (ty.starts_with('*')
                        || ty.starts_with("func")
                        || ty.starts_with("chan ")) =>
            {
                format!("({})(nil)", go_type_spelling(ty))
            }
            Some(HostObj::Named { ty, inner }) if sharp => named_sharp(ty, inner),
            // `Lookup(nil)` is a nil map of a defined type, which prints empty.
            Some(HostObj::Named {
                ty,
                inner: Value::Undef,
            }) if underlying_ty(ty).starts_with("map[") => "map[]".to_string(),
            Some(HostObj::Named {
                ty,
                inner: Value::Undef,
            }) if underlying_ty(ty).starts_with("[]") => "[]".to_string(),
            Some(HostObj::Named { ty, inner }) => declared_text(inner, ty, mode),
            None => "<nil>".to_string(),
        }
    });
    if amp {
        format!("&{body}")
    } else {
        body
    }
}

/// `%#v` of a value boxed with its static type `ty` ([`HostObj::Named`]).
///
/// An unsigned integer is hex. A map is written as a literal of `ty` with each
/// key and value rendered against the key and value types `ty` declares, since
/// the map object itself records neither. A nil map or slice of a defined type
/// is `main.T(nil)`. Any other composite is its own `%#v` with the type name
/// replaced by `ty` (`main.mySlice{1, 2}`); a scalar's carries no type at all.
fn named_sharp(ty: &str, inner: &Value) -> String {
    if let Value::Int(n) = inner {
        if is_unsigned_ty(ty) {
            return format!("{:#x}", *n as u64);
        }
    }
    if nil_composite_kind(inner).is_some() && is_defined_ty(ty) {
        return format!("{}(nil)", go_type_spelling(ty));
    }
    // `Lookup(nil)` converts to a nil that is not a map object at all.
    if matches!(inner, Value::Undef) && is_defined_ty(ty) {
        let under = underlying_ty(ty);
        let spelled = go_type_spelling(ty);
        return match under.starts_with('*')
            || under.starts_with("func")
            || under.starts_with("chan ")
        {
            true => format!("({spelled})(nil)"),
            false => format!("{spelled}(nil)"),
        };
    }
    let under = underlying_ty(ty);
    if let (Some(pairs), Some(kt), Some(vt)) = (
        map_pairs(inner),
        key_ty_spelling(&under),
        elem_ty_spelling(&under),
    ) {
        let mut rows: Vec<(Value, String)> = pairs
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    format!("{}:{}", sharp_typed(k, &kt), sharp_typed(v, &vt)),
                )
            })
            .collect();
        rows.sort_by(|a, b| map_key_cmp(&a.0, &b.0));
        let body: Vec<String> = rows.into_iter().map(|(_, r)| r).collect();
        return format!("{}{{{}}}", go_type_spelling(ty), body.join(", "));
    }
    let body = go_str_mode(inner, FmtMode::SharpV);
    let composite = slice_elems(inner).is_some() || map_pairs(inner).is_some();
    match body.find('{').filter(|_| composite) {
        Some(i) => format!("{}{}", go_type_spelling(ty), &body[i..]),
        None => body,
    }
}

/// How `%#v` writes a nil value of declared type `ty`: `(*T)(nil)` for a
/// pointer, func or channel, and `T(nil)` for an interface.
fn sharp_nil(ty: &str) -> String {
    let spelled = go_type_spelling(ty);
    if ty.starts_with('*') || ty.starts_with("func") || ty.starts_with("chan ") {
        return format!("({spelled})(nil)");
    }
    match ty {
        "any" | "interface{}" | "interface {}" => "interface {}(nil)".to_string(),
        _ => format!("{spelled}(nil)"),
    }
}

/// Whether `v` is a pointer to an array, slice, struct or map — the operand
/// Go's `printValue` writes as `&` and the value pointed at.
fn pointer_to_composite(v: &Value) -> bool {
    match v {
        Value::Obj(id) => ptr_identity(v).is_some() && points_at_composite(follow(*id)),
        _ => false,
    }
}

/// Whether the heap object `id` is one Go's `printValue` writes behind `&`
/// when a pointer to it is the operand: an array, slice, struct or map.
fn points_at_composite(id: u32) -> bool {
    HEAP.with(|h| match h.borrow().get(id as usize) {
        Some(
            HostObj::Struct { .. }
            | HostObj::Slice { .. }
            | HostObj::SliceView { .. }
            | HostObj::Map(_)
            | HostObj::Nil { .. },
        ) => true,
        Some(HostObj::Named { inner, .. }) => {
            slice_elems(inner).is_some() || map_pairs(inner).is_some()
        }
        _ => false,
    })
}

/// Order two rendered map keys the way `fmt` orders the underlying values:
/// numerically when both parse as numbers, lexicographically otherwise. Plain
/// string sorting would put `10` before `9`.
/// The `k:v` pairs of a printed map, joined by `sep`. `fmt` sorts map keys so
/// map output is deterministic, on the key values rather than their text — so
/// each pair is `(sort key, shown key, shown value)`, which differ only for a
/// [`HostObj::MapShown`] key rendered through its `String()`.
fn map_body(pairs: Vec<(Value, Value, Value)>, mode: FmtMode, sep: &str) -> String {
    let mut pairs = pairs;
    pairs.sort_by(|a, b| map_key_cmp(&a.0, &b.0));
    pairs
        .iter()
        .map(|(_, k, v)| format!("{}:{}", go_str_mode(k, mode), go_str_mode(v, mode)))
        .collect::<Vec<_>>()
        .join(sep)
}

/// The order `fmt` prints map keys in (`internal/fmtsort`): numbers by value
/// with NaN first, strings bytewise, `false` before `true`, structs and arrays
/// element by element.
fn map_key_cmp(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let plain = |v: &Value| match v {
        Value::Obj(id) => HEAP.with(|h| match h.borrow().get(*id as usize) {
            Some(HostObj::Named { inner, .. }) => inner.clone(),
            Some(HostObj::F32(f)) => Value::Float(f64::from(*f)),
            _ => v.clone(),
        }),
        _ => v.clone(),
    };
    let unsigned = |v: &Value| match v {
        Value::Obj(id) => HEAP.with(|h| match h.borrow().get(*id as usize) {
            Some(HostObj::U64 { val, .. }) => Some(*val),
            _ => None,
        }),
        Value::Int(n) => u64::try_from(*n).ok(),
        _ => None,
    };
    let parts = |v: &Value| match v {
        Value::Obj(id) => HEAP.with(|h| match h.borrow().get(*id as usize) {
            Some(HostObj::Struct { fields, .. }) => {
                Some(fields.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>())
            }
            Some(HostObj::Slice { elems, .. }) => Some(elems.clone()),
            _ => None,
        }),
        _ => None,
    };
    let (a, b) = (plain(a), plain(b));
    match (&a, &b) {
        (Value::Str(x), Value::Str(y)) => x.as_str().cmp(y.as_str()),
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y).unwrap_or_else(|| {
            // NaN sorts before every number.
            y.is_nan().cmp(&x.is_nan())
        }),
        _ => match (unsigned(&a), unsigned(&b), parts(&a), parts(&b)) {
            (Some(x), Some(y), _, _) => x.cmp(&y),
            (_, _, Some(x), Some(y)) => x
                .iter()
                .zip(&y)
                .map(|(x, y)| map_key_cmp(x, y))
                .find(|o| *o != Ordering::Equal)
                .unwrap_or(Ordering::Equal),
            _ => go_str_mode(&a, FmtMode::V).cmp(&go_str_mode(&b, FmtMode::V)),
        },
    }
}

/// The text of a value declared `ty`, under `%v` and `%+v`. A `float32` and an
/// unsigned 64-bit integer do not carry their width, so a struct field, element
/// or map entry of one is printed by its declared type.
fn declared_text(v: &Value, ty: &str, mode: FmtMode) -> String {
    let under = underlying_ty(ty);
    match (v, under.as_str()) {
        (Value::Float(f), "float32") => return format_float32(*f as f32),
        (Value::Int(n), "uint64" | "uint" | "uintptr") => return (*n as u64).to_string(),
        _ => {}
    }
    let Some(elem) = elem_ty_spelling(&under) else {
        return go_str_mode(v, mode);
    };
    if let Some(mut pairs) = map_pairs(v) {
        let key = key_ty_spelling(&under).unwrap_or_default();
        pairs.sort_by(|a, b| map_key_cmp(&a.0, &b.0));
        let body: Vec<String> = pairs
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}:{}",
                    declared_text(k, &key, mode),
                    declared_text(v, &elem, mode)
                )
            })
            .collect();
        return format!("map[{}]", body.join(" "));
    }
    match slice_elems(v) {
        Some(es) => {
            let body: Vec<String> = es.iter().map(|e| declared_text(e, &elem, mode)).collect();
            format!("[{}]", body.join(" "))
        }
        None => go_str_mode(v, mode),
    }
}

/// Go prints floats via `strconv.FormatFloat(f, 'g', -1, 64)`: shortest exact
/// decimal, whole values without a fractional part (`3`, not `3.0`), and
/// `+Inf`/`-Inf`/`NaN` for the non-finite cases.
pub(crate) fn format_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f < 0.0 { "-Inf" } else { "+Inf" }.to_string();
    }
    // Go's `ftoa` shortest-`g` path picks the `%e` form when the decimal
    // exponent is `< -4` or `>= 6`, and the `%f` form otherwise (strconv/ftoa.go
    // sets `eprec = 6` for the shortest case). So `999999` prints as `999999`
    // but `1000000` prints as `1e+06`, and `0.0001` stays decimal while
    // `0.00001` becomes `1e-05`.
    let (mant, exp) = shortest_sci(f);
    if !(-4..6).contains(&exp) {
        format_e(&mant, exp, 'e')
    } else {
        plain_form(&mant, exp)
    }
}

/// Go's `strconv.FormatFloat(f, 'g', -1, 32)` — the same rendering as
/// [`format_float`], but the shortest decimal is computed against **32-bit**
/// precision. That is the whole difference: the `f64` nearest `1/3` prints as
/// `0.3333333333333333` at 64 bits and `0.33333334` at 32.
pub(crate) fn format_float32(f: f32) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f < 0.0 { "-Inf" } else { "+Inf" }.to_string();
    }
    let (mant, exp) = shortest_sci_32(f);
    if !(-4..6).contains(&exp) {
        format_e(&mant, exp, 'e')
    } else {
        plain_form(&mant, exp)
    }
}

/// A finite `f32`'s shortest round-tripping decimal mantissa and exponent.
///
/// Rust's `{:e}` picks the same *length* Go does — both emit the shortest
/// decimal that round-trips — but breaks a tie the other way, so the result is
/// passed through [`go_even_tie`].
fn shortest_sci_32(f: f32) -> (String, i32) {
    let s = format!("{f:e}");
    let (mant, exp) = s.split_once('e').unwrap_or((s.as_str(), "0"));
    (go_even_tie(mant, f), exp.parse().unwrap_or(0))
}

/// Go breaks a shortest-decimal tie towards the **even** last digit; Rust's
/// formatter breaks it away from zero. They can only differ when Rust's last
/// digit is odd, so only then is the exact expansion consulted — and a tie is
/// exactly "the digits past the shortest form are a single 5".
///
/// `float32(4025693.25)` is such a value: Go prints `4.0256932e+06`, Rust
/// `4.0256933e+06`.
fn go_even_tie(mant: &str, f: f32) -> String {
    let Some(last) = mant.chars().last() else {
        return mant.to_string();
    };
    if !matches!(last, '1' | '3' | '5' | '7' | '9') {
        return mant.to_string();
    }
    let digits: String = mant.chars().filter(char::is_ascii_digit).collect();
    let exact = exact_sig_digits(f);
    // A tie: one more exact digit than the shortest form, and it is a 5 over the
    // shortest form's *lower* neighbour (Rust rounded up to reach `digits`).
    let lower = format!("{}{}", &digits[..digits.len() - 1], step_down(last));
    if exact.len() != digits.len() + 1 || !exact.ends_with('5') || exact[..digits.len()] != lower {
        return mant.to_string();
    }
    let mut out: Vec<char> = mant.chars().collect();
    if let Some(c) = out.last_mut() {
        *c = step_down(last);
    }
    out.into_iter().collect()
}

/// The digit one below `d`. Only called on an odd digit, so it never borrows.
fn step_down(d: char) -> char {
    char::from(d as u8 - 1)
}

/// Every significant digit of a finite `f32`'s **exact** value, leading and
/// trailing zeros trimmed. A binary float's decimal expansion terminates, and
/// the longest an `f32`'s can be is the 149 fractional digits of the smallest
/// subnormal — so 160 places renders every one of them exactly.
fn exact_sig_digits(f: f32) -> String {
    let s = format!("{:.*}", 160, f64::from(f).abs());
    let digits: String = s.chars().filter(char::is_ascii_digit).collect();
    digits
        .trim_start_matches('0')
        .trim_end_matches('0')
        .to_string()
}

/// Assemble the plain (non-exponent) rendering of a mantissa and exponent —
/// `("1.5", 3)` is `1500`, `("1.5", -2)` is `0.015`.
fn plain_form(mant: &str, exp: i32) -> String {
    let (sign, m) = match mant.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", mant),
    };
    let digits: String = m.chars().filter(char::is_ascii_digit).collect();
    let point = exp + 1; // digits before the decimal point
    if point <= 0 {
        format!(
            "{sign}0.{}{digits}",
            "0".repeat(point.unsigned_abs() as usize)
        )
    } else if point as usize >= digits.len() {
        format!(
            "{sign}{digits}{}",
            "0".repeat(point as usize - digits.len())
        )
    } else {
        format!(
            "{sign}{}.{}",
            &digits[..point as usize],
            &digits[point as usize..]
        )
    }
}

/// Split a finite `f64` into its shortest round-tripping decimal mantissa
/// (`"-1.2345"`, sign included) and decimal exponent, via Rust's `{:e}` — which
/// emits the shortest such representation, though it breaks an exact tie
/// between two shortest candidates away from zero where Go takes the even
/// digit (`26481.0/262144.0` is `0.10101699829101562` in Go). Rounding the
/// value to that many digits instead is exact, and ties to even.
fn shortest_sci(f: f64) -> (String, i32) {
    let s = format!("{f:e}");
    let Some((m, e)) = s.split_once('e') else {
        return (s, 0);
    };
    let digits = m.chars().filter(char::is_ascii_digit).count();
    let odd_last = m
        .chars()
        .last()
        .and_then(|c| c.to_digit(10))
        .is_some_and(|d| d % 2 == 1);
    if odd_last && digits > 1 {
        let even = format!("{:.*e}", digits - 1, f);
        if let Some((em, ee)) = even.split_once('e') {
            if even.parse::<f64>() == Ok(f) {
                return (em.to_string(), ee.parse().unwrap_or(0));
            }
        }
    }
    (m.to_string(), e.parse().unwrap_or(0))
}

/// Assemble Go's `%e` rendering from a mantissa and exponent: the exponent
/// always carries a sign and at least two digits (`1e+06`, `1.5e-07`,
/// `1e+100`).
fn format_e(mant: &str, exp: i32, e: char) -> String {
    let sign = if exp < 0 { '-' } else { '+' };
    let mag = exp.unsigned_abs();
    if mag < 10 {
        format!("{mant}{e}{sign}0{mag}")
    } else {
        format!("{mant}{e}{sign}{mag}")
    }
}

/// `strconv.FormatFloat` under the binary-exponent formats `b`, `x` and `X`,
/// ported from Go's `genericFtoa` / `fmtB` / `fmtX` (strconv/ftoa.go).
///
/// The value is decomposed at its own width — `bits32` reads the `float32`
/// layout (23 mantissa bits, bias -127) — so `%x` of a `float32` shows its
/// 24-bit significand. `b` ignores `prec`; `x`/`X` round the hex fraction to
/// `prec` digits (`None` is the shortest exact form). The caller handles an
/// infinity or NaN first, as `genericFtoa` does before reaching these.
fn format_float_bx(f: f64, fmt: char, prec: Option<usize>, bits32: bool) -> String {
    let (mantbits, expbits, bias, bits) = if bits32 {
        (23u32, 8u32, -127i64, u64::from((f as f32).to_bits()))
    } else {
        (52, 11, -1023, f.to_bits())
    };
    let neg = bits >> (expbits + mantbits) != 0;
    let mut exp = ((bits >> mantbits) & ((1 << expbits) - 1)) as i64;
    let mut mant = bits & ((1u64 << mantbits) - 1);
    if exp == 0 {
        // denormalized
        exp += 1;
    } else {
        mant |= 1u64 << mantbits;
    }
    exp += bias;
    let sign = if neg { "-" } else { "" };
    if fmt == 'b' {
        // %b: -ddddddddp±ddd
        let e = exp - i64::from(mantbits);
        let esign = if e >= 0 { "+" } else { "" };
        return format!("{sign}{mant}p{esign}{e}");
    }
    // %x: -0x1.yyyyyyyyp±ddd or -0x0p+0.
    if mant == 0 {
        exp = 0;
    }
    // Shift digits so leading 1 (if any) is at bit 1<<60.
    mant <<= 60 - mantbits;
    while mant != 0 && mant & (1 << 60) == 0 {
        mant <<= 1;
        exp -= 1;
    }
    // Round if requested.
    if let Some(p) = prec.filter(|&p| p < 15) {
        let shift = (p * 4) as u32;
        let extra = (mant << shift) & ((1 << 60) - 1);
        mant >>= 60 - shift;
        if extra | (mant & 1) > 1 << 59 {
            mant += 1;
        }
        mant <<= 60 - shift;
        if mant & (1 << 61) != 0 {
            // Wrapped around.
            mant >>= 1;
            exp += 1;
        }
    }
    let hex = |d: u64| {
        let c = char::from_digit((d & 15) as u32, 16).unwrap_or('0');
        if fmt == 'X' {
            c.to_ascii_uppercase()
        } else {
            c
        }
    };
    let mut out = format!("{sign}0{fmt}{}", (mant >> 60) & 1);
    // .fraction
    mant <<= 4; // remove leading 0 or 1
    match prec {
        None if mant != 0 => {
            out.push('.');
            while mant != 0 {
                out.push(hex(mant >> 60));
                mant <<= 4;
            }
        }
        Some(p) if p > 0 => {
            out.push('.');
            for _ in 0..p {
                out.push(hex(mant >> 60));
                mant <<= 4;
            }
        }
        _ => {}
    }
    // p±dd — at least two exponent digits.
    out.push(if fmt == 'X' { 'P' } else { 'p' });
    out.push(if exp < 0 { '-' } else { '+' });
    out.push_str(&format!("{:02}", exp.unsigned_abs()));
    out
}

/// Go's `%e`/`%E` verb: `prec` digits after the mantissa's decimal point
/// (default 6), or the shortest round-tripping mantissa when `prec` is `None`
/// and the caller asked for `%v`-style shortest output.
fn format_float_e(f: f64, prec: Option<usize>, upper: bool) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f < 0.0 { "-Inf" } else { "+Inf" }.to_string();
    }
    let e = if upper { 'E' } else { 'e' };
    match prec {
        None => {
            let (mant, exp) = shortest_sci(f);
            format_e(&mant, exp, e)
        }
        Some(p) => {
            // Rust's `{:.*e}` rounds the mantissa to `p` fractional digits with
            // the same semantics, so only the exponent spelling differs.
            let s = format!("{:.*e}", p, f);
            match s.split_once('e') {
                Some((m, ex)) => format_e(m, ex.parse().unwrap_or(0), e),
                None => s,
            }
        }
    }
}

/// Go's `%g`/`%G` verb. With no explicit precision this is the same shortest
/// representation `%v` uses; with a precision it means "`prec` significant
/// digits", and the `%e`-vs-`%f` choice compares the decimal exponent against
/// that precision instead of the shortest-case 6.
fn format_float_g(f: f64, prec: Option<usize>, upper: bool) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f < 0.0 { "-Inf" } else { "+Inf" }.to_string();
    }
    let Some(p) = prec else {
        let s = format_float(f);
        return if upper { s.replace('e', "E") } else { s };
    };
    // Go treats `%.0g` as `%.1g` (at least one significant digit).
    let p = p.max(1);
    // Round to `p` significant digits first, then decide the form from the
    // rounded exponent — rounding can carry into a new decade (9.99 → 1e+01).
    let (mant, exp) = match format!("{:.*e}", p - 1, f).split_once('e') {
        Some((m, e)) => (m.to_string(), e.parse::<i32>().unwrap_or(0)),
        None => (format!("{f}"), 0),
    };
    let e = if upper { 'E' } else { 'e' };
    if exp < -4 || exp >= p as i32 {
        // `%g` strips a trailing zero run from the mantissa that `%e` keeps.
        format_e(trim_zeros(&mant), exp, e)
    } else {
        let decimals = (p as i32 - 1 - exp).max(0) as usize;
        trim_zeros(&format!("{:.*}", decimals, f)).to_string()
    }
}

/// Drop a trailing fractional zero run (and a bare trailing `.`) from a decimal
/// string, the way Go's `%g` does. Leaves integral strings untouched.
fn trim_zeros(s: &str) -> &str {
    if !s.contains('.') {
        return s;
    }
    s.trim_end_matches('0').trim_end_matches('.')
}

fn b_println(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let text: Vec<String> = args.iter().map(go_str).collect();
    let _ = crate::stdio::write_stdout(format!("{}\n", text.join(" ")).as_bytes());
    Value::Undef
}

fn b_print(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let _ = crate::stdio::write_stdout(go_print_spacing(&args).as_bytes());
    Value::Undef
}

fn b_printf(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let _ = crate::stdio::write_stdout(sprintf(&args).as_bytes());
    Value::Undef
}

/// `(n int, err error)` for a print that wrote `text`.
///
/// `n` counts BYTES, not runes — `fmt.Println("héllo")` is 7, matching Go. The
/// error is always nil here: these three do not report a failed write to
/// stdout.
fn printed(text: &str) -> Value {
    let n = Value::Int(text.len() as i64);
    Value::Obj(heap_alloc(HostObj::slice(vec![n, Value::Undef])))
}

fn b_println_n(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let text: Vec<String> = args.iter().map(go_str).collect();
    let line = format!("{}\n", text.join(" "));
    let _ = crate::stdio::write_stdout(line.as_bytes());
    printed(&line)
}

fn b_print_n(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let text = go_print_spacing(&args);
    let _ = crate::stdio::write_stdout(text.as_bytes());
    printed(&text)
}

fn b_printf_n(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let text = sprintf(&args);
    let _ = crate::stdio::write_stdout(text.as_bytes());
    printed(&text)
}

fn b_eprintln(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    let text: Vec<String> = args.iter().map(go_str).collect();
    eprintln!("{}", text.join(" "));
    Value::Undef
}

fn b_eprint(vm: &mut VM, argc: u8) -> Value {
    let args = pop_args(vm, argc);
    eprint!("{}", go_print_spacing(&args));
    Value::Undef
}

/// Whether `Print` counts `v` as a string: a string, or a defined string type —
/// but not the text of a `String()` / `Error()` call on something else.
fn is_string_kind(v: &Value) -> bool {
    let Value::Obj(id) = v else {
        return matches!(v, Value::Str(_));
    };
    HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::Named { ty, inner }) => ty != PRINT_TEXT_TY && matches!(inner, Value::Str(_)),
        Some(HostObj::Shown { operand, .. }) => is_string_kind(operand),
        _ => false,
    })
}

/// Go's `Print` spacing: a space is inserted between two operands only when
/// neither is of string kind — a defined string type (`type S string`) counts.
fn go_print_spacing(args: &[Value]) -> String {
    let mut out = String::new();
    for (i, v) in args.iter().enumerate() {
        if i > 0 {
            let prev_str = is_string_kind(&args[i - 1]);
            let cur_str = is_string_kind(v);
            if !prev_str && !cur_str {
                out.push(' ');
            }
        }
        out.push_str(&go_str(v));
    }
    out
}

/// The flags, width and precision of one `%` verb, as written before it.
#[derive(Clone, Copy, Default)]
struct Spec {
    /// `-`: pad on the right instead of the left.
    left: bool,
    /// `0`: pad a numeric verb with leading zeros, after any sign.
    zero: bool,
    /// `+`: always print a sign.
    plus: bool,
    /// `#`: the alternate form (`0x` on hex, back-quotes on `%q`, Go syntax on `%v`).
    sharp: bool,
    /// ` `: leave a space where a non-negative number's sign would go (`% d` of
    /// `42` is ` 42`), and separate the bytes of a string or byte slice printed
    /// in hex (`% x` of `"abc"` is `61 62 63`). `+` outranks it.
    space: bool,
    width: Option<usize>,
    prec: Option<usize>,
}

/// The sign a numeric verb writes before its magnitude: `-` when the value is
/// negative, otherwise whichever of `+` and ` ` the flags asked for.
fn sign_of(neg: bool, spec: &Spec) -> &'static str {
    if neg {
        "-"
    } else if spec.plus {
        "+"
    } else if spec.space {
        " "
    } else {
        ""
    }
}

/// `fmt.Printf`: the first argument is the format string and each verb consumes
/// the next operand.
///
/// `%v` and `%T` describe an operand as a whole. Every other verb applies
/// *element-wise* to a composite operand — [`render_verb`] does that — so the
/// flags, width and precision parsed here belong to each element rather than to
/// the whole rendering: `%8q` of a `[]string{"a", "b"}` is `[     "a"      "b"]`.
fn sprintf(args: &[Value]) -> String {
    let fmt = args.first().map(go_str).unwrap_or_default();
    let operands: &[Value] = args.get(1..).unwrap_or(&[]);
    // An index rather than an iterator: the operands left over after the format
    // is exhausted are Go's `%!(EXTRA …)`, which needs to see the tail.
    let mut next = 0usize;
    let mut out = String::new();
    let chars: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    // Whether any verb reached for an operand by explicit `[n]` index. Go stops
    // reporting `%!(EXTRA …)` once one did — with the cursor moved about, the
    // operands past it are no evidence that they went unused.
    let mut reordered = false;
    while i < chars.len() {
        if chars[i] != '%' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        i += 1;
        // Cleared by a malformed or out-of-range `[n]`, which makes the verb
        // itself Go's `%!verb(BADINDEX)`.
        let mut good_arg_num = true;
        // flags
        let mut spec = Spec::default();
        while i < chars.len() {
            match chars[i] {
                '-' => spec.left = true,
                '0' => spec.zero = true,
                '+' => spec.plus = true,
                '#' => spec.sharp = true,
                ' ' => spec.space = true,
                _ => break,
            }
            i += 1;
        }
        // An explicit `[n]` operand index, which Go looks for in three places:
        // before the width, before the precision, and before the verb.
        let mut after_index = arg_number(
            &chars,
            &mut i,
            &mut next,
            operands.len(),
            &mut reordered,
            &mut good_arg_num,
        );
        // Width: literal digits, or `*` taking it from an operand. A `*` that
        // finds no `int` there is Go's `%!(BADWIDTH)`, after which the verb runs
        // on with no width at all.
        if i < chars.len() && chars[i] == '*' {
            i += 1;
            after_index = false;
            match star_arg(operands, &mut next) {
                // A negative `*` width means the same as the `-` flag applied to
                // its magnitude.
                Some(n) if n < 0 => {
                    spec.left = true;
                    spec.width = Some(n.unsigned_abs() as usize);
                }
                Some(n) => spec.width = Some(n as usize),
                None => out.push_str("%!(BADWIDTH)"),
            }
        } else {
            let mut width = 0usize;
            let mut has_width = false;
            while i < chars.len() && chars[i].is_ascii_digit() {
                has_width = true;
                width = width * 10 + (chars[i] as usize - '0' as usize);
                i += 1;
            }
            spec.width = has_width.then_some(width);
            // `%[3]2d` — an index and then a width is Go's `BADINDEX`: the
            // bracket has to sit immediately before what it selects.
            if after_index && spec.width.is_some() {
                good_arg_num = false;
            }
        }
        // Precision, with the same `*` form and the same `%!(BADPREC)` recovery.
        if i < chars.len() && chars[i] == '.' {
            i += 1;
            // `%[3].2d` — likewise.
            if after_index {
                good_arg_num = false;
            }
            after_index = arg_number(
                &chars,
                &mut i,
                &mut next,
                operands.len(),
                &mut reordered,
                &mut good_arg_num,
            );
            if i < chars.len() && chars[i] == '*' {
                i += 1;
                after_index = false;
                match star_arg(operands, &mut next) {
                    Some(n) if n >= 0 => spec.prec = Some(n as usize),
                    _ => out.push_str("%!(BADPREC)"),
                }
            } else {
                let mut p = 0usize;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    p = p * 10 + (chars[i] as usize - '0' as usize);
                    i += 1;
                }
                spec.prec = Some(p);
            }
        }
        if !after_index {
            arg_number(
                &chars,
                &mut i,
                &mut next,
                operands.len(),
                &mut reordered,
                &mut good_arg_num,
            );
        }
        // A `%` that never reached a verb character — the format ended inside
        // the spec, or on the `%` itself.
        if i >= chars.len() {
            out.push_str("%!(NOVERB)");
            break;
        }
        let verb = chars[i];
        i += 1;

        // `%%` is a literal and is the one form that consumes no operand.
        if verb == '%' {
            out.push('%');
            continue;
        }
        if !good_arg_num {
            out.push_str(&format!("%!{verb}(BADINDEX)"));
            continue;
        }
        let Some(v) = operands.get(next) else {
            out.push_str("%!");
            out.push(verb);
            out.push_str("(MISSING)");
            continue;
        };
        next += 1;
        let shown = shown_parts(v).map(|(text, operand)| {
            match !spec.sharp && matches!(verb, 'v' | 's' | 'q' | 'x' | 'X') {
                true => text,
                false => operand,
            }
        });
        let v = shown.as_ref().unwrap_or(v);

        match verb {
            // `%T` is the operand's type, not its value.
            'T' => out.push_str(&pad_text(&go_type_name(v), &spec)),
            'v' => out.push_str(&render_v(v, &spec)),
            _ if is_verb(verb) => out.push_str(&render_verb(v, verb, &spec, 0)),
            // Not a verb at all. Go names the offender and shows the operand
            // rendered as `%v` under the same flags: `%5.2z` of `3` is
            // `%!z(int=   03)`. A nil operand has no type to name and is the
            // bare `%!z(<nil>)`, which is [`bad_verb`]'s depth-0 form.
            _ if matches!(v, Value::Undef) => out.push_str(&format!("%!{verb}(<nil>)")),
            _ => out.push_str(&format!(
                "%!{verb}({}={})",
                go_type_name(v),
                render_v(v, &spec)
            )),
        }
    }
    // Operands the format never reached. A format that reordered its operands
    // does not report them: Go stops tracking which were used at the first `[n]`.
    if !reordered && next < operands.len() {
        let extra: Vec<String> = operands[next..]
            .iter()
            .map(|v| format!("{}={}", go_type_name(v), go_str(v)))
            .collect();
        out.push_str(&format!("%!(EXTRA {})", extra.join(", ")));
    }
    out
}

/// Go's `pp.argNumber`: read an explicit `[n]` operand index at `i`.
///
/// `n` is one-based and selects which operand the next verb formats, so
/// `%[2]d` prints the second. On success the cursor moves past the bracket and
/// `next` is repointed; the return value is Go's `afterIndex`, which the caller
/// uses to reject a width or precision written *after* the bracket.
///
/// A bracket that does not parse, or names an operand that is not there, leaves
/// `next` alone and clears `good` — Go's `%!verb(BADINDEX)` — but still steps
/// the cursor past what it consumed so the rest of the format keeps its shape.
fn arg_number(
    chars: &[char],
    i: &mut usize,
    next: &mut usize,
    num_args: usize,
    reordered: &mut bool,
    good: &mut bool,
) -> bool {
    if chars.get(*i) != Some(&'[') {
        return false;
    }
    *reordered = true;
    let (index, width, ok) = parse_arg_number(&chars[*i..]);
    *i += width;
    if ok && index < num_args {
        *next = index;
        return true;
    }
    *good = false;
    ok
}

/// Go's `parseArgNumber`: the zero-based operand index a leading `[n]` names,
/// how many characters it spans, and whether it parsed at all.
///
/// A bracket with anything but decimal digits inside — or no closing `]` —
/// yields `ok = false`, and the span is what the caller should skip: the whole
/// `[…]` when a bracket was closed, otherwise just the `[`.
fn parse_arg_number(chars: &[char]) -> (usize, usize, bool) {
    if chars.len() < 3 {
        return (0, 1, false);
    }
    let Some(close) = chars.iter().position(|&c| c == ']') else {
        return (0, 1, false);
    };
    let digits = &chars[1..close];
    if digits.is_empty() || !digits.iter().all(|c| c.is_ascii_digit()) {
        return (0, close + 1, false);
    }
    let mut n = 0usize;
    for c in digits {
        n = n * 10 + (*c as usize - '0' as usize);
    }
    // Arg numbers are one-indexed; `%[0]d` has no operand and is a bad index.
    match n.checked_sub(1) {
        Some(index) => (index, close + 1, true),
        None => (0, close + 1, false),
    }
}

/// Take the `int` operand a `*` width or precision reads, advancing the cursor
/// past it. `None` — an operand that is not an `int`, or none left — is Go's
/// `%!(BADWIDTH)` / `%!(BADPREC)`; the operand is still consumed, because Go has
/// already taken it off the list by the time it finds the wrong type.
fn star_arg(operands: &[Value], next: &mut usize) -> Option<i64> {
    let v = operands.get(*next)?;
    *next += 1;
    match unname(v) {
        Value::Int(n) => Some(n),
        _ => None,
    }
}

/// Render one operand under `%v`, with `+`/`#` selecting the `%+v` / `%#v`
/// forms.
///
/// An integer is the exception: `%v` of one is exactly `%d`, so a precision is
/// the digit count [`int_precision`] applies rather than the string truncation
/// below (`%.2v` of `-3` is `-03`), and the `0` flag zero-fills it. `%+v` and
/// `%#v` are left on the `%v` path because neither flag reaches a number —
/// `%+v` of `42` is `42`, not `+42`.
fn render_v(v: &Value, spec: &Spec) -> String {
    let numeric = spec.prec.is_some() || spec.zero || spec.space;
    // Under `%v` the `+` flag is `%+v`'s field-name flag, which `fmt` clears
    // before formatting a number, so it never prints a sign.
    let num_spec = Spec {
        plus: false,
        ..*spec
    };
    if numeric && !spec.sharp && is_int_operand(v) {
        return pad_number(&scalar_verb(v, 'd', &num_spec), 'd', &num_spec);
    }
    // A float under `%v` is `%g` (Go's `fmtFloat(v, size, 'g', -1)`), and a
    // written precision is the `%g` precision — significant digits — not the
    // text truncation it is for a string: `%.4v` of 3.14159265 is `3.142`.
    let unnamed = unname(v);
    if spec.prec.is_some()
        && !spec.sharp
        && (matches!(unnamed, Value::Float(_)) || unbox_f32(&unnamed).is_some())
    {
        return render_verb(&unnamed, 'g', &num_spec, 0);
    }
    let mode = if spec.sharp {
        FmtMode::SharpV
    } else if spec.plus {
        FmtMode::PlusV
    } else {
        FmtMode::V
    };
    // Go's `printValue` walks a composite and applies the width and the `0` flag
    // at each *leaf*, so `%10v` of a `[]int{1, 2}` is `[         1          2]`
    // rather than the list padded as a whole. Only plain `%v` walks: `%#v` and
    // `%+v` name the composite as a whole, and with no width, precision or `0`
    // flag the walk is indistinguishable from the one-shot rendering below.
    if matches!(mode, FmtMode::V | FmtMode::PlusV)
        && (spec.width.is_some() || spec.zero || spec.prec.is_some())
    {
        if let Some(walked) = distribute_v(v, spec) {
            return walked;
        }
    }
    let mut s = go_str_mode(v, mode);
    if let Some(p) = spec.prec {
        if s.chars().count() > p {
            s = s.chars().take(p).collect();
        }
    }
    if is_num_operand(v) {
        pad_number(&s, 'v', spec)
    } else {
        pad_text(&s, spec)
    }
}

/// `%v` of a composite with the spec applied to each element, or `None` when the
/// operand is not one (a scalar, where the caller's one-shot rendering is the
/// whole answer).
///
/// The shapes match [`render_verb`]'s, which does the same walk for every other
/// verb; a nil slice or map keeps its empty form unpadded, as Go's `printValue`
/// writes the brackets around no elements at all.
fn distribute_v(v: &Value, spec: &Spec) -> Option<String> {
    if let Some(es) = slice_elems(v) {
        let body: Vec<String> = es.iter().map(|e| render_v(e, spec)).collect();
        return Some(format!("[{}]", body.join(" ")));
    }
    if let Some(pairs) = map_pairs(v) {
        // Ordered by key value rather than by the padded text.
        let mut rows: Vec<(Value, String)> = pairs
            .iter()
            .map(|(k, val)| {
                (
                    k.clone(),
                    format!("{}:{}", render_v(k, spec), render_v(val, spec)),
                )
            })
            .collect();
        rows.sort_by(|a, b| map_key_cmp(&a.0, &b.0));
        let body: Vec<String> = rows.into_iter().map(|(_, r)| r).collect();
        return Some(format!("map[{}]", body.join(" ")));
    }
    if let Some(fields) = struct_fields_of(v) {
        // `%+v` names each field.
        let body: Vec<String> = fields
            .iter()
            .map(|(name, f)| match spec.plus {
                true => format!("{name}:{}", render_v(f, spec)),
                false => render_v(f, spec),
            })
            .collect();
        return Some(format!("{{{}}}", body.join(" ")));
    }
    match nil_composite_kind(v)? {
        NilKind::Slice => Some("[]".to_string()),
        NilKind::Map => Some("map[]".to_string()),
    }
}

/// Whether `%v` should render this operand the way `%d` would — a plain integer,
/// an unsigned-64 box, or a defined type over either.
fn is_int_operand(v: &Value) -> bool {
    arg_uint(v).is_some() || matches!(unname(v), Value::Int(_))
}

/// Whether `c` is a verb [`render_verb`] renders element-wise. `v` and `T` are
/// deliberately absent: they describe a composite as a whole.
fn is_verb(c: char) -> bool {
    matches!(
        c,
        't' | 'q'
            | 'f'
            | 'F'
            | 'e'
            | 'E'
            | 'g'
            | 'G'
            | 'd'
            | 'x'
            | 'X'
            | 'o'
            | 'O'
            | 'b'
            | 'c'
            | 'U'
            | 's'
    )
}

/// Render one operand under `verb`, distributing over a composite.
///
/// Go applies a verb to each element of a slice, array, map or struct and wraps
/// the results the way `%v` would — `[e0 e1]`, `map[k0:v0]`, `{f0 f1}` — with
/// the verb's flags, width and precision applied to each element. The exception
/// is a byte slice under `%s`/`%q`/`%x`/`%X`, which is the text it holds and not
/// a list; that holds at every depth, so a `[][]byte` prints its rows as
/// strings.
///
/// `depth` is 0 only for the operand itself: a nil *inside* a composite prints
/// `<nil>` where a nil operand is the bad-verb form `%!q(<nil>)`.
fn render_verb(v: &Value, verb: char, spec: &Spec, depth: usize) -> String {
    // A defined type is its base to every verb here — only `%T` and `%#v`, which
    // do not come through this path, print the name.
    let unnamed = unname(v);
    let v = &unnamed;
    // A pointer operand to a composite is `&` and the composite, as under `%v`:
    // Go's `printValue` writes the `&` and renders the pointee with the verb.
    let (amp, pointee) = match v {
        Value::Obj(id) if depth == 0 && pointer_to_composite(v) => ("&", Value::Obj(follow(*id))),
        _ => ("", v.clone()),
    };
    let mut unnamed = unname(&pointee);
    // `%c`, `%q` and `%U` read an unsigned integer as a code point.
    if let (Some(n), 'c' | 'q' | 'U') = (unbox_u64(&unnamed), verb) {
        unnamed = Value::Int(n as i64);
    }
    let v = &unnamed;
    if matches!(verb, 's' | 'q' | 'x' | 'X') {
        if let Some(b) = slice_bytes(v) {
            // Hex reads the bytes themselves: a byte that is not UTF-8 on its
            // own (`171`) must not pass through a lossy string first.
            if matches!(verb, 'x' | 'X') {
                return format!("{amp}{}", pad_text(&hex_bytes(&b, verb, spec), spec));
            }
            let text = Value::str(String::from_utf8_lossy(&b).into_owned());
            return format!("{amp}{}", pad_text(&scalar_verb(&text, verb, spec), spec));
        }
    }
    if let Some(es) = slice_elems(v) {
        let body: Vec<String> = es
            .iter()
            .map(|e| render_verb(e, verb, spec, depth + 1))
            .collect();
        return format!("{amp}[{}]", body.join(" "));
    }
    if let Some(pairs) = map_pairs(v) {
        // `fmt` orders map output by the *key values*, then renders each key and
        // value with the verb — so the sort reads the plain `%v` spelling, which
        // a bad-verb wrapper around the rendered key would otherwise scramble.
        let mut rows: Vec<(Value, String)> = pairs
            .iter()
            .map(|(k, val)| {
                (
                    k.clone(),
                    format!(
                        "{}:{}",
                        render_verb(k, verb, spec, depth + 1),
                        render_verb(val, verb, spec, depth + 1)
                    ),
                )
            })
            .collect();
        rows.sort_by(|a, b| map_key_cmp(&a.0, &b.0));
        let body: Vec<String> = rows.into_iter().map(|(_, r)| r).collect();
        return format!("{amp}map[{}]", body.join(" "));
    }
    if let Some(fields) = struct_fields_of(v) {
        let body: Vec<String> = fields
            .iter()
            .map(|(_, f)| render_verb(f, verb, spec, depth + 1))
            .collect();
        return format!("{amp}{{{}}}", body.join(" "));
    }
    // An empty composite still has the shape of one: a nil slice under a
    // non-string verb is `[]`, a nil map `map[]`.
    if let Some(kind) = nil_composite_kind(v) {
        return match kind {
            NilKind::Slice => format!("{amp}[]"),
            NilKind::Map => format!("{amp}map[]"),
        };
    }
    if let Some(bad) = bad_verb(v, verb, spec, depth) {
        return bad;
    }
    let body = scalar_verb(v, verb, spec);
    match verb {
        'd' | 'o' | 'O' | 'b' | 'x' | 'X' | 'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
            pad_number(&body, verb, spec)
        }
        // `fmt.fmtUnicode` clears the `0` flag itself before padding, so `%U` is
        // the one verb that stays space-filled under it: `%010U` of `'A'` is
        // `    U+0041`.
        'U' => pad_text(
            &body,
            &Spec {
                zero: false,
                ..*spec
            },
        ),
        _ => pad_text(&body, spec),
    }
}

/// The bytes of a value `fmt` reads as text under `%s`/`%q`/`%x`: a `[]byte`.
///
/// The written element type decides it when the compiler knew one ([`GELEM_TAG`]
/// stamps it); otherwise the elements are guessed from, which is right for the
/// `[]byte` an untyped path produced and wrong for a `[]int` that happens to
/// hold small numbers. An empty untagged slice is *not* guessed to be bytes:
/// the guess is vacuously true there, and `[]` is the commoner answer.
fn slice_bytes(v: &Value) -> Option<Vec<u8>> {
    if let Value::Obj(id) = v {
        // A nil `[]byte` is the empty string, a nil `[]int` the empty list.
        let nil_ty = HEAP.with(|h| match h.borrow().get(*id as usize) {
            Some(HostObj::Nil { kind, ty }) => Some((*kind, ty.clone())),
            _ => None,
        });
        if let Some((kind, ty)) = nil_ty {
            let bytes =
                kind == NilKind::Slice && elem_ty_spelling(&ty).is_some_and(|e| is_byte_elem(&e));
            return bytes.then(Vec::new);
        }
    }
    let tagged = slice_elem_tag(v);
    if matches!(&tagged, Some(t) if !is_byte_elem(t)) {
        return None;
    }
    let es = slice_elems(v)?;
    if tagged.is_none() && es.is_empty() {
        return None;
    }
    es.iter()
        .map(|e| match e {
            Value::Int(n) if (0..=255).contains(n) => Some(*n as u8),
            _ => None,
        })
        .collect()
}

/// Whether a written element type spells one of Go's byte types.
fn is_byte_elem(t: &str) -> bool {
    matches!(t, "byte" | "uint8")
}

/// Whether `v` is a slice that records no written type at all — neither an
/// array type nor a [`GELEM_TAG`] element type — so its elements alone would
/// decide how `%#v` names it.
fn slice_untagged(v: &Value) -> bool {
    let Value::Obj(id) = v else { return false };
    HEAP.with(|h| {
        let h = h.borrow();
        let id = match h.get(*id as usize) {
            Some(HostObj::SliceView { backing, .. }) => *backing,
            _ => *id,
        };
        matches!(
            h.get(id as usize),
            Some(HostObj::Slice {
                arr_ty: None,
                elem_ty: None,
                ..
            })
        )
    })
}

/// The element type [`GELEM_TAG`] stamped on a slice, if any.
fn slice_elem_tag(v: &Value) -> Option<String> {
    let Value::Obj(id) = v else { return None };
    HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::Slice { elem_ty, .. }) => elem_ty.clone(),
        _ => None,
    })
}

/// Which kind of nil composite a value is, or `None` when it is not one.
fn nil_composite_kind(v: &Value) -> Option<NilKind> {
    let Value::Obj(id) = v else { return None };
    HEAP.with(|h| match h.borrow().get(*id as usize) {
        Some(HostObj::Nil { kind, .. }) => Some(*kind),
        _ => None,
    })
}

/// A struct's `(field, value)` pairs, or `None` when the value is not a struct.
fn struct_fields_of(v: &Value) -> Option<Vec<(String, Value)>> {
    let Value::Obj(id) = v else { return None };
    HEAP.with(|h| match h.borrow().get(follow(*id) as usize) {
        Some(HostObj::Struct { fields, .. }) => Some(fields.clone()),
        _ => None,
    })
}

/// Render one non-composite operand under `verb`, unpadded.
/// Go's `fmtSbx`: `%x` / `%X` of a string or byte slice, two digits a byte.
/// A precision limits how many bytes are encoded; the space flag separates
/// them, and `#` prefixes `0x` — once, or before every byte when the space
/// flag is set too (`% #x` of `"ab"` is `0x61 0x62`). Width is the caller's.
fn hex_bytes(bytes: &[u8], verb: char, spec: &Spec) -> String {
    let n = spec.prec.map_or(bytes.len(), |p| p.min(bytes.len()));
    let prefix = if verb == 'X' { "0X" } else { "0x" };
    let mut out = String::new();
    if spec.sharp && n > 0 {
        out.push_str(prefix);
    }
    for (i, b) in bytes[..n].iter().enumerate() {
        if spec.space && i > 0 {
            out.push(' ');
            if spec.sharp {
                out.push_str(prefix);
            }
        }
        if verb == 'X' {
            out.push_str(&format!("{b:02X}"));
        } else {
            out.push_str(&format!("{b:02x}"));
        }
    }
    out
}

fn scalar_verb(v: &Value, verb: char, spec: &Spec) -> String {
    match verb {
        't' => go_str(v),
        // `%q` quotes a string with `strconv.Quote` and an integer as a rune
        // literal. `#` asks for a back-quoted string where one is possible.
        'q' => match v {
            Value::Int(n) => go_quote_rune_with(*n, spec.plus, false),
            _ => {
                let mut s = go_str(v);
                // Precision truncates the string before it is quoted, so `%.2q`
                // of `"alpha"` is `"al"` — the quotes are not part of the count.
                if let Some(p) = spec.prec {
                    if s.chars().count() > p {
                        s = s.chars().take(p).collect();
                    }
                }
                // `#` back-quotes when `strconv.CanBackquote` allows it; `+`
                // escapes every non-ASCII rune (`strconv.QuoteToASCII`).
                if spec.sharp && go_can_backquote(&s) {
                    format!("`{s}`")
                } else {
                    go_quote_with(&s, '"', spec.plus, false)
                }
            }
        },
        'f' | 'F' => {
            let x = arg_float(v);
            let s = if x.is_nan() {
                "NaN".to_string()
            } else if x.is_infinite() {
                if x < 0.0 { "-Inf" } else { "+Inf" }.to_string()
            } else {
                format!("{:.*}", spec.prec.unwrap_or(6), x)
            };
            signed(sharp_float(s, verb, spec), spec)
        }
        'e' | 'E' => signed(
            sharp_float(
                format_float_e(arg_float(v), Some(spec.prec.unwrap_or(6)), verb == 'E'),
                verb,
                spec,
            ),
            spec,
        ),
        // `%g` with no precision is the shortest round-tripping decimal —
        // computed at the operand's own width, so a `float32` box narrows it.
        'g' | 'G' => {
            let s = match (spec.prec, unbox_f32(v)) {
                (None, Some(f)) => {
                    let g = format_float32(f);
                    if verb == 'G' {
                        g.to_uppercase()
                    } else {
                        g
                    }
                }
                _ => format_float_g(arg_float(v), spec.prec, verb == 'G'),
            };
            signed(sharp_float(s, verb, spec), spec)
        }
        // A precision is a minimum digit count here, so the sign is split off
        // the magnitude and [`int_precision`] pads between them: `%+.3d` of `7`
        // is `+007`, never `007` with the sign lost or `+7` unpadded.
        'd' => {
            let (sign, digits) = match arg_uint(v) {
                Some(u) => (sign_of(false, spec), u.to_string()),
                None => {
                    let n = arg_int(v);
                    (sign_of(n < 0, spec), n.unsigned_abs().to_string())
                }
            };
            int_precision(sign, "", &digits, spec.prec)
        }
        // A float under `%b`, `%x` or `%X` is `strconv.FormatFloat` with that
        // format at the operand's width — a binary or hexadecimal exponent.
        'b' | 'x' | 'X' if matches!(v, Value::Float(_)) || unbox_f32(v).is_some() => {
            let x = arg_float(v);
            let s = if x.is_nan() {
                "NaN".to_string()
            } else if x.is_infinite() {
                if x < 0.0 { "-Inf" } else { "+Inf" }.to_string()
            } else {
                format_float_bx(x, verb, spec.prec, unbox_f32(v).is_some())
            };
            signed(sharp_float(s, verb, spec), spec)
        }
        // `%x`/`%X` hex-encode a string bytewise.
        'x' | 'X' if matches!(v, Value::Str(_)) => hex_bytes(go_str(v).as_bytes(), verb, spec),
        // The base-N verbs. Go prints a *signed* operand as a sign and the
        // magnitude — `%x` of `-9` is `-9`, not the two's-complement bit pattern
        // — and only an unsigned one reads all 64 bits. `#` writes the base
        // prefix after the sign: `-0x9`, `-0b1001`, and a leading `0` for octal
        // where the digits do not already start with one.
        'x' | 'X' | 'o' | 'O' | 'b' => {
            let (neg, mag) = match arg_uint(v) {
                Some(u) => (false, u),
                None => {
                    let n = arg_int(v);
                    (n < 0, n.unsigned_abs())
                }
            };
            let mut digits = match verb {
                'x' => format!("{mag:x}"),
                'X' => format!("{mag:X}"),
                'o' | 'O' => format!("{mag:o}"),
                _ => format!("{mag:b}"),
            };
            let prefix = match (spec.sharp, verb) {
                (false, _) => "",
                (true, 'x') => "0x",
                (true, 'X') => "0X",
                (true, 'b') => "0b",
                // Octal's alternate form is a leading `0`, which is a digit —
                // so unlike `0x`/`0b` it counts toward a precision: `%#.4o` of
                // `8` is `0010`, four characters in all, where `%#.4x` of `255`
                // is `0x00ff` with four *after* the prefix.
                (true, _) => {
                    if !digits.starts_with('0') {
                        digits.insert(0, '0');
                    }
                    ""
                }
            };
            // `%O` always writes `0o`, outside the precision and after any
            // leading `0` that `#` added (Go's `fmtInteger`: `%#O` of 8 is `0o010`).
            let prefix = if verb == 'O' { "0o" } else { prefix };
            int_precision(sign_of(neg, spec), prefix, &digits, spec.prec)
        }
        // A code point outside Unicode — a negative or too-large integer — is
        // the replacement character, as Go's rune conversion makes it.
        'c' => u32::try_from(arg_int(v))
            .ok()
            .and_then(char::from_u32)
            .unwrap_or('\u{fffd}')
            .to_string(),
        // `%U` is Go's `fmt.fmtUnicode`: `U+4E16`, zero-padded to at least four
        // hex digits or to a larger precision (`%.6U` is `U+004E16`). It reads
        // the operand's bits unsigned, so a negative integer shows all 64
        // (`U+FFFFFFFFFFFFFFF7`) rather than clamping to zero. `#` appends the
        // character itself in quotes when it is a printable code point.
        'U' => {
            let u = v.to_int() as u64;
            let prec = spec.prec.filter(|&p| p > 4).unwrap_or(4);
            let mut s = format!("U+{u:0prec$X}");
            if spec.sharp {
                if let Some(c) = u32::try_from(u)
                    .ok()
                    .and_then(char::from_u32)
                    .filter(|&c| go_is_print(c))
                {
                    s.push_str(&format!(" '{c}'"));
                }
            }
            s
        }
        // `%s` on a byte slice is handled by the caller; here it is the value's
        // own text, truncated by any precision.
        's' => {
            let mut s = match v {
                Value::Str(s) => s.as_str().to_string(),
                v => match bytes_of(v) {
                    Some(b) => String::from_utf8_lossy(&b).into_owned(),
                    None => go_str(v),
                },
            };
            if let Some(p) = spec.prec {
                if s.chars().count() > p {
                    s = s.chars().take(p).collect();
                }
            }
            s
        }
        _ => go_str(v),
    }
}

/// Go's bad-verb rendering — `%!q(bool=true)` — for the operand kinds a verb
/// does not accept, or `None` when the verb accepts this one.
///
/// Only the kinds go-rs's value model names the same way Go's static types do
/// are reported: a `Value::Str` is always a Go `string` and a `Value::Bool`
/// always a `bool`, but a `Value::Int` can be an untyped constant that Go widened
/// to a `float64` on the way into a `[]float64`, so `%f` of an integer stays a
/// coercion rather than becoming a (wrong) `%!f(int=…)`.
///
/// `%b` and `%x`/`%X` are absent from the float row on purpose: Go accepts a
/// float under both (`%x` of `1.5` is `0x1.8p+00`), so a float there is a
/// *valid* operand go-rs renders differently, not a bad verb.
///
/// The operand inside the parentheses carries the verb's own width and
/// precision — `%05d` of `"k"` is `%!d(string=0000k)` — so the bad form is
/// already padded and the caller must not pad it again.
fn bad_verb(v: &Value, verb: char, spec: &Spec, depth: usize) -> Option<String> {
    // A nil operand is the bad-verb form on its own; nested in a composite it is
    // just `<nil>`, which is what Go's `printValue` writes for an invalid entry.
    if matches!(v, Value::Undef) {
        return Some(if depth == 0 {
            format!("%!{verb}(<nil>)")
        } else {
            "<nil>".to_string()
        });
    }
    // A `float32` is a float here too: it is boxed, not a `Value::Float`.
    let float = matches!(v, Value::Float(_)) || unbox_f32(v).is_some();
    let bad = match verb {
        'd' | 'o' | 'O' | 'c' | 'U' => float || matches!(v, Value::Str(_) | Value::Bool(_)),
        'b' => matches!(v, Value::Str(_) | Value::Bool(_)),
        'x' | 'X' => matches!(v, Value::Bool(_)),
        'f' | 'F' | 'e' | 'E' | 'g' | 'G' => matches!(v, Value::Str(_) | Value::Bool(_)),
        'q' => float || matches!(v, Value::Bool(_)),
        's' => float || matches!(v, Value::Bool(_) | Value::Int(_)),
        't' => !matches!(v, Value::Bool(_)),
        _ => false,
    };
    if !bad {
        return None;
    }
    let mut text = go_str(v);
    if let Some(p) = spec.prec {
        if text.chars().count() > p {
            text = text.chars().take(p).collect();
        }
    }
    // Go's `badVerb` re-prints the operand with `%v` under the same flags, so
    // the fill follows the operand's own kind, not the verb that rejected it.
    let inner = if is_num_operand(v) {
        pad_number(&text, 'v', spec)
    } else {
        pad_text(&text, spec)
    };
    Some(format!("%!{verb}({}={})", go_type_name(v), inner))
}

/// Apply Go's precision rule for an *integer* verb: a minimum digit count, not
/// the truncation a precision means for a string.
///
/// `%.3d` of `-7` is `-007` and `%.4x` of `255` is `00ff` — the zeros go inside
/// the sign and inside a `#` base prefix (`%#.4x` is `0x00ff`), because both
/// belong to the number rather than to its digits. A value with more digits than
/// the precision is never shortened: `%.3d` of `12345` is `12345`.
///
/// Precision `0` is the one case that removes digits. Go writes a zero value as
/// the empty string there (`%.0d` of `0` is ``) and any other value in full
/// (`%.0d` of `5` is `5`), which is what C's `printf` does too.
fn int_precision(sign: &str, prefix: &str, digits: &str, prec: Option<usize>) -> String {
    let Some(p) = prec else {
        return format!("{sign}{prefix}{digits}");
    };
    if p == 0 && digits == "0" {
        return format!("{sign}{prefix}");
    }
    let zeros = p.saturating_sub(digits.chars().count());
    format!("{sign}{prefix}{}{digits}", "0".repeat(zeros))
}

/// Apply `+` — or the space that stands in for it — to an unsigned float
/// rendering.
///
/// Go's `fmtFloat` formats every float with its sign and then decides what to
/// keep: a positive infinity keeps its `+` unless the ` ` flag (without `+`)
/// turns it into a space — `%g` of `+Inf` is `+Inf`, `% g` is ` Inf` — while
/// every other value, `NaN` included, shows a sign only when a flag asks.
fn signed(s: String, spec: &Spec) -> String {
    if s.starts_with('-') {
        return s;
    }
    if let Some(inf) = s.strip_prefix('+') {
        let sign = if spec.space && !spec.plus { " " } else { "+" };
        return format!("{sign}{inf}");
    }
    format!("{}{s}", sign_of(false, spec))
}

/// The `#` flag on a float verb, ported from the `f.sharp` branch of Go's
/// `fmt.fmtFloat` (fmt/format.go): force a decimal point, and for `%g`/`%G`/
/// `%x` restore the trailing zeros the shortest form dropped, up to the
/// precision (6 when none is written). `%#g` of `1.0` is `1.00000`, `%#.0e` of
/// `5.0` is `5.e+00`. Go counts every non-`0` character after the first nonzero
/// one — so under `%x` the `x` of the `0x` prefix counts as a digit, which is
/// why `%#x` of `3.0` is `0x1.8000p+01` — and `%X` is absent from its list, so
/// `%#X` only adds the point. `%b` and the non-finite values are untouched.
fn sharp_float(s: String, verb: char, spec: &Spec) -> String {
    let body = s.trim_start_matches(['-', '+']);
    if !spec.sharp || verb == 'b' || body.starts_with(['I', 'N']) {
        return s;
    }
    let sign = &s[..s.len() - body.len()];
    let mut digits: i64 = match verb {
        'g' | 'G' | 'x' => spec.prec.map_or(6, |p| p as i64),
        _ => 0,
    };
    let (mut num, mut tail) = (String::with_capacity(s.len() + 8), "");
    let mut has_point = false;
    let mut saw_nonzero = false;
    for (i, c) in body.char_indices() {
        match c {
            '.' => has_point = true,
            'p' | 'P' => {
                tail = &body[i..];
                break;
            }
            'e' | 'E' if !matches!(verb, 'x' | 'X') => {
                tail = &body[i..];
                break;
            }
            _ => {
                saw_nonzero |= c != '0';
                if saw_nonzero {
                    digits -= 1;
                }
            }
        }
        num.push(c);
    }
    if !has_point {
        // A lone leading `0` contributes once to the digit count.
        if num == "0" {
            digits -= 1;
        }
        num.push('.');
    }
    for _ in 0..digits.max(0) {
        num.push('0');
    }
    format!("{sign}{num}{tail}")
}

/// How many fill characters `body` needs to reach the spec's width, or `None`
/// when it already fills it (Go's `f.wid - utf8.RuneCount(b)`, clamped).
fn pad_room(body: &str, spec: &Spec) -> Option<usize> {
    let width = spec.width?;
    let len = body.chars().count();
    (len < width).then(|| width - len)
}

/// Go's `fmt.padString` — the fill for a rendering that is *text*.
///
/// `writePadding` fills with `0` whenever the flag is set, not just on the
/// numeric verbs, so `%010q` of `"z"` is `0000000"z"` and `%010T` of an `int`
/// is `0000000int`. It goes in front of the whole body: text has no sign for it
/// to slot behind, and sniffing one would mangle a string that merely begins
/// `-` or `0x`.
///
/// Left-justifying always fills with spaces, because Go clears the `0` flag the
/// moment it reads a `-` (`doPrintf`: "Do not pad with zeros to the right").
fn pad_text(body: &str, spec: &Spec) -> String {
    let Some(fill) = pad_room(body, spec) else {
        return body.to_string();
    };
    if spec.left {
        return format!("{body}{}", " ".repeat(fill));
    }
    let fill_char = if spec.zero { "0" } else { " " };
    format!("{}{body}", fill_char.repeat(fill))
}

/// Go's `fmt.fmtInteger` / `fmt.fmtFloat` fill — for a rendering that is a
/// *number*, where the zero fill goes behind the sign rather than in front of
/// it.
fn pad_number(body: &str, verb: char, spec: &Spec) -> String {
    let Some(fill) = pad_room(body, spec) else {
        return body.to_string();
    };
    if spec.left {
        return format!("{body}{}", " ".repeat(fill));
    }
    // An explicit precision already fixed the digit count on an integer verb, so
    // Go drops the `0` flag there and pads the rest of the width with spaces:
    // `%05.2d` of `3` is `   03`, not `00003`. A float keeps both, because its
    // precision counts fraction digits rather than leading ones.
    // An infinity or NaN does not look like a number, so Go's `fmtFloat` clears
    // the `0` flag before padding it: `%08g` of `+Inf` is `    +Inf`.
    let non_finite = body
        .trim_start_matches(['-', '+', ' '])
        .starts_with(['I', 'N']);
    let zero = spec.zero
        && !(spec.prec.is_some() && matches!(verb, 'd' | 'x' | 'X' | 'o' | 'O' | 'b'))
        && !non_finite;
    if !zero {
        return format!("{}{body}", " ".repeat(fill));
    }
    // The space the ` ` flag left in place of a sign is part of the sign for
    // this purpose, so the zeros go after it: `% 05d` of `42` is ` 0042`.
    let (sign, rest) = match body.strip_prefix(['-', '+', ' ']) {
        Some(d) => (&body[..1], d),
        None => ("", body),
    };
    // A `#` base prefix sits between the sign and the zeros and does not
    // count toward the width at all: `%#08x` of `-9` is `-0x0000009`, whose
    // seven digits plus the sign make the eight. (Octal's prefix is a `0`,
    // which the fill supplies on its own.)
    let (prefix, digits) = match rest.get(..2) {
        Some(p @ ("0x" | "0X" | "0b" | "0o")) => (p, &rest[2..]),
        _ => ("", rest),
    };
    format!("{sign}{prefix}{}{digits}", "0".repeat(fill + prefix.len()))
}

/// Whether a `fmt` operand renders as a number, and so takes [`pad_number`]'s
/// sign-first zero fill rather than [`pad_text`]'s.
fn is_num_operand(v: &Value) -> bool {
    let v = unname(v);
    arg_uint(&v).is_some()
        || matches!(v, Value::Int(_) | Value::Float(_))
        || unbox_f32(&v).is_some()
}

/// A minimal `strings` and `strconv` standard library. Each exported function
/// is a numbered builtin the compiler dispatches `strings.X` / `strconv.X` calls
/// to. Split/Fields return heap slices; Join reads one.
pub mod stdlib {
    use super::{go_str, heap_alloc, pop_args, HostObj, HEAP};
    use crate::gomath;
    use fusevm::{Value, VM};
    use std::cell::RefCell;

    // strings.*
    pub const TO_UPPER: u16 = 830;
    pub const TO_LOWER: u16 = 831;
    pub const CONTAINS: u16 = 832;
    pub const HAS_PREFIX: u16 = 833;
    pub const HAS_SUFFIX: u16 = 834;
    pub const TRIM_SPACE: u16 = 835;
    pub const SPLIT: u16 = 836;
    pub const JOIN: u16 = 837;
    pub const REPEAT: u16 = 838;
    pub const INDEX: u16 = 839;
    pub const REPLACE_ALL: u16 = 840;
    pub const FIELDS: u16 = 841;
    pub const COUNT: u16 = 842;
    pub const TRIM_PREFIX: u16 = 843;
    pub const TRIM_SUFFIX: u16 = 844;
    pub const TRIM: u16 = 845;
    pub const TITLE: u16 = 846;
    pub const EQUAL_FOLD: u16 = 847;
    pub const LAST_INDEX: u16 = 848;
    pub const REPLACE: u16 = 849;
    // strconv.*
    pub const ITOA: u16 = 850;
    pub const ATOI: u16 = 851;
    pub const PARSE_INT: u16 = 852;
    pub const PARSE_FLOAT: u16 = 853;
    pub const FORMAT_INT: u16 = 854;
    pub const QUOTE: u16 = 855;
    /// `strconv.ErrSyntax` / `strconv.ErrRange` — the sentinel by name.
    pub const STRCONV_ERR: u16 = 856;
    // math.*
    pub const ABS: u16 = 860;
    pub const SQRT: u16 = 861;
    pub const POW: u16 = 862;
    pub const FLOOR: u16 = 863;
    pub const CEIL: u16 = 864;
    pub const ROUND: u16 = 865;
    pub const TRUNC: u16 = 866;
    pub const MOD_F: u16 = 867;
    pub const HYPOT: u16 = 868;
    pub const MAX_F: u16 = 869;
    pub const MIN_F: u16 = 870;
    // math.* trigonometry / exponential / logarithm (added wave).
    pub const SIN: u16 = 907;
    pub const COS: u16 = 908;
    pub const TAN: u16 = 909;
    pub const ASIN: u16 = 910;
    pub const ACOS: u16 = 911;
    pub const ATAN: u16 = 912;
    pub const ATAN2: u16 = 913;
    pub const SINH: u16 = 914;
    pub const COSH: u16 = 915;
    pub const TANH: u16 = 916;
    pub const EXP: u16 = 917;
    pub const LOG: u16 = 918;
    pub const LOG2: u16 = 919;
    pub const LOG10: u16 = 920;
    pub const CBRT: u16 = 921;
    pub const EXP2: u16 = 1050;
    pub const EXPM1: u16 = 1051;
    pub const LOG1P: u16 = 1052;
    pub const ASINH: u16 = 1053;
    pub const ACOSH: u16 = 1054;
    pub const ATANH: u16 = 1055;
    pub const ERF: u16 = 1056;
    pub const ERFC: u16 = 1057;
    pub const GAMMA: u16 = 1058;
    pub const FMA: u16 = 1059;
    // math IEEE special values.
    pub const INF: u16 = 922;
    pub const NAN: u16 = 923;
    pub const IS_INF: u16 = 924;
    pub const IS_NAN: u16 = 925;
    pub const SIGNBIT: u16 = 926;
    pub const COPYSIGN: u16 = 927;
    // math.* IEEE bit patterns (`unsafe` casts in Go's own source).
    pub const FLOAT64_BITS: u16 = 995;
    pub const FLOAT64_FROM_BITS: u16 = 996;
    pub const FLOAT32_BITS: u16 = 997;
    pub const FLOAT32_FROM_BITS: u16 = 998;
    // strings.* / strconv.* (added wave).
    pub const CONTAINS_RUNE: u16 = 972;
    pub const CONTAINS_ANY: u16 = 973;
    pub const INDEX_BYTE: u16 = 974;
    pub const INDEX_RUNE: u16 = 975;
    pub const INDEX_ANY: u16 = 976;
    pub const LAST_INDEX_BYTE: u16 = 977;
    pub const SPLIT_N: u16 = 978;
    pub const TRIM_LEFT: u16 = 979;
    pub const TRIM_RIGHT: u16 = 980;
    pub const COMPARE: u16 = 981;
    pub const PARSE_BOOL: u16 = 982;
    pub const FORMAT_BOOL: u16 = 983;
    pub const FORMAT_FLOAT: u16 = 984;
    pub const QUOTE_RUNE: u16 = 985;
    pub const PARSE_UINT: u16 = 988;
    pub const FORMAT_UINT: u16 = 989;
    // strconv quoting variants and rune classes (`strconv.IsPrint` tables).
    pub const QUOTE_TO_ASCII: u16 = 928;
    pub const QUOTE_RUNE_TO_ASCII: u16 = 929;
    pub const QUOTE_TO_GRAPHIC: u16 = 930;
    pub const QUOTE_RUNE_TO_GRAPHIC: u16 = 931;
    pub const CAN_BACKQUOTE: u16 = 932;
    pub const IS_PRINT: u16 = 933;
    pub const IS_GRAPHIC: u16 = 934;
    pub const TO_TITLE: u16 = 935;
    // sort.*
    pub const SORT_INTS: u16 = 875;
    pub const SORT_STRINGS: u16 = 876;
    pub const SORT_FLOAT64S: u16 = 877;
    // os.*
    pub const GETENV: u16 = 880;
    pub const OS_EXIT: u16 = 936;
    pub const OS_ARGS: u16 = 937;

    /// Resolve `pkg.func` to a stdlib builtin id, or `None` if unknown.
    pub fn resolve(pkg: &str, func: &str) -> Option<u16> {
        Some(match (pkg, func) {
            ("strings", "ToUpper") => TO_UPPER,
            ("strings", "ToLower") => TO_LOWER,
            ("strings", "ToTitle") => TO_TITLE,
            ("strings", "Contains") => CONTAINS,
            ("strings", "HasPrefix") => HAS_PREFIX,
            ("strings", "HasSuffix") => HAS_SUFFIX,
            ("strings", "TrimSpace") => TRIM_SPACE,
            ("strings", "Split") => SPLIT,
            ("strings", "Join") => JOIN,
            ("strings", "Repeat") => REPEAT,
            ("strings", "Index") => INDEX,
            ("strings", "Replace") => REPLACE,
            ("strings", "ReplaceAll") => REPLACE_ALL,
            ("strings", "Fields") => FIELDS,
            ("strings", "Count") => COUNT,
            ("strings", "TrimPrefix") => TRIM_PREFIX,
            ("strings", "TrimSuffix") => TRIM_SUFFIX,
            ("strings", "Trim") => TRIM,
            ("strings", "Title") => TITLE,
            ("strings", "EqualFold") => EQUAL_FOLD,
            ("strings", "LastIndex") => LAST_INDEX,
            ("strings", "ContainsRune") => CONTAINS_RUNE,
            ("strings", "ContainsAny") => CONTAINS_ANY,
            ("strings", "IndexByte") => INDEX_BYTE,
            ("strings", "IndexRune") => INDEX_RUNE,
            ("strings", "IndexAny") => INDEX_ANY,
            ("strings", "LastIndexByte") => LAST_INDEX_BYTE,
            ("strings", "SplitN") => SPLIT_N,
            ("strings", "TrimLeft") => TRIM_LEFT,
            ("strings", "TrimRight") => TRIM_RIGHT,
            ("strings", "Compare") => COMPARE,
            ("strconv", "ParseBool") => PARSE_BOOL,
            ("strconv", "FormatBool") => FORMAT_BOOL,
            ("strconv", "FormatFloat") => FORMAT_FLOAT,
            ("strconv", "QuoteRune") => QUOTE_RUNE,
            ("strconv", "Itoa") => ITOA,
            ("strconv", "Atoi") => ATOI,
            ("strconv", "ParseInt") => PARSE_INT,
            ("strconv", "ParseUint") => PARSE_UINT,
            ("strconv", "FormatUint") => FORMAT_UINT,
            ("strconv", "ParseFloat") => PARSE_FLOAT,
            ("strconv", "FormatInt") => FORMAT_INT,
            ("strconv", "Quote") => QUOTE,
            ("strconv", "QuoteToASCII") => QUOTE_TO_ASCII,
            ("strconv", "QuoteRuneToASCII") => QUOTE_RUNE_TO_ASCII,
            ("strconv", "QuoteToGraphic") => QUOTE_TO_GRAPHIC,
            ("strconv", "QuoteRuneToGraphic") => QUOTE_RUNE_TO_GRAPHIC,
            ("strconv", "CanBackquote") => CAN_BACKQUOTE,
            ("strconv", "IsPrint") => IS_PRINT,
            ("strconv", "IsGraphic") => IS_GRAPHIC,
            ("math", "Abs") => ABS,
            ("math", "Sqrt") => SQRT,
            ("math", "Pow") => POW,
            ("math", "Floor") => FLOOR,
            ("math", "Ceil") => CEIL,
            ("math", "Round") => ROUND,
            ("math", "Trunc") => TRUNC,
            ("math", "Mod") => MOD_F,
            ("math", "Hypot") => HYPOT,
            ("math", "Max") => MAX_F,
            ("math", "Min") => MIN_F,
            ("math", "Sin") => SIN,
            ("math", "Cos") => COS,
            ("math", "Tan") => TAN,
            ("math", "Asin") => ASIN,
            ("math", "Acos") => ACOS,
            ("math", "Atan") => ATAN,
            ("math", "Atan2") => ATAN2,
            ("math", "Sinh") => SINH,
            ("math", "Cosh") => COSH,
            ("math", "Tanh") => TANH,
            ("math", "Exp") => EXP,
            ("math", "Log") => LOG,
            ("math", "Log2") => LOG2,
            ("math", "Log10") => LOG10,
            ("math", "Cbrt") => CBRT,
            ("math", "Exp2") => EXP2,
            ("math", "Expm1") => EXPM1,
            ("math", "Log1p") => LOG1P,
            ("math", "Asinh") => ASINH,
            ("math", "Acosh") => ACOSH,
            ("math", "Atanh") => ATANH,
            ("math", "Erf") => ERF,
            ("math", "Erfc") => ERFC,
            ("math", "Gamma") => GAMMA,
            ("math", "FMA") => FMA,
            ("math", "Inf") => INF,
            ("math", "NaN") => NAN,
            ("math", "IsInf") => IS_INF,
            ("math", "IsNaN") => IS_NAN,
            ("math", "Signbit") => SIGNBIT,
            ("math", "Copysign") => COPYSIGN,
            ("math", "Float64bits") => FLOAT64_BITS,
            ("math", "Float64frombits") => FLOAT64_FROM_BITS,
            ("math", "Float32bits") => FLOAT32_BITS,
            ("math", "Float32frombits") => FLOAT32_FROM_BITS,
            ("sort", "Ints") => SORT_INTS,
            ("sort", "Strings") => SORT_STRINGS,
            ("sort", "Float64s") => SORT_FLOAT64S,
            ("os", "Getenv") => GETENV,
            ("os", "Exit") => OS_EXIT,
            _ => return None,
        })
    }

    /// Whether `pkg.func` returns Go's `(value, error)` pair rather than a bare
    /// value — so the compiler destructures it and rejects its use where one
    /// value is expected.
    pub fn returns_error(pkg: &str, func: &str) -> bool {
        matches!(
            (pkg, func),
            ("strconv", "Atoi")
                | ("strconv", "ParseInt")
                | ("strconv", "ParseUint")
                | ("strconv", "ParseFloat")
                | ("strconv", "ParseBool")
                // The three printers return `(n int, err error)` too, so
                // `n, err := fmt.Println(…)` destructures instead of binding
                // both names to nil, and `x := fmt.Println(…)` is refused as
                // the multiple-value assignment Go calls it.
                | ("fmt", "Print")
                | ("fmt", "Printf")
                | ("fmt", "Println")
        )
    }

    /// Resolve a package constant `pkg.NAME` (e.g. `math.Pi`) to its value, or
    /// `None` if unknown. Used by the compiler for bare selector values.
    pub fn resolve_const(pkg: &str, name: &str) -> Option<Value> {
        Some(match (pkg, name) {
            ("math", "Pi") => Value::Float(std::f64::consts::PI),
            ("math", "E") => Value::Float(std::f64::consts::E),
            ("math", "Sqrt2") => Value::Float(std::f64::consts::SQRT_2),
            ("math", "MaxInt64") => Value::Int(i64::MAX),
            ("math", "MinInt64") => Value::Int(i64::MIN),
            ("math", "MaxInt") => Value::Int(i64::MAX),
            ("math", "MinInt") => Value::Int(i64::MIN),
            ("math", "MaxInt8") => Value::Int(i8::MAX.into()),
            ("math", "MinInt8") => Value::Int(i8::MIN.into()),
            ("math", "MaxInt16") => Value::Int(i16::MAX.into()),
            ("math", "MinInt16") => Value::Int(i16::MIN.into()),
            ("math", "MaxInt32") => Value::Int(i32::MAX.into()),
            ("math", "MinInt32") => Value::Int(i32::MIN.into()),
            ("math", "MaxUint8") => Value::Int(u8::MAX.into()),
            ("math", "MaxUint16") => Value::Int(u16::MAX.into()),
            ("math", "MaxUint32") => Value::Int(u32::MAX.into()),
            // Above `i64`: the two's-complement bit pattern, which is how a
            // `uint64` value is held. Go accepts the constant only where a
            // `uint64` / `uint` is wanted, and those print it unsigned.
            ("math", "MaxUint64") | ("math", "MaxUint") => Value::Int(u64::MAX as i64),
            ("strconv", "IntSize") => Value::Int(64),
            ("math", "MaxFloat64") => Value::Float(f64::MAX),
            // The smallest subnormal, 0x1p-1074.
            ("math", "SmallestNonzeroFloat64") => Value::Float(f64::from_bits(1)),
            ("math", "MaxFloat32") => Value::Float(f32::MAX.into()),
            // The smallest float32 subnormal, 0x1p-149.
            ("math", "SmallestNonzeroFloat32") => Value::Float(f32::from_bits(1).into()),
            ("math", "Phi") => Value::Float(1.618_033_988_749_895),
            ("math", "SqrtE") => Value::Float(1.648_721_270_700_128_2),
            ("math", "SqrtPi") => Value::Float(1.772_453_850_905_516),
            ("math", "SqrtPhi") => Value::Float(1.272_019_649_514_069),
            ("math", "Ln2") => Value::Float(std::f64::consts::LN_2),
            ("math", "Log2E") => Value::Float(std::f64::consts::LOG2_E),
            ("math", "Ln10") => Value::Float(std::f64::consts::LN_10),
            ("math", "Log10E") => Value::Float(std::f64::consts::LOG10_E),
            _ => return None,
        })
    }

    pub fn install(vm: &mut VM) {
        // Go maps case rune by rune with the simple mappings (`strings.Map`
        // over `unicode.ToUpper`), never lengthening a string the way Rust's
        // full mappings do (`ß` stays `ß`).
        vm.register_builtin(TO_UPPER, |vm, a| {
            s1(vm, a, |s| map_runes(s, crate::unicase::to_upper))
        });
        vm.register_builtin(TO_LOWER, |vm, a| {
            s1(vm, a, |s| map_runes(s, crate::unicase::to_lower))
        });
        vm.register_builtin(TO_TITLE, |vm, a| {
            s1(vm, a, |s| map_runes(s, crate::unicase::to_title))
        });
        vm.register_builtin(TRIM_SPACE, |vm, a| s1(vm, a, |s| s.trim().to_string()));
        vm.register_builtin(CONTAINS, |vm, a| b2(vm, a, |s, p| s.contains(p)));
        vm.register_builtin(HAS_PREFIX, |vm, a| b2(vm, a, |s, p| s.starts_with(p)));
        vm.register_builtin(HAS_SUFFIX, |vm, a| b2(vm, a, |s, p| s.ends_with(p)));
        vm.register_builtin(INDEX, b_index);
        vm.register_builtin(REPEAT, b_repeat);
        vm.register_builtin(REPLACE, b_replace);
        vm.register_builtin(REPLACE_ALL, b_replace_all);
        vm.register_builtin(SPLIT, b_split);
        vm.register_builtin(FIELDS, b_fields);
        vm.register_builtin(JOIN, b_join);
        vm.register_builtin(ITOA, b_itoa);
        vm.register_builtin(ATOI, b_atoi);
        vm.register_builtin(PARSE_UINT, b_parse_uint);
        vm.register_builtin(FORMAT_UINT, b_format_uint);
        // extra strings.*
        vm.register_builtin(COUNT, b_count);
        vm.register_builtin(TRIM_PREFIX, |vm, a| {
            two_str(vm, a, |s, p| s.strip_prefix(p).unwrap_or(s).to_string())
        });
        vm.register_builtin(TRIM_SUFFIX, |vm, a| {
            two_str(vm, a, |s, p| s.strip_suffix(p).unwrap_or(s).to_string())
        });
        vm.register_builtin(TRIM, |vm, a| {
            two_str(vm, a, |s, cut| {
                s.trim_matches(|c| cut.contains(c)).to_string()
            })
        });
        vm.register_builtin(TITLE, |vm, a| s1(vm, a, title_case));
        vm.register_builtin(EQUAL_FOLD, |vm, a| b2(vm, a, equal_fold));
        vm.register_builtin(LAST_INDEX, b_last_index);
        // `strings.ContainsRune` / `IndexRune` take a `rune`, which reaches here
        // as the code point rather than a string.
        vm.register_builtin(CONTAINS_RUNE, |vm, a| {
            let args = pop_args(vm, a);
            let s = args.first().map(go_str).unwrap_or_default();
            Value::bool(rune_of(args.get(1)).is_some_and(|r| s.contains(r)))
        });
        vm.register_builtin(INDEX_RUNE, |vm, a| {
            let args = pop_args(vm, a);
            let s = args.first().map(go_str).unwrap_or_default();
            let at = rune_of(args.get(1)).and_then(|r| s.find(r));
            Value::Int(at.map(|b| b as i64).unwrap_or(-1))
        });
        vm.register_builtin(CONTAINS_ANY, |vm, a| {
            b2(vm, a, |s, chars| s.contains(|c| chars.contains(c)))
        });
        // `IndexByte` / `LastIndexByte` answer in *bytes*, over bytes: a byte of
        // a multi-byte rune is a legitimate match, which searching by `char`
        // would miss.
        vm.register_builtin(INDEX_BYTE, |vm, a| {
            let args = pop_args(vm, a);
            let s = args.first().map(go_str).unwrap_or_default();
            let b = args.get(1).map(|v| v.to_int()).unwrap_or(-1);
            let at = u8::try_from(b)
                .ok()
                .and_then(|b| s.bytes().position(|x| x == b));
            Value::Int(at.map(|i| i as i64).unwrap_or(-1))
        });
        vm.register_builtin(LAST_INDEX_BYTE, |vm, a| {
            let args = pop_args(vm, a);
            let s = args.first().map(go_str).unwrap_or_default();
            let b = args.get(1).map(|v| v.to_int()).unwrap_or(-1);
            let at = u8::try_from(b)
                .ok()
                .and_then(|b| s.bytes().rposition(|x| x == b));
            Value::Int(at.map(|i| i as i64).unwrap_or(-1))
        });
        vm.register_builtin(INDEX_ANY, |vm, a| {
            let args = pop_args(vm, a);
            let s = args.first().map(go_str).unwrap_or_default();
            let chars = args.get(1).map(go_str).unwrap_or_default();
            let at = s.find(|c| chars.contains(c));
            Value::Int(at.map(|b| b as i64).unwrap_or(-1))
        });
        vm.register_builtin(SPLIT_N, b_split_n);
        vm.register_builtin(TRIM_LEFT, |vm, a| {
            two_str(vm, a, |s, cut| {
                s.trim_start_matches(|c| cut.contains(c)).to_string()
            })
        });
        vm.register_builtin(TRIM_RIGHT, |vm, a| {
            two_str(vm, a, |s, cut| {
                s.trim_end_matches(|c| cut.contains(c)).to_string()
            })
        });
        vm.register_builtin(COMPARE, |vm, a| {
            let args = pop_args(vm, a);
            let s = args.first().map(go_str).unwrap_or_default();
            let t = args.get(1).map(go_str).unwrap_or_default();
            Value::Int(match s.cmp(&t) {
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            })
        });
        vm.register_builtin(PARSE_BOOL, b_parse_bool);
        vm.register_builtin(FORMAT_BOOL, |vm, a| {
            let args = pop_args(vm, a);
            let b = matches!(args.first(), Some(Value::Bool(true)));
            Value::str(if b { "true" } else { "false" })
        });
        vm.register_builtin(FORMAT_FLOAT, b_format_float);
        vm.register_builtin(QUOTE_RUNE, |vm, a| {
            let args = pop_args(vm, a);
            Value::str(super::go_quote_rune(
                args.first().map(|v| v.to_int()).unwrap_or(0),
            ))
        });
        // extra strconv.*
        vm.register_builtin(PARSE_INT, b_parse_int);
        vm.register_builtin(PARSE_FLOAT, b_parse_float);
        vm.register_builtin(FORMAT_INT, b_format_int);
        // `strconv.Quote` is the same double-quoted Go literal `%q` produces —
        // escapes and all, which wrapping the raw string in quotes was not.
        vm.register_builtin(QUOTE, |vm, a| s1(vm, a, super::go_quote));
        vm.register_builtin(QUOTE_TO_ASCII, |vm, a| {
            s1(vm, a, |s| super::go_quote_with(s, '"', true, false))
        });
        vm.register_builtin(QUOTE_TO_GRAPHIC, |vm, a| {
            s1(vm, a, |s| super::go_quote_with(s, '"', false, true))
        });
        vm.register_builtin(QUOTE_RUNE_TO_ASCII, |vm, a| {
            let args = pop_args(vm, a);
            let r = args.first().map(|v| v.to_int()).unwrap_or(0);
            Value::str(super::go_quote_rune_with(r, true, false))
        });
        vm.register_builtin(QUOTE_RUNE_TO_GRAPHIC, |vm, a| {
            let args = pop_args(vm, a);
            let r = args.first().map(|v| v.to_int()).unwrap_or(0);
            Value::str(super::go_quote_rune_with(r, false, true))
        });
        vm.register_builtin(CAN_BACKQUOTE, |vm, a| {
            let args = pop_args(vm, a);
            Value::Bool(super::go_can_backquote(
                &args.first().map(go_str).unwrap_or_default(),
            ))
        });
        // `IsPrint`/`IsGraphic` take a rune; a negative one is no code point.
        vm.register_builtin(IS_PRINT, |vm, a| {
            let args = pop_args(vm, a);
            let r = args.first().map(|v| v.to_int()).unwrap_or(-1);
            Value::Bool(u32::try_from(r).is_ok_and(crate::isprint::is_print))
        });
        vm.register_builtin(IS_GRAPHIC, |vm, a| {
            let args = pop_args(vm, a);
            let r = args.first().map(|v| v.to_int()).unwrap_or(-1);
            Value::Bool(u32::try_from(r).is_ok_and(crate::isprint::is_graphic))
        });
        vm.register_builtin(STRCONV_ERR, b_strconv_err);
        // math.*
        vm.register_builtin(ABS, |vm, a| math1(vm, a, f64::abs));
        vm.register_builtin(SQRT, |vm, a| math1(vm, a, f64::sqrt));
        vm.register_builtin(FLOOR, |vm, a| math1(vm, a, f64::floor));
        vm.register_builtin(CEIL, |vm, a| math1(vm, a, f64::ceil));
        vm.register_builtin(ROUND, |vm, a| math1(vm, a, f64::round));
        vm.register_builtin(TRUNC, |vm, a| math1(vm, a, f64::trunc));
        vm.register_builtin(POW, |vm, a| math2(vm, a, gomath::pow));
        vm.register_builtin(MOD_F, |vm, a| math2(vm, a, |x, y| x % y));
        vm.register_builtin(HYPOT, |vm, a| math2(vm, a, gomath::hypot));
        vm.register_builtin(MAX_F, |vm, a| math2(vm, a, go_max));
        vm.register_builtin(MIN_F, |vm, a| math2(vm, a, go_min));
        vm.register_builtin(SIN, |vm, a| math1(vm, a, gomath::sin));
        vm.register_builtin(COS, |vm, a| math1(vm, a, gomath::cos));
        vm.register_builtin(TAN, |vm, a| math1(vm, a, gomath::tan));
        vm.register_builtin(ASIN, |vm, a| math1(vm, a, gomath::asin));
        vm.register_builtin(ACOS, |vm, a| math1(vm, a, gomath::acos));
        vm.register_builtin(ATAN, |vm, a| math1(vm, a, gomath::atan));
        vm.register_builtin(ATAN2, |vm, a| math2(vm, a, gomath::atan2));
        vm.register_builtin(SINH, |vm, a| math1(vm, a, gomath::sinh));
        vm.register_builtin(COSH, |vm, a| math1(vm, a, gomath::cosh));
        vm.register_builtin(TANH, |vm, a| math1(vm, a, gomath::tanh));
        vm.register_builtin(EXP, |vm, a| math1(vm, a, gomath::exp));
        vm.register_builtin(LOG, |vm, a| math1(vm, a, gomath::log));
        vm.register_builtin(LOG2, |vm, a| math1(vm, a, gomath::log2));
        vm.register_builtin(LOG10, |vm, a| math1(vm, a, gomath::log10));
        vm.register_builtin(CBRT, |vm, a| math1(vm, a, gomath::cbrt));
        vm.register_builtin(EXP2, |vm, a| math1(vm, a, gomath::exp2));
        vm.register_builtin(EXPM1, |vm, a| math1(vm, a, gomath::expm1));
        vm.register_builtin(LOG1P, |vm, a| math1(vm, a, gomath::log1p));
        vm.register_builtin(ASINH, |vm, a| math1(vm, a, gomath::asinh));
        vm.register_builtin(ACOSH, |vm, a| math1(vm, a, gomath::acosh));
        vm.register_builtin(ATANH, |vm, a| math1(vm, a, gomath::atanh));
        vm.register_builtin(ERF, |vm, a| math1(vm, a, gomath::erf));
        vm.register_builtin(ERFC, |vm, a| math1(vm, a, gomath::erfc));
        vm.register_builtin(GAMMA, |vm, a| math1(vm, a, gomath::gamma));
        vm.register_builtin(FMA, |vm, a| {
            let args = pop_args(vm, a);
            let f = |i: usize| args.get(i).map_or(0.0, |v| v.to_float());
            Value::Float(f(0).mul_add(f(1), f(2)))
        });
        // Go's `Inf(sign)`: `+Inf` for `sign >= 0`, `-Inf` otherwise.
        vm.register_builtin(INF, |vm, a| {
            let sign = pop_args(vm, a).first().map_or(0, |v| v.to_int());
            Value::Float(if sign >= 0 {
                f64::INFINITY
            } else {
                f64::NEG_INFINITY
            })
        });
        vm.register_builtin(NAN, |vm, a| {
            pop_args(vm, a);
            Value::Float(f64::NAN)
        });
        // Go's `IsInf(f, sign)`: `+Inf` for `sign > 0`, `-Inf` for `sign < 0`,
        // either for `0`.
        vm.register_builtin(IS_INF, |vm, a| {
            let args = pop_args(vm, a);
            let f = args.first().map_or(0.0, |v| v.to_float());
            let sign = args.get(1).map_or(0, |v| v.to_int());
            Value::Bool((sign >= 0 && f == f64::INFINITY) || (sign <= 0 && f == f64::NEG_INFINITY))
        });
        vm.register_builtin(IS_NAN, |vm, a| {
            Value::Bool(
                pop_args(vm, a)
                    .first()
                    .is_some_and(|v| v.to_float().is_nan()),
            )
        });
        vm.register_builtin(SIGNBIT, |vm, a| {
            Value::Bool(
                pop_args(vm, a)
                    .first()
                    .is_some_and(|v| v.to_float().is_sign_negative()),
            )
        });
        vm.register_builtin(COPYSIGN, |vm, a| math2(vm, a, f64::copysign));
        // A `uint64` / `uint32` is held as its bit pattern in an `i64`.
        vm.register_builtin(FLOAT64_BITS, |vm, a| {
            let args = pop_args(vm, a);
            let f = args.first().map(super::arg_float).unwrap_or(0.0);
            Value::Int(f.to_bits() as i64)
        });
        vm.register_builtin(FLOAT64_FROM_BITS, |vm, a| {
            let args = pop_args(vm, a);
            let b = args.first().map(|v| v.to_int()).unwrap_or(0);
            Value::Float(f64::from_bits(b as u64))
        });
        vm.register_builtin(FLOAT32_BITS, |vm, a| {
            let args = pop_args(vm, a);
            let f = args.first().map(super::arg_float).unwrap_or(0.0);
            Value::Int(i64::from((f as f32).to_bits()))
        });
        vm.register_builtin(FLOAT32_FROM_BITS, |vm, a| {
            let args = pop_args(vm, a);
            let b = args.first().map(|v| v.to_int()).unwrap_or(0);
            Value::Float(f64::from(f32::from_bits(b as u32)))
        });
        // sort.*
        vm.register_builtin(SORT_INTS, |vm, a| {
            sort_slice(vm, a, |x, y| x.to_int().cmp(&y.to_int()))
        });
        vm.register_builtin(SORT_FLOAT64S, |vm, a| {
            sort_slice(vm, a, |x, y| {
                x.to_float()
                    .partial_cmp(&y.to_float())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        });
        vm.register_builtin(SORT_STRINGS, |vm, a| {
            sort_slice(vm, a, |x, y| go_str(x).cmp(&go_str(y)))
        });
        // os.*
        vm.register_builtin(GETENV, |vm, a| {
            let args = pop_args(vm, a);
            let k = args.first().map(go_str).unwrap_or_default();
            Value::str(std::env::var(&k).unwrap_or_default())
        });
        // `os.Args`: the program name, then its arguments.
        vm.register_builtin(OS_ARGS, |vm, a| {
            pop_args(vm, a);
            let args = super::program_args();
            Value::Obj(heap_alloc(HostObj::slice(
                args.into_iter().map(Value::str).collect(),
            )))
        });
        // `os.Exit(code)`: end the program now with `code` — no deferred call
        // runs, as in Go. Output already written is flushed first.
        vm.register_builtin(OS_EXIT, |vm, a| {
            let code = pop_args(vm, a).first().map(|v| v.to_int()).unwrap_or(0);
            crate::stdio::exit(vm, code as i32, String::new());
            Value::Undef
        });
    }

    /// A two-string-arg → string builtin.
    fn two_str(vm: &mut VM, argc: u8, f: impl Fn(&str, &str) -> String) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let p = args.get(1).map(go_str).unwrap_or_default();
        Value::str(f(&s, &p))
    }

    /// A one-float-arg → float `math` builtin.
    fn math1(vm: &mut VM, argc: u8, f: impl Fn(f64) -> f64) -> Value {
        let args = pop_args(vm, argc);
        Value::Float(f(args.first().map(|v| v.to_float()).unwrap_or(0.0)))
    }

    /// A two-float-arg → float `math` builtin.
    /// `math.Max`: `+Inf` beats `NaN`, any other `NaN` wins, and `+0` beats `-0`.
    fn go_max(x: f64, y: f64) -> f64 {
        if x == f64::INFINITY || y == f64::INFINITY {
            f64::INFINITY
        } else if x.is_nan() || y.is_nan() {
            f64::NAN
        } else if x == 0.0 && y == 0.0 {
            if x.is_sign_negative() {
                y
            } else {
                x
            }
        } else if x > y {
            x
        } else {
            y
        }
    }

    /// `math.Min`: `-Inf` beats `NaN`, any other `NaN` wins, and `-0` beats `+0`.
    fn go_min(x: f64, y: f64) -> f64 {
        if x == f64::NEG_INFINITY || y == f64::NEG_INFINITY {
            f64::NEG_INFINITY
        } else if x.is_nan() || y.is_nan() {
            f64::NAN
        } else if x == 0.0 && y == 0.0 {
            if x.is_sign_negative() {
                x
            } else {
                y
            }
        } else if x < y {
            x
        } else {
            y
        }
    }

    fn math2(vm: &mut VM, argc: u8, f: impl Fn(f64, f64) -> f64) -> Value {
        let args = pop_args(vm, argc);
        let a = args.first().map(|v| v.to_float()).unwrap_or(0.0);
        let b = args.get(1).map(|v| v.to_float()).unwrap_or(0.0);
        Value::Float(f(a, b))
    }

    /// Sort a heap slice in place by `cmp`. Returns nil (sort.* are void).
    fn sort_slice(
        vm: &mut VM,
        argc: u8,
        cmp: impl Fn(&Value, &Value) -> std::cmp::Ordering,
    ) -> Value {
        let args = pop_args(vm, argc);
        if let Some(Value::Obj(id)) = args.first() {
            // Sort the backing in place over the (sub-)slice's element range, so
            // sorting a view (`sort.Ints(s[1:4])`) sorts through the parent.
            if let Some((backing, offset, len)) = super::slice_backing(*id) {
                HEAP.with(|h| {
                    if let Some(HostObj::Slice { elems: a, .. }) =
                        h.borrow_mut().get_mut(backing as usize)
                    {
                        a[offset..offset + len].sort_by(cmp);
                    }
                });
            }
        }
        Value::Undef
    }

    /// `strings.Map(f, s)` for a rune-to-rune mapping that never drops a rune.
    fn map_runes(s: &str, f: fn(u32) -> u32) -> String {
        map_runes_with(s, f)
    }

    /// `strings.Title`: every rune that follows a separator is mapped to title
    /// case (`unicode.ToTitle`).
    fn title_case(s: &str) -> String {
        let mut prev = ' ' as u32;
        map_runes_with(s, |r| {
            let out = if is_separator(prev) {
                crate::unicase::to_title(r)
            } else {
                r
            };
            prev = r;
            out
        })
    }

    fn map_runes_with(s: &str, mut f: impl FnMut(u32) -> u32) -> String {
        s.chars()
            .map(|c| char::from_u32(f(c as u32)).unwrap_or('\u{fffd}'))
            .collect()
    }

    /// `strings.isSeparator`: ASCII alphanumerics and underscore are not
    /// separators; other ASCII is. Beyond ASCII, letters and digits are not,
    /// and of the rest only spaces are.
    fn is_separator(r: u32) -> bool {
        if r <= 0x7F {
            let c = r as u8;
            return !(c.is_ascii_alphanumeric() || c == b'_');
        }
        if crate::unicase::is_letter(r) || crate::unicase::is_digit(r) {
            return false;
        }
        crate::unicase::is_space(r)
    }

    /// `strings.EqualFold`: equal under simple Unicode case folding, walking
    /// each rune's `unicode.SimpleFold` orbit.
    fn equal_fold(s: &str, t: &str) -> bool {
        let mut tc = t.chars();
        for sc in s.chars() {
            let Some(tch) = tc.next() else {
                return false;
            };
            let (mut sr, mut tr) = (sc as u32, tch as u32);
            if tr == sr {
                continue;
            }
            // Make sr < tr to simplify what follows.
            if tr < sr {
                std::mem::swap(&mut tr, &mut sr);
            }
            // Fast check for ASCII.
            if tr < 0x80 {
                // ASCII only, sr/tr must be upper/lower case
                if (u32::from(b'A')..=u32::from(b'Z')).contains(&sr) && tr == sr + 32 {
                    continue;
                }
                return false;
            }
            // General case. SimpleFold(x) returns the next equivalent rune > x
            // or wraps around to smaller values.
            let mut r = crate::unicase::simple_fold(sr);
            while r != sr && r < tr {
                r = crate::unicase::simple_fold(r);
            }
            if r == tr {
                continue;
            }
            return false;
        }
        tc.next().is_none()
    }

    fn b_count(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let sub = args.get(1).map(go_str).unwrap_or_default();
        Value::Int(if sub.is_empty() {
            s.chars().count() as i64 + 1
        } else {
            s.matches(&sub).count() as i64
        })
    }

    fn b_last_index(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let sub = args.get(1).map(go_str).unwrap_or_default();
        Value::Int(s.rfind(&sub).map(|b| b as i64).unwrap_or(-1))
    }

    /// `strconv.ParseInt(s, base, bitSize) (int64, error)`.
    fn b_parse_int(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let base = args.get(1).map(|v| v.to_int()).unwrap_or(10);
        let bit_size = args.get(2).map(|v| v.to_int()).unwrap_or(64);
        parse_signed(&s, base, bit_size, "ParseInt")
    }

    /// `strconv.ParseFloat(s, bitSize) (float64, error)`. An overflowing literal
    /// yields ±Inf *and* a range error, as Go's does; a written `Inf` does not.
    /// A `bitSize` of 32 rounds to `float32` first and returns that value
    /// widened, so `0.1` comes back as `0.10000000149011612`.
    fn b_parse_float(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let bit_size = args.get(1).map_or(64, |v| v.to_int());
        let Some(f) = parse_go_float(&s) else {
            return parsed(Value::Float(0.0), Some(num_error("ParseFloat", &s, SYNTAX)));
        };
        let spelled_inf = s
            .trim_start_matches(['+', '-'])
            .to_ascii_lowercase()
            .starts_with("inf");
        let f = if bit_size == 32 { f as f32 as f64 } else { f };
        if f.is_infinite() && !spelled_inf {
            return parsed(Value::Float(f), Some(num_error("ParseFloat", &s, RANGE)));
        }
        parsed(Value::Float(f), None)
    }

    /// Go's float literal grammar for `strconv.ParseFloat`: an optional sign,
    /// then `inf`/`infinity`/`nan` in any case, a decimal float, or a hex float
    /// (`0x1.8p1`, whose `p` exponent is mandatory); `_` may separate digits
    /// where `underscore_ok` allows. Rust's own `f64::parse` covers the
    /// decimal and special spellings once underscores are stripped.
    fn parse_go_float(s: &str) -> Option<f64> {
        let cleaned: String = if s.contains('_') {
            if !underscore_ok(s) {
                return None;
            }
            s.chars().filter(|&c| c != '_').collect()
        } else {
            s.to_string()
        };
        let (neg, body) = match cleaned.as_bytes().first() {
            Some(b'-') => (true, &cleaned[1..]),
            Some(b'+') => (false, &cleaned[1..]),
            _ => (false, cleaned.as_str()),
        };
        // Go has no signed NaN.
        if body.len() != cleaned.len() && body.eq_ignore_ascii_case("nan") {
            return None;
        }
        let magnitude = match body.get(..2) {
            Some(p) if p.eq_ignore_ascii_case("0x") => parse_hex_float(&body[2..])?,
            _ => body.parse::<f64>().ok()?,
        };
        Some(if neg { -magnitude } else { magnitude })
    }

    /// The magnitude of a hex float body (the text after `0x`): hex mantissa
    /// digits with an optional point, then the mandatory `p` binary exponent.
    fn parse_hex_float(s: &str) -> Option<f64> {
        let b = s.as_bytes();
        let (mut mant, mut sticky, mut exp2) = (0u64, false, 0i64);
        let (mut digits, mut seen_dot, mut i) = (0, false, 0);
        while i < b.len() {
            match b[i] {
                b'.' if !seen_dot => seen_dot = true,
                c if c.is_ascii_hexdigit() => {
                    let d = (c as char).to_digit(16)? as u64;
                    digits += 1;
                    if mant >> 60 == 0 {
                        mant = mant << 4 | d;
                        exp2 -= 4 * i64::from(seen_dot);
                    } else {
                        // Past 64 bits: keep only whether anything nonzero was dropped.
                        sticky |= d != 0;
                        exp2 += 4 * i64::from(!seen_dot);
                    }
                }
                _ => break,
            }
            i += 1;
        }
        if digits == 0 || !matches!(b.get(i), Some(b'p' | b'P')) {
            return None;
        }
        let exp = s[i + 1..].parse::<i32>().ok()?;
        let mut f = (mant | u64::from(sticky)) as f64;
        let mut e = exp2 + i64::from(exp);
        while e != 0 && f != 0.0 && f.is_finite() {
            let step = e.clamp(-1000, 1000);
            f *= 2f64.powi(step as i32);
            e -= step;
        }
        Some(f)
    }

    fn b_format_int(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let n = args.first().map(|v| v.to_int()).unwrap_or(0);
        let base = args.get(1).map(|v| v.to_int()).unwrap_or(10);
        format_bits(vm, n < 0, n.unsigned_abs(), base)
    }

    /// `strconv.FormatUint(i uint64, base int) string` — the `uint64` held as
    /// its bit pattern, formatted as the unsigned value it is.
    fn b_format_uint(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let n = args.first().map(|v| v.to_int()).unwrap_or(0);
        let base = args.get(1).map(|v| v.to_int()).unwrap_or(10);
        format_bits(vm, false, n as u64, base)
    }

    /// Go's `formatBits`: `mag` in `base`, with a leading `-` when `neg`.
    fn format_bits(vm: &mut VM, neg: bool, mag: u64, base: i64) -> Value {
        // Go's `formatBits`: any base from 2 to 36, a negative number as a
        // `-` and its magnitude — not the two's-complement bits Rust's `{:x}`
        // writes for an `i64`.
        const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
        if !(2..=36).contains(&base) {
            super::plain_panic(vm, "strconv: illegal AppendInt/FormatInt base".to_string());
            return Value::Undef;
        }
        let (b, mut mag) = (base as u64, mag);
        let mut out = Vec::new();
        loop {
            out.push(DIGITS[(mag % b) as usize]);
            mag /= b;
            if mag == 0 {
                break;
            }
        }
        if neg {
            out.push(b'-');
        }
        out.reverse();
        Value::str(String::from_utf8(out).unwrap_or_default())
    }

    /// A one-string-arg → string builtin.
    fn s1(vm: &mut VM, argc: u8, f: impl Fn(&str) -> String) -> Value {
        let args = pop_args(vm, argc);
        Value::str(f(&args.first().map(go_str).unwrap_or_default()))
    }

    /// A two-string-arg → bool builtin.
    fn b2(vm: &mut VM, argc: u8, f: impl Fn(&str, &str) -> bool) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let p = args.get(1).map(go_str).unwrap_or_default();
        Value::bool(f(&s, &p))
    }

    fn b_index(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let sub = args.get(1).map(go_str).unwrap_or_default();
        Value::Int(s.find(&sub).map(|b| b as i64).unwrap_or(-1))
    }

    fn b_repeat(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let n = args.get(1).map(|v| v.to_int()).unwrap_or(0).max(0) as usize;
        Value::str(s.repeat(n))
    }

    fn b_replace(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let old = args.get(1).map(go_str).unwrap_or_default();
        let new = args.get(2).map(go_str).unwrap_or_default();
        let n = args.get(3).map(|v| v.to_int()).unwrap_or(-1);
        Value::str(go_replace(&s, &old, &new, n))
    }

    fn b_replace_all(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let old = args.get(1).map(go_str).unwrap_or_default();
        let new = args.get(2).map(go_str).unwrap_or_default();
        Value::str(go_replace(&s, &old, &new, -1))
    }

    /// Go's `strings.Replace`: the first `n` non-overlapping instances of `old`
    /// replaced by `new` (all of them when `n < 0`). An empty `old` matches at
    /// the start and after every rune, so it inserts `new` between the runes —
    /// `Replace("abc", "", "-", -1)` is `-a-b-c-` — up to `n` times.
    fn go_replace(s: &str, old: &str, new: &str, n: i64) -> String {
        if old == new || n == 0 {
            return s.to_string();
        }
        if !old.is_empty() {
            return match usize::try_from(n) {
                Ok(n) => s.replacen(old, new, n),
                Err(_) => s.replace(old, new),
            };
        }
        // `Count(s, "")` is the rune count plus one.
        let m = s.chars().count() + 1;
        let n = usize::try_from(n).map_or(m, |n| n.min(m));
        let mut out = String::with_capacity(s.len() + n * new.len());
        let mut rest = s;
        for i in 0..n {
            if i > 0 {
                let w = rest.chars().next().map_or(0, char::len_utf8);
                out.push_str(&rest[..w]);
                rest = &rest[w..];
            }
            out.push_str(new);
        }
        out.push_str(rest);
        out
    }

    fn b_split(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let sep = args.get(1).map(go_str).unwrap_or_default();
        let parts: Vec<Value> = if sep.is_empty() {
            s.chars().map(|c| Value::str(c.to_string())).collect()
        } else {
            s.split(&sep).map(Value::str).collect()
        };
        Value::Obj(heap_alloc(HostObj::slice(parts)))
    }

    /// `strings.SplitN(s, sep, n)` — at most `n` parts, the last holding the
    /// unsplit remainder. `n == 0` is a nil slice and `n < 0` is `Split`.
    fn b_split_n(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let sep = args.get(1).map(go_str).unwrap_or_default();
        let n = args.get(2).map(|v| v.to_int()).unwrap_or(-1);
        if n == 0 {
            return super::typed_nil("[]string");
        }
        let parts: Vec<Value> = match (sep.is_empty(), usize::try_from(n).ok()) {
            // An empty separator splits into runes. `n` caps how many, and the
            // last one holds the rest of the string whole — Go's `explode`
            // writes `n-1` single runes and then the remainder.
            (true, Some(k)) => {
                let mut rest = s.as_str();
                let mut out = Vec::new();
                while out.len() + 1 < k && !rest.is_empty() {
                    let c = rest.chars().next().expect("non-empty");
                    out.push(Value::str(c.to_string()));
                    rest = &rest[c.len_utf8()..];
                }
                if k > 0 && !rest.is_empty() {
                    out.push(Value::str(rest.to_string()));
                }
                out
            }
            (true, None) => s.chars().map(|c| Value::str(c.to_string())).collect(),
            (false, Some(k)) => s.splitn(k, &sep).map(Value::str).collect(),
            (false, None) => s.split(&sep).map(Value::str).collect(),
        };
        Value::Obj(heap_alloc(HostObj::slice(parts)))
    }

    /// `strconv.ParseBool(s) (bool, error)` — Go accepts exactly these ten
    /// spellings and nothing else, not even `TRUE`/`False` outside the list.
    fn b_parse_bool(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        match s.as_str() {
            "1" | "t" | "T" | "TRUE" | "true" | "True" => parsed(Value::bool(true), None),
            "0" | "f" | "F" | "FALSE" | "false" | "False" => parsed(Value::bool(false), None),
            _ => parsed(Value::bool(false), Some(num_error("ParseBool", &s, SYNTAX))),
        }
    }

    /// A `rune` argument as a `char`. It reaches a builtin as the code point,
    /// which is how every other integer arrives.
    fn rune_of(v: Option<&Value>) -> Option<char> {
        char::from_u32(u32::try_from(v?.to_int()).ok()?)
    }

    /// `strconv.FormatFloat(f, 'f', -1, bits)`: the shortest decimal that parses
    /// back to `f` at that width, always in fixed notation: the shortest digits
    /// (ties to even, as Go breaks them) written out with no exponent, so `1e21`
    /// is its 22 digits as Go's `'f'` does.
    fn shortest_fixed(f: f64, narrowed: bool) -> String {
        let (mant, exp) = if narrowed {
            super::shortest_sci_32(f as f32)
        } else {
            super::shortest_sci(f)
        };
        super::plain_form(&mant, exp)
    }

    /// `strconv.FormatFloat(f, 'e', -1, 32)`: the `%e` form of a `float32`'s
    /// shortest round-trip decimal, with Go's signed two-digit exponent
    /// ([`super::format_e`]).
    fn shortest_sci32(f: f32, upper: bool) -> String {
        let (mant, exp) = super::shortest_sci_32(f);
        super::format_e(&mant, exp, if upper { 'E' } else { 'e' })
    }

    /// `strconv.FormatFloat(f, fmt, prec, bitSize)`.
    ///
    /// `prec == -1` is "the fewest digits that parse back to `f` exactly", which
    /// is what `%v` already computes — at the *width* `bitSize` names, so a
    /// `float32` gets the shorter `float32` answer.
    fn b_format_float(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let f = args.first().map(|v| v.to_float()).unwrap_or(0.0);
        let verb =
            char::from_u32(args.get(1).map(|v| v.to_int()).unwrap_or(0) as u32).unwrap_or('\0');
        let prec = args.get(2).map(|v| v.to_int()).unwrap_or(-1);
        let bits = args.get(3).map(|v| v.to_int()).unwrap_or(64);
        let prec = usize::try_from(prec).ok();
        let narrowed = bits == 32;
        // Go reads the value *at* `bitSize` before it formats anything
        // (`genericFtoa` takes the `float32` bits), so a 32-bit request rounds
        // first and writes second — which shows in an explicit precision
        // (`%.10f` of `1.0/3` at 32 is `0.3333333433`) and in an overflow to
        // infinity (`1e300` at 32 is `+Inf`).
        let f = if narrowed { f as f32 as f64 } else { f };
        // An infinity or a NaN is the whole answer, before any verb: Go's
        // `ftoa` returns it from the exponent check with no formatting at all,
        // so even `G` writes `+Inf` rather than an upper-cased one.
        if f.is_nan() {
            return Value::str("NaN");
        }
        if f.is_infinite() {
            return Value::str(if f < 0.0 { "-Inf" } else { "+Inf" });
        }
        let out = match verb {
            'f' | 'F' => match prec {
                Some(p) => format!("{:.*}", p, f),
                None => shortest_fixed(f, narrowed),
            },
            'e' | 'E' => match (prec, narrowed) {
                (None, true) => shortest_sci32(f as f32, verb == 'E'),
                _ => super::format_float_e(f, prec, verb == 'E'),
            },
            'g' | 'G' => match (prec, narrowed) {
                (None, true) => {
                    let g = super::format_float32(f as f32);
                    if verb == 'G' {
                        g.to_uppercase()
                    } else {
                        g
                    }
                }
                _ => super::format_float_g(f, prec, verb == 'G'),
            },
            // The binary and hexadecimal exponent formats.
            'b' | 'x' | 'X' => super::format_float_bx(f, verb, prec, narrowed),
            // Go's `ftoa` writes `%` and the byte for anything else.
            other => format!("%{other}"),
        };
        Value::str(out)
    }

    fn b_fields(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let parts: Vec<Value> = s.split_whitespace().map(Value::str).collect();
        Value::Obj(heap_alloc(HostObj::slice(parts)))
    }

    fn b_join(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let sep = args.get(1).map(go_str).unwrap_or_default();
        let joined = match args.first() {
            Some(Value::Obj(id)) => HEAP.with(|h| {
                let h = h.borrow();
                let elems: &[Value] = match h.get(*id as usize) {
                    Some(HostObj::Slice { elems: a, .. }) => a,
                    Some(HostObj::SliceView {
                        backing,
                        offset,
                        len,
                        ..
                    }) => match h.get(*backing as usize) {
                        Some(HostObj::Slice { elems: a, .. }) => &a[*offset..*offset + *len],
                        _ => &[],
                    },
                    _ => &[],
                };
                elems.iter().map(go_str).collect::<Vec<_>>().join(&sep)
            }),
            _ => String::new(),
        };
        Value::str(joined)
    }

    /// `strconv.Itoa(n)` — integer to decimal string.
    fn b_itoa(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        Value::str(args.first().map(|v| v.to_int()).unwrap_or(0).to_string())
    }

    /// A `(value, error)` result as the 2-element tuple the compiler
    /// destructures, with `err` nil on success.
    fn parsed(value: Value, err: Option<Value>) -> Value {
        let e = err.unwrap_or(Value::Undef);
        Value::Obj(heap_alloc(HostObj::slice(vec![value, e])))
    }

    thread_local! {
        /// The two `strconv` sentinel errors, allocated once per run so every
        /// `NumError.Err` and every `strconv.ErrSyntax` mention is the *same*
        /// pointer — which is what `errors.Is` compares. Cleared by
        /// [`super::heap_reset`] along with the heap the handles index.
        static SENTINELS: RefCell<std::collections::HashMap<&'static str, Value>> =
            RefCell::new(std::collections::HashMap::new());
    }

    pub(super) fn sentinels_reset() {
        SENTINELS.with(|s| s.borrow_mut().clear());
    }

    /// `strconv.ErrSyntax` / `strconv.ErrRange` — Go's `errors.New` sentinels,
    /// memoized so repeated mentions compare equal by pointer.
    fn sentinel(reason: &'static str) -> Value {
        SENTINELS.with(|s| {
            s.borrow_mut()
                .entry(reason)
                .or_insert_with(|| super::make_error(reason.to_string()))
                .clone()
        })
    }

    /// `strconv.ErrSyntax` / `strconv.ErrRange` read as a value (stack: name).
    fn b_strconv_err(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        match args.first().map(go_str).unwrap_or_default().as_str() {
            "ErrRange" => sentinel(RANGE),
            _ => sentinel(SYNTAX),
        }
    }

    /// The `*strconv.NumError` Go returns from a failed conversion: the function
    /// name, the input, and the `ErrSyntax`/`ErrRange` sentinel it wraps. Its
    /// `Error()` and `Unwrap()` are synthesized as Go source by `crate::pkg`, so
    /// the message text, `errors.Is` and `errors.As` all come off the real type.
    fn num_error(func: &str, num: &str, reason: &'static str) -> Value {
        num_error_with(func, num, sentinel(reason))
    }

    /// A `*strconv.NumError` wrapping `err`.
    fn num_error_with(func: &str, num: &str, err: Value) -> Value {
        Value::Obj(heap_alloc(HostObj::Struct {
            type_name: NUM_ERROR.to_string(),
            fields: vec![
                ("Func".to_string(), Value::str(func.to_string())),
                ("Num".to_string(), Value::str(num.to_string())),
                ("Err".to_string(), err),
            ],
            by_ref: true,
        }))
    }

    /// The linked name of `strconv`'s `NumError` — `strconv` is a native package,
    /// so its one source-level type is synthesized under its qualified name.
    pub const NUM_ERROR: &str = "strconv.NumError";

    const SYNTAX: &str = "invalid syntax";
    const RANGE: &str = "value out of range";

    /// Why Go's `strconv` integer parse failed — the `Err` its `*NumError`
    /// wraps. `Base` and `BitSize` are the fresh `errors.New` values Go builds
    /// for a bad argument; the other two are the shared sentinels.
    enum AtoiErr {
        Syntax,
        Range,
        Base(i64),
        BitSize(i64),
    }

    impl AtoiErr {
        fn into_error(self, func: &str, num: &str) -> Value {
            let err = match self {
                AtoiErr::Syntax => sentinel(SYNTAX),
                AtoiErr::Range => sentinel(RANGE),
                AtoiErr::Base(b) => super::make_error(format!("invalid base {b}")),
                AtoiErr::BitSize(b) => super::make_error(format!("invalid bit size {b}")),
            };
            num_error_with(func, num, err)
        }
    }

    /// Go's `underscoreOK`: underscores may only separate digits (or follow a
    /// base prefix), never lead, trail or double up.
    fn underscore_ok(s: &str) -> bool {
        // `saw` is one of '^' (start / after a digit-less sign), '0' (a digit or
        // base prefix) or '_' (an underscore), as in Go.
        let b = s.as_bytes();
        let mut saw = b'^';
        let mut i = 0;
        if !b.is_empty() && (b[0] == b'-' || b[0] == b'+') {
            i = 1;
        }
        let mut hex = false;
        if b.len() - i >= 2 && b[i] == b'0' {
            let p = b[i + 1].to_ascii_lowercase();
            if p == b'b' || p == b'o' || p == b'x' {
                hex = p == b'x';
                i += 2;
                saw = b'0';
            }
        }
        while i < b.len() {
            let c = b[i];
            if c.is_ascii_digit() || (hex && c.to_ascii_lowercase().is_ascii_hexdigit()) {
                saw = b'0';
            } else if c == b'_' {
                if saw != b'0' {
                    return false;
                }
                saw = b'_';
            } else {
                if saw == b'_' {
                    return false;
                }
                saw = b'!';
            }
            i += 1;
        }
        saw != b'_'
    }

    /// Go's `strconv.ParseUint`: the value, or the value Go returns beside its
    /// error (the type's maximum on a range error, else 0).
    fn parse_uint(s0: &str, base: i64, bit_size: i64) -> Result<u64, (u64, AtoiErr)> {
        if s0.is_empty() {
            return Err((0, AtoiErr::Syntax));
        }
        let base0 = base == 0;
        let mut s = s0.as_bytes();
        let base: u64 = match base {
            2..=36 => base as u64,
            0 => {
                if s[0] == b'0' {
                    match s.get(1).map(u8::to_ascii_lowercase) {
                        Some(b'b') if s.len() >= 3 => {
                            s = &s[2..];
                            2
                        }
                        Some(b'o') if s.len() >= 3 => {
                            s = &s[2..];
                            8
                        }
                        Some(b'x') if s.len() >= 3 => {
                            s = &s[2..];
                            16
                        }
                        _ => {
                            s = &s[1..];
                            8
                        }
                    }
                } else {
                    10
                }
            }
            _ => return Err((0, AtoiErr::Base(base))),
        };
        let bit_size = match bit_size {
            0 => 64,
            1..=64 => bit_size as u32,
            _ => return Err((0, AtoiErr::BitSize(bit_size))),
        };
        // Cutoff is the smallest number such that cutoff*base > maxUint64.
        let cutoff = u64::MAX / base + 1;
        let max_val = if bit_size == 64 {
            u64::MAX
        } else {
            (1u64 << bit_size) - 1
        };
        let mut underscores = false;
        let mut n: u64 = 0;
        for &c in s {
            let d = match c {
                b'_' if base0 => {
                    underscores = true;
                    continue;
                }
                b'0'..=b'9' => c - b'0',
                _ if c.to_ascii_lowercase().is_ascii_lowercase() => {
                    c.to_ascii_lowercase() - b'a' + 10
                }
                _ => return Err((0, AtoiErr::Syntax)),
            };
            if u64::from(d) >= base {
                return Err((0, AtoiErr::Syntax));
            }
            if n >= cutoff {
                return Err((max_val, AtoiErr::Range));
            }
            n *= base;
            let n1 = n.wrapping_add(u64::from(d));
            if n1 < n || n1 > max_val {
                return Err((max_val, AtoiErr::Range));
            }
            n = n1;
        }
        if underscores && !underscore_ok(s0) {
            return Err((0, AtoiErr::Syntax));
        }
        Ok(n)
    }

    /// Go's `strconv.ParseInt`, built on [`parse_uint`] as Go builds it.
    fn parse_int(s0: &str, base: i64, bit_size: i64) -> Result<i64, (i64, AtoiErr)> {
        if s0.is_empty() {
            return Err((0, AtoiErr::Syntax));
        }
        let (neg, s) = match s0.as_bytes()[0] {
            b'+' => (false, &s0[1..]),
            b'-' => (true, &s0[1..]),
            _ => (false, s0),
        };
        let un = match parse_uint(s, base, bit_size) {
            Ok(un) => un,
            Err((un, AtoiErr::Range)) => un,
            Err((_, e)) => return Err((0, e)),
        };
        let bit_size = if bit_size == 0 { 64 } else { bit_size as u32 };
        let cutoff = 1u64 << (bit_size - 1);
        if !neg && un >= cutoff {
            return Err(((cutoff - 1) as i64, AtoiErr::Range));
        }
        if neg && un > cutoff {
            return Err(((cutoff as i64).wrapping_neg(), AtoiErr::Range));
        }
        Ok(if neg {
            (un as i64).wrapping_neg()
        } else {
            un as i64
        })
    }

    /// `strconv.ParseInt` / `Atoi` as a builtin result: `(value, error)`.
    fn parse_signed(s: &str, base: i64, bit_size: i64, func: &str) -> Value {
        match parse_int(s, base, bit_size) {
            Ok(n) => parsed(Value::Int(n), None),
            Err((v, e)) => parsed(Value::Int(v), Some(e.into_error(func, s))),
        }
    }

    /// `strconv.ParseUint(s, base, bitSize) (uint64, error)`.
    fn b_parse_uint(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        let base = args.get(1).map(|v| v.to_int()).unwrap_or(10);
        let bit_size = args.get(2).map(|v| v.to_int()).unwrap_or(64);
        match parse_uint(&s, base, bit_size) {
            Ok(n) => parsed(Value::Int(n as i64), None),
            Err((v, e)) => parsed(Value::Int(v as i64), Some(e.into_error("ParseUint", &s))),
        }
    }

    /// `strconv.Atoi(s) (int, error)` — `ParseInt(s, 10, 0)` reported as `Atoi`.
    fn b_atoi(vm: &mut VM, argc: u8) -> Value {
        let args = pop_args(vm, argc);
        let s = args.first().map(go_str).unwrap_or_default();
        parse_signed(&s, 10, 0, "Atoi")
    }
}

/// Both operands as `i64`, or `None` if either is not an integer.
fn int_pair(a: &Value, b: &Value) -> Option<(i64, i64)> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some((*x, *y)),
        _ => None,
    }
}

/// One operand an `Int` and the other a `Float`. Go's type system never builds
/// this pair out of a concrete expression — it has no implicit numeric
/// conversion — so it only arrives from an interface comparison. See
/// [`numeric_hook`].
fn mixed_num_pair(a: &Value, b: &Value) -> bool {
    matches!(
        (a, b),
        (Value::Int(_), Value::Float(_)) | (Value::Float(_), Value::Int(_))
    )
}

/// Strict numeric hook. fusevm delegates an arithmetic or comparison op here
/// when it cannot answer it natively, which happens for four reasons:
///
/// 1. An operand is non-numeric — a string or a heap object. This is Go's `+`
///    string-concatenation overload and its string ordering; every other
///    arithmetic op on a string is a type error, reported rather than coerced
///    (Go rejects `"a" - 1`).
/// 2. An all-numeric *integer* pair whose native op overflowed. Go's integers
///    are fixed-width and wrap, so these are re-done with `wrapping_*`.
/// 3. An operand is nil (`Undef`) — the erased zero value of a generic type
///    parameter, or a typed nil being compared for identity.
/// 4. A mixed `Int`/`Float` pair whose integer is past 2^53, where promoting it
///    to `f64` would round to a neighbouring value.
///
/// So "all-numeric never reaches here" is false in both directions: cases 2 and
/// 4 are all-numeric, and case 1 is the only one involving a string.
pub fn numeric_hook(op: NumOp, a: &Value, b: &Value) -> Result<Value, String> {
    match op {
        // The zero value of an erased generic type parameter (`var total T`) is
        // nil (`Undef`); Go would use T's concrete zero. Treat nil as the
        // additive identity so a generic accumulator matches Go for whichever
        // concrete type is passed: nil+int→int, nil+float→float, nil+str→str.
        NumOp::Add if matches!(a, Value::Undef) => Ok(b.clone()),
        NumOp::Add if matches!(b, Value::Undef) => Ok(a.clone()),
        // fusevm also routes here when a native integer op overflows. Go's
        // integers are fixed-width and wrap on overflow (two's complement), so
        // two integer operands wrap instead of reaching the string branches
        // below — which used to turn `int64max + 1` into the *concatenation*
        // "92233720368547758071" rather than -9223372036854775808.
        NumOp::Add | NumOp::Sub | NumOp::Mul if int_pair(a, b).is_some() => {
            let (x, y) = int_pair(a, b).unwrap_or((0, 0));
            Ok(Value::Int(match op {
                NumOp::Add => x.wrapping_add(y),
                NumOp::Sub => x.wrapping_sub(y),
                _ => x.wrapping_mul(y),
            }))
        }
        NumOp::Neg if matches!(a, Value::Int(_)) => Ok(Value::Int(a.to_int().wrapping_neg())),
        // fusevm answers a mixed Int/Float pair natively by promoting the
        // integer to f64, but past 2^53 that promotion lands on a
        // *neighbouring* value (3^34 = 16_677_181_699_666_569 has the f64
        // image …568), so it hands the pair over rather than round it.
        //
        // Answering does not need the exact integer. Go has no implicit
        // numeric conversion, so a mixed pair is unrepresentable in a concrete
        // expression: with `var i int64; var f float64`, both `i + f` and
        // `i == f` are compile errors ("mismatched types int64 and float64").
        // The one construct in valid Go that puts an int beside a float64
        // under a single operator is comparing two interfaces —
        // `any(1) == any(1.0)` — and interface equality is decided by dynamic
        // type before value: different types are never equal, whatever the
        // numbers are. Go prints `false` there, and would print `false` just
        // the same for `any(int64(1e18)) == any(float64(1e18))`. The rounding
        // fusevm was worried about cannot change the answer.
        //
        // That comparison no longer arrives here: the compiler routes an `==`
        // with an interface operand to [`GIFACE_EQ`], because a *small* mixed
        // pair is answered inside fusevm by promoting the integer exactly and
        // so never reaches the frontend at all. This arm stays as the backstop
        // for a mixed pair that reaches an ordinary comparison some other way,
        // and it answers the same way [`iface_eq`] does.
        NumOp::Eq | NumOp::Ne if mixed_num_pair(a, b) => Ok(Value::bool(op == NumOp::Ne)),
        // Every other operator on a mixed pair is unreachable from valid Go:
        // arithmetic needs an explicit conversion, and interfaces are
        // unordered (`a < b` on two `any` is "operator < not defined on
        // interface"). There is nothing to promote, so report it the way Go's
        // type checker does instead of falling through to the string branches
        // below — which would concatenate `+` into "166771816996665690.5" and
        // order `<` lexicographically, both silently.
        NumOp::Add
        | NumOp::Sub
        | NumOp::Mul
        | NumOp::Div
        | NumOp::Mod
        | NumOp::Pow
        | NumOp::Lt
        | NumOp::Gt
        | NumOp::Le
        | NumOp::Ge
            if mixed_num_pair(a, b) =>
        {
            let (x, y) = if matches!(a, Value::Int(_)) {
                ("int", "float64")
            } else {
                ("float64", "int")
            };
            Err(format!(
                "go-rs: invalid operation: operator {op:?} not defined on mismatched types {x} and {y}"
            ))
        }
        NumOp::Add => Ok(Value::str(format!("{}{}", go_str(a), go_str(b)))),
        // A typed nil (a nil slice or map) equals `nil` and nothing else — Go
        // permits no other comparison for those types.
        NumOp::Eq | NumOp::Ne if nil_kind(a).is_some() || nil_kind(b).is_some() => {
            let same = matches!((a, b), (Value::Undef, _) | (_, Value::Undef))
                || matches!((a, b), (Value::Obj(x), Value::Obj(y)) if x == y);
            Ok(Value::bool(if op == NumOp::Eq { same } else { !same }))
        }
        // A pointer compares by address, a struct value field by field.
        NumOp::Eq | NumOp::Ne if ptr_eq(a, b).is_some() => {
            let same = ptr_eq(a, b).unwrap_or(false);
            Ok(Value::bool(if op == NumOp::Eq { same } else { !same }))
        }
        NumOp::Eq => Ok(Value::bool(go_str(a) == go_str(b))),
        NumOp::Ne => Ok(Value::bool(go_str(a) != go_str(b))),
        NumOp::Lt => Ok(Value::bool(go_str(a) < go_str(b))),
        NumOp::Gt => Ok(Value::bool(go_str(a) > go_str(b))),
        NumOp::Le => Ok(Value::bool(go_str(a) <= go_str(b))),
        NumOp::Ge => Ok(Value::bool(go_str(a) >= go_str(b))),
        NumOp::Sub | NumOp::Mul | NumOp::Div | NumOp::Mod | NumOp::Pow => Err(format!(
            "go-rs: invalid operation: operator {op:?} not defined on `{}`",
            go_str(a)
        )),
        NumOp::Neg => Err(format!(
            "go-rs: invalid operation: unary `-` not defined on `{}`",
            go_str(a)
        )),
    }
}
